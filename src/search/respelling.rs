use std::collections::HashMap;

use tantivy::Term;

use super::{TextSearcher, allowed_edits, completion::still_typing};
use crate::{error::Result, util::fold::search_spans};

const MAX_RESPELLINGS: usize = 4;

struct AnyFirstLetter<'a> {
    rest: &'a [u8],
    open: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Read {
    Nothing,
    LetterBut(u8),
    Rest(usize),
    Other,
}

impl tantivy_fst::Automaton for AnyFirstLetter<'_> {
    type State = Read;

    fn start(&self) -> Read {
        Read::Nothing
    }

    fn is_match(&self, state: &Read) -> bool {
        *state == Read::Rest(self.rest.len())
    }

    fn can_match(&self, state: &Read) -> bool {
        *state != Read::Other
    }

    fn accept(&self, state: &Read, byte: u8) -> Read {
        match *state {
            Read::Nothing => match byte {
                0x00..=0x7f => Read::Rest(0),
                0xc0..=0xdf => Read::LetterBut(1),
                0xe0..=0xef => Read::LetterBut(2),
                0xf0..=0xf7 => Read::LetterBut(3),
                _ => Read::Other,
            },
            Read::LetterBut(1) => Read::Rest(0),
            Read::LetterBut(more) => Read::LetterBut(more - 1),
            Read::Rest(at) if self.rest.get(at) == Some(&byte) => Read::Rest(at + 1),
            Read::Rest(at) if self.open && at == self.rest.len() => Read::Rest(at),
            Read::Rest(_) | Read::Other => Read::Other,
        }
    }
}

impl TextSearcher {
    pub(crate) fn respelled(&self, places: &Self, query: &str) -> Result<Vec<String>> {
        let spans = search_spans(query);
        let mut found = Vec::new();
        for (at, span) in spans.iter().enumerate() {
            if allowed_edits(&span.key).is_none() {
                continue;
            }
            let open = at + 1 == spans.len() && still_typing(query);
            let mut words = HashMap::new();
            let mut written = false;
            for searcher in [self, places] {
                written |= searcher.writes(&span.key, open)?;
            }
            if written {
                continue;
            }
            for searcher in [self, places] {
                searcher.first_letter_slips(&span.key, open, &mut words)?;
            }
            found.extend(words.into_iter().map(|(word, records)| {
                let respelled = query
                    .chars()
                    .take(span.start)
                    .chain(word.chars())
                    .chain(query.chars().skip(span.end()))
                    .collect::<String>();
                (records, respelled)
            }));
        }
        found.sort_unstable_by(|(left, left_query), (right, right_query)| {
            right.cmp(left).then_with(|| left_query.cmp(right_query))
        });
        found.truncate(MAX_RESPELLINGS);
        Ok(found.into_iter().map(|(_, query)| query).collect())
    }

    fn writes(&self, word: &str, open: bool) -> Result<bool> {
        let queries = self.queries();
        let searcher = queries.reader.searcher();
        for field in [
            queries.fields.autocomplete_subject_text,
            queries.fields.context_text,
        ] {
            if queries.doc_freq(&searcher, &Term::from_field_text(field, word))? > 0 {
                return Ok(true);
            }
            let mut longer = false;
            if open {
                queries.visit_terms(
                    &searcher,
                    field,
                    || tantivy_fst::automaton::AlwaysMatch,
                    word.as_bytes(),
                    None,
                    &mut |term, _| {
                        longer = term.starts_with(word.as_bytes());
                        Ok(false)
                    },
                )?;
            }
            if longer {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn first_letter_slips(
        &self,
        word: &str,
        open: bool,
        found: &mut HashMap<String, u64>,
    ) -> Result<()> {
        let queries = self.queries();
        let searcher = queries.reader.searcher();
        let letters = word.chars().collect::<Vec<_>>();
        let [first, second, rest @ ..] = letters.as_slice() else {
            return Ok(());
        };
        let without = letters[1..].iter().collect::<String>();
        let swapped = [second, first].into_iter().chain(rest).collect::<String>();
        for field in [
            queries.fields.autocomplete_subject_text,
            queries.fields.context_text,
        ] {
            crate::stop::check()?;
            for exact in [&without, &swapped] {
                let records = queries.doc_freq(&searcher, &Term::from_field_text(field, exact))?;
                if records > 0 {
                    *found.entry(exact.clone()).or_default() += records;
                }
            }
            for after in [without.as_str(), word] {
                let length = after.chars().count() + 1;
                queries.visit_terms(
                    &searcher,
                    field,
                    || AnyFirstLetter {
                        rest: after.as_bytes(),
                        open,
                    },
                    &[],
                    None,
                    &mut |term, records| {
                        if let Ok(term) = std::str::from_utf8(term)
                            && term.starts_with(char::is_alphabetic)
                        {
                            let respelled = term.chars().take(length).collect::<String>();
                            *found.entry(respelled).or_default() += records;
                        }
                        Ok(true)
                    },
                )?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tantivy_fst::Automaton;

    fn reads(rest: &str, open: bool, term: &str) -> bool {
        let automaton = AnyFirstLetter {
            rest: rest.as_bytes(),
            open,
        };
        let end = term.bytes().fold(automaton.start(), |state, byte| {
            automaton.accept(&state, byte)
        });
        automaton.is_match(&end)
    }

    #[test]
    fn any_one_letter_stands_before_the_rest_in_every_script() {
        for (rest, term) in [
            ("endrik", "hendrik"),
            ("resund", "øresund"),
            ("осква", "москва"),
            ("京都", "東京都"),
            ("tretat", "\u{10400}tretat"),
        ] {
            assert!(reads(rest, false, term), "{term}");
            assert!(!reads(rest, false, rest), "{term}");
            assert!(!reads(rest, false, &format!("{term}s")), "{term}");
            assert!(reads(rest, true, &format!("{term}s")), "{term}");
        }
        assert!(!reads("endrik", true, "hendri"));
    }
}
