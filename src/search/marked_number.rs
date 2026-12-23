use super::plan::{HouseNumber, NumberForms, number_runs};
use super::*;
use std::collections::BTreeMap;
use tantivy::{
    DocSet, TERMINATED, query::EnableScoring, schema::IndexRecordOption, termdict::TermDictionary,
};

const MIN_MARKER_CHARS: usize = 2;
const READ_WORDS: usize = 1024;
const WORD_SAMPLES: u64 = 32;
const UNWRITTEN_WORDS: usize = 64;
const MIXED_GROUPS: usize = 64;

#[derive(Debug, Clone, PartialEq)]
pub(super) struct NumberMarker {
    pub(super) written: Option<String>,
    pub(super) numbers: Arc<[String]>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum MarkerFit {
    Written,
    Unmarked,
    Unwritten,
}

impl NumberMarker {
    fn marks(&self, record: &Summary) -> bool {
        number_key(record).is_some_and(|stated| self.numbers.contains(&stated))
    }

    pub(super) fn fit(&self, record: &Summary) -> MarkerFit {
        let Some(stated) = number_key(record).filter(|stated| self.numbers.contains(stated)) else {
            return MarkerFit::Unmarked;
        };
        let marker = number_runs(&stated)[0];
        let on_street = |word: &str| {
            street_or_place(record)
                .and_then(street_search_text)
                .is_some_and(|street| street.split_whitespace().any(|own| own == word))
        };
        match &self.written {
            Some(written) if same_marker(written, marker) && !on_street(written) => {
                MarkerFit::Written
            }
            _ => MarkerFit::Unwritten,
        }
    }

    pub(super) fn label_without_marker(&self, record: &Summary) -> Vec<String> {
        let mut label = label_words(record);
        if self.marks(record)
            && let Some(at) = number_key(record).and_then(|stated| {
                let marked = stated.split_whitespace().next()?;
                label.iter().position(|word| word == marked)
            })
        {
            label.remove(at);
        }
        let initials = label
            .chunk_by(|left, right| is_initial(left) && is_initial(right))
            .filter(|run| run.len() > 1)
            .map(<[String]>::concat)
            .collect::<Vec<_>>();
        label.extend(initials);
        label
    }
}

fn is_initial(word: &str) -> bool {
    word.chars().count() == 1 && word.chars().all(char::is_alphabetic)
}

pub(super) fn number_key(record: &Summary) -> Option<String> {
    record.address.housenumber.as_deref().and_then(search_key)
}

fn same_marker(written: &str, stated: &str) -> bool {
    written == stated || abbreviates(written, stated) || abbreviates(stated, written)
}

#[derive(Debug, Default)]
pub(super) struct MarkerWords(Vec<String>);

impl MarkerWords {
    pub(super) fn read(searcher: &Searcher, field: Field) -> Result<Self> {
        let mut words: BTreeMap<String, Vec<(usize, Range<u64>)>> = BTreeMap::new();
        for (at, segment) in searcher.segment_readers().iter().enumerate() {
            let index = segment.inverted_index(field)?;
            read_words(index.terms(), at, &mut words)?;
        }
        let mut words = words
            .into_iter()
            .map(|(word, runs)| {
                let held = runs.iter().map(|(_, run)| run.end - run.start).sum();
                (word, runs, held)
            })
            .collect::<Vec<(_, _, u64)>>();
        words.sort_by_key(|(_, _, held)| std::cmp::Reverse(*held));
        let mut marking = Vec::new();
        for (word, runs, held) in words.into_iter().take(READ_WORDS) {
            crate::stop::check()?;
            let sampled = held.min(WORD_SAMPLES);
            let mut marked = 0;
            for sample in 0..sampled {
                marked += u64::from(marks_a_house(
                    searcher,
                    field,
                    &word,
                    &runs,
                    sample * held / sampled,
                )?);
            }
            if marked > 0 {
                marking.push((
                    word,
                    u128::from(marked) * u128::from(held) / u128::from(sampled),
                ));
            }
        }
        marking.sort_by_key(|(_, houses)| std::cmp::Reverse(*houses));
        Ok(Self(marking.into_iter().map(|(word, _)| word).collect()))
    }

    fn unwritten(&self) -> &[String] {
        &self.0[..self.0.len().min(UNWRITTEN_WORDS)]
    }
}

fn read_words(
    terms: &TermDictionary,
    segment: usize,
    words: &mut BTreeMap<String, Vec<(usize, Range<u64>)>>,
) -> Result<()> {
    let first_at = |key: &[u8]| -> Result<u64> {
        let mut stream = terms.range().ge(key).into_stream()?;
        Ok(if stream.advance() {
            stream.term_ord()
        } else {
            terms.num_terms() as u64
        })
    };
    let mut from = AFTER_DIGITS.to_owned();
    loop {
        let mut stream = terms.range().ge(from.as_bytes()).into_stream()?;
        if !stream.advance() {
            return Ok(());
        }
        let key = String::from_utf8_lossy(stream.key());
        let word = key
            .split(|character: char| character == ' ' || character.is_ascii_digit())
            .next()
            .unwrap_or_default();
        from = format!("{word}{AFTER_DIGITS}");
        if word.chars().count() < MIN_MARKER_CHARS {
            continue;
        }
        for start in [format!("{word} "), word.to_owned()] {
            let run = first_at(format!("{start}0").as_bytes())?
                ..first_at(format!("{start}{AFTER_DIGITS}").as_bytes())?;
            if !run.is_empty() {
                words.entry(start).or_default().push((segment, run));
            }
        }
    }
}

const AFTER_DIGITS: &str = ":";

fn marks_a_house(
    searcher: &Searcher,
    field: Field,
    word: &str,
    runs: &[(usize, Range<u64>)],
    mut sample: u64,
) -> Result<bool> {
    for (at, run) in runs {
        let held = run.end - run.start;
        if sample >= held {
            sample -= held;
            continue;
        }
        let index = searcher.segment_readers()[*at].inverted_index(field)?;
        let mut stated = Vec::new();
        index.terms().ord_to_term(run.start + sample, &mut stated)?;
        let postings = |term: &[u8]| -> Result<Option<_>> {
            Ok(match index.terms().get(term)? {
                Some(term) => {
                    Some(index.read_postings_from_terminfo(&term, IndexRecordOption::Basic)?)
                }
                None => None,
            })
        };
        let house = postings(&stated)?.map_or(TERMINATED, |houses| houses.doc());
        let plain = postings(&stated[word.len()..])?;
        return Ok(house != TERMINATED && plain.is_none_or(|mut plain| plain.seek(house) != house));
    }
    Ok(false)
}

impl queries::Queries<'_> {
    fn numbers_after(&self, words: &[&str], number: &str) -> Result<Vec<String>> {
        let searcher = self.reader.searcher();
        let mut spellings = vec![
            number.to_owned(),
            number_runs(number).concat(),
            number_runs(number).join(" "),
        ];
        spellings.sort_unstable();
        spellings.dedup();
        let mut numbers = Vec::new();
        for word in words {
            for number in &spellings {
                #[cfg(test)]
                MARKER_LOOKUPS.with(|lookups| lookups.set(lookups.get() + 1));
                let stated = format!("{word}{number}");
                let term = Term::from_field_text(self.fields.address_number, &stated);
                if self.doc_freq(&searcher, &term)? > 0 {
                    numbers.push(stated);
                }
            }
        }
        numbers.sort_unstable();
        Ok(numbers)
    }

    fn marker(&self, written: Option<&str>, number: &str) -> Result<Option<NumberMarker>> {
        let mut numbers = self.marked_numbers.get_or(number.to_owned(), || {
            let words = self.marker_words.unwritten().iter().map(String::as_str);
            Ok(self
                .numbers_after(&words.collect::<Vec<_>>(), number)?
                .into())
        })?;
        if let Some(written) = written {
            let spaced = format!("{written} ");
            let mut words = vec![written, &spaced];
            words.extend(
                self.marker_words
                    .0
                    .iter()
                    .map(String::as_str)
                    .filter(|word| same_marker(written, word.trim_end())),
            );
            let mut named = self.numbers_after(&words, number)?;
            if !named.is_empty() {
                named.extend(numbers.iter().cloned());
                named.sort_unstable();
                named.dedup();
                numbers = named.into();
            }
        }
        Ok((!numbers.is_empty()).then(|| NumberMarker {
            written: written.map(str::to_owned),
            numbers,
        }))
    }

    fn holds_marked_house(
        &self,
        plan: &QueryPlan,
        number: &HouseNumber,
        marker: &NumberMarker,
        filters: &Filters<'_>,
    ) -> Result<bool> {
        #[cfg(test)]
        MARKER_PROBES.with(|probes| probes.set(probes.get() + 1));
        let numbers = marker
            .numbers
            .iter()
            .map(|number| exact_term(self.fields.address_number, number))
            .collect();
        let mut clauses = vec![(Occur::Must, Box::new(Union::max(numbers)) as Box<dyn Query>)];
        clauses.extend(self.scope_clauses(filters));
        let mut named = plan.clone();
        named
            .subject
            .retain(|word| word.required && word.text.chars().all(char::is_alphabetic));
        clauses.extend(
            self.subject_clauses(&named, Pass::Lenient, &AreaWords::default())
                .into_iter()
                .filter(|(occur, _)| *occur == Occur::Must),
        );
        let searcher = self.reader.searcher();
        let weight =
            BooleanQuery::new(clauses).weight(EnableScoring::disabled_from_searcher(&searcher))?;
        let plain = exact_term(self.fields.address_number, &number.text)
            .weight(EnableScoring::disabled_from_searcher(&searcher))?;
        let mut read = 0;
        for (at, segment) in searcher.segment_readers().iter().enumerate() {
            let mut houses = weight.scorer(segment, 1.0)?;
            let mut plain = plain.scorer(segment, 1.0)?;
            while houses.doc() != TERMINATED {
                let doc = houses.doc();
                read += 1;
                if (plain.doc() < doc && plain.seek(doc) != doc)
                    || plain.doc() > doc
                    || read > MIXED_GROUPS
                {
                    return Ok(true);
                }
                let address = DocAddress::new(at as u32, doc);
                let (first, count) = document_records(self.columns, &searcher, address)?;
                let mut marked = false;
                self.pack
                    .records()
                    .address_numbers(first, count, |_, stated, _| {
                        marked |= address_number_terms(stated)
                            .any(|stated| marker.numbers.contains(&stated));
                        Ok(())
                    })?;
                if marked {
                    return Ok(true);
                }
                houses.advance();
            }
        }
        Ok(false)
    }

    fn written_marker(&self, written: &str, number: &str) -> Result<Option<NumberMarker>> {
        Ok(self
            .marker(Some(written), number)?
            .filter(NumberMarker::is_written))
    }

    pub(super) fn split_marked_number(&self, text: &str) -> Result<Option<String>> {
        let searcher = self.reader.searcher();
        for word in text.split_whitespace() {
            let Some((marker, number)) = word
                .find(|character: char| character.is_ascii_digit())
                .map(|at| word.split_at(at))
                .filter(|(marker, _)| {
                    marker.chars().count() >= MIN_MARKER_CHARS
                        && marker.chars().all(char::is_alphabetic)
                })
            else {
                continue;
            };
            let (Some(key), Some(marker_key), Some(number_key)) =
                (search_key(word), search_key(marker), search_key(number))
            else {
                continue;
            };
            if HouseNumber::parse(&number_key).is_some()
                && self.doc_freq(
                    &searcher,
                    &Term::from_field_text(self.fields.street_text, &key),
                )? == 0
                && self.written_marker(&marker_key, &number_key)?.is_some()
            {
                return Ok(Some(text.replacen(word, &format!("{marker} {number}"), 1)));
            }
        }
        Ok(None)
    }

    fn numbers_on_street(&self, street: [&str; 2], numbers: &[String]) -> Result<bool> {
        let numbers = numbers
            .iter()
            .map(|number| {
                (
                    Occur::Should,
                    exact_term(self.fields.address_number, number),
                )
            })
            .collect();
        let mut clauses: Vec<(Occur, Box<dyn Query>)> =
            vec![(Occur::Must, Box::new(BooleanQuery::new(numbers)))];
        clauses.extend(
            street
                .iter()
                .map(|word| (Occur::Must, exact_term(self.fields.street_text, word))),
        );
        let found = self.house_search(
            &self.reader.searcher(),
            &BooleanQuery::new(clauses),
            &TopDocs::with_limit(1),
        )?;
        Ok(!found.is_empty())
    }

    fn marked_plan(
        &self,
        reading: &Reading,
        breaks: &[bool],
        context: &[ContextPart],
    ) -> Result<Option<QueryPlan>> {
        let plan_of = |pieces: &[Tagged]| {
            QueryPlan::from_tagged(pieces, &[], &[], context, |word| {
                self.tagger.dictionaries().describes_street(word)
            })
        };
        let pieces = &reading.pieces;
        let digits = |piece: &Tagged| {
            piece
                .token
                .starts_with(|first: char| first.is_ascii_digit())
        };
        let labelled = |label: Label| {
            pieces
                .iter()
                .position(|piece| piece.label == label && digits(piece))
        };
        let Some(numbered) = labelled(Label::HouseNumber).or_else(|| labelled(Label::Postcode))
        else {
            return Ok(None);
        };
        for at in numbered.max(1)..pieces.len() {
            let (word, number) = (&pieces[at - 1], &pieces[at]);
            let numbers_house = if at == numbered {
                true
            } else {
                numbered > 0
                    && numbered + 1 < at
                    && matches!(
                        number.label,
                        Label::HouseNumber | Label::Postcode | Label::Street | Label::Other
                    )
            };
            if !numbers_house
                || breaks.get(at).copied().unwrap_or(false)
                || word
                    .token
                    .chars()
                    .any(|character| character.is_ascii_digit())
                || !matches!(
                    word.label,
                    Label::Street | Label::Other | Label::Locality | Label::HouseNumber
                )
                || HouseNumber::parse(&number.token).is_none()
            {
                continue;
            }
            let Some(marker) = self.written_marker(&word.token, &number.token)? else {
                continue;
            };
            let plan = if at > numbered {
                let street = [&pieces[numbered - 1], &pieces[numbered]];
                if !self
                    .numbers_on_street(street.map(|piece| piece.token.as_str()), &marker.numbers)?
                {
                    continue;
                }
                let mut pieces = pieces.clone();
                pieces[numbered].label = Label::Street;
                pieces[at - 1].label = Label::Street;
                pieces[at].label = Label::HouseNumber;
                plan_of(&pieces)
            } else if word.label == Label::Locality || number.label == Label::Postcode {
                let mut pieces = pieces.clone();
                pieces[at].label = Label::HouseNumber;
                if word.label == Label::Locality {
                    pieces.remove(at - 1);
                }
                plan_of(&pieces)
            } else {
                Some(reading.plan.clone())
            };
            return Ok(plan.map(|plan| plan.with_marker(marker)));
        }
        let Some(number) = &reading.plan.house_number else {
            return Ok(None);
        };
        Ok(self
            .marker(None, &number.text)?
            .map(|marker| reading.plan.clone().with_marker(marker)))
    }
}

impl NumberMarker {
    fn is_written(&self) -> bool {
        self.written.as_ref().is_some_and(|written| {
            self.numbers
                .iter()
                .any(|stated| same_marker(written, number_runs(stated)[0]))
        })
    }
}

impl QueryPlan {
    fn with_marker(mut self, marker: NumberMarker) -> Self {
        if let Some(written) = &marker.written
            && self
                .subject
                .iter()
                .any(|word| word.required && word.text != *written)
        {
            for word in &mut self.subject {
                word.required &= word.text != *written;
            }
        }
        if let Some(number) = &mut self.house_number {
            number.marker = Some(marker);
        }
        self
    }

    fn states_marker(&self) -> bool {
        self.house_number
            .as_ref()
            .and_then(|number| number.marker.as_ref())
            .is_some_and(|marker| marker.written.is_some())
    }

    fn with_marked_forms(&self) -> Option<Self> {
        let number = self.house_number.as_ref()?;
        let numbers = &number.marker.as_ref()?.numbers;
        Some(Self {
            house_number: Some(HouseNumber {
                text: numbers.first()?.clone(),
                forms: NumberForms {
                    stated: numbers.to_vec(),
                    abbreviated: Vec::new(),
                },
                ..number.clone()
            }),
            ..self.clone()
        })
    }
}

pub(super) struct MarkedRequest<'m, 'q> {
    pub(super) query_text: &'m str,
    pub(super) context: &'m [ContextPart],
    pub(super) parses: Parses,
    pub(super) read: Range<usize>,
    pub(super) trimmed: Range<usize>,
    pub(super) search: &'m Search<'q>,
    pub(super) request: &'m Request,
}

impl TextSearcher {
    pub(super) fn with_marked_completions(
        &self,
        options: &TextAutocompleteOptions,
        mut hits: Vec<TextSearchHit>,
        request: &Request,
    ) -> Result<Vec<TextSearchHit>> {
        let limit = effective_autocomplete_limit(options.limit);
        let filters = Filters::of(options);
        if self.places
            || hits.len() >= limit
            || filters
                .named_layer()
                .is_some_and(|layer| layer != Layer::Address.as_str())
        {
            return Ok(hits);
        }
        let Some(text) = search_key(options.query.trim()) else {
            return Ok(hits);
        };
        let queries = self.queries();
        let split = queries.split_marked_number(&text)?;
        let tokens = autocomplete_query_tokens(split.as_deref().unwrap_or(&text));
        let Some(at) = tokens
            .iter()
            .position(|token| is_address_number_token(token))
            .filter(|&at| at > 0 && tokens.len() > 2)
        else {
            return Ok(hits);
        };
        let (written, number) = (&tokens[at - 1], &tokens[at]);
        let Some(marker) = queries.written_marker(written, number)? else {
            return Ok(hits);
        };
        let numbers = marker
            .numbers
            .iter()
            .filter(|stated| same_marker(written, number_runs(stated)[0]))
            .chain([number]);
        let completion = self.completion(request);
        let mut houses = Vec::new();
        for number in numbers {
            for hit in completion.houses_numbered(
                options,
                Completion::InOrder,
                number,
                &tokens[..at - 1],
                &tokens[at + 1..],
                &filters,
            )? {
                push_new_record(&mut houses, hit);
            }
        }
        houses.sort_by_key(|hit| usize::from(hit.signals.focus_band).min(BIAS_BANDS));
        for hit in houses {
            push_new_record(&mut hits, hit);
        }
        hits.truncate(limit);
        Ok(hits)
    }

    fn with_marked_house(
        &self,
        plan: QueryPlan,
        filters: &Filters<'_>,
    ) -> Result<Option<QueryPlan>> {
        let queries = self.queries();
        let plan = if plan.spellings.words.is_empty() {
            let spellings = queries.spellings(std::iter::once(&plan))?;
            spelt(&queries, &plan, &spellings)?
        } else {
            plan
        };
        let Some((number, marker)) = plan
            .house_number
            .as_ref()
            .and_then(|number| Some((number, number.marker.as_ref()?)))
        else {
            return Ok(None);
        };
        Ok(queries
            .holds_marked_house(&plan, number, marker, filters)?
            .then_some(plan))
    }

    pub(super) fn read_marked_numbers(
        &self,
        marked: MarkedRequest<'_, '_>,
        held: &mut Vec<Reading>,
        stated: &mut Vec<StatedPlaces>,
        accept: &mut impl FnMut(&Offered<'_>) -> Result<bool>,
        pool: &mut Pool,
    ) -> Result<()> {
        let MarkedRequest {
            query_text,
            context,
            parses,
            read,
            trimmed,
            search,
            request,
        } = marked;
        #[cfg(test)]
        if !READS_MARKED_NUMBERS.get() {
            return Ok(());
        }
        let queries = self.queries();
        if self.places
            || search
                .filters
                .named_layer()
                .is_some_and(|layer| layer != Layer::Address.as_str())
        {
            return Ok(());
        }
        let split = queries.split_marked_number(query_text)?;
        let text = split.as_deref().unwrap_or(query_text);
        let mut sources = if split.is_some() {
            let read = readings(&queries, text, context, parses)?;
            let count = read.text_count;
            read.into_readings()
                .into_iter()
                .take(count)
                .enumerate()
                .collect::<Vec<_>>()
        } else {
            read.chain(trimmed)
                .map(|index| (index, held[index].clone()))
                .collect()
        };
        if sources
            .first()
            .is_none_or(|(_, reading)| reading.plan.house_number.is_none())
        {
            sources.truncate(1);
        }
        let breaks = Tokens::new(text).breaks;
        let judging = self.judging();
        let placer = judging.placer();
        for (source, reading) in &sources {
            let Some(plan) = queries.marked_plan(reading, &breaks, context)? else {
                continue;
            };
            let mut answered = pool.found_inside(held, source + 1);
            let Some(plan) = self.with_marked_house(plan, &search.filters)? else {
                if answered {
                    break;
                }
                continue;
            };
            let mut found = Vec::new();
            let unmarked = plan.states_marker().then(|| plan.clone());
            for plan in plan.with_marked_forms().into_iter().chain(unmarked) {
                let index = held.len();
                let reading = Reading {
                    plan,
                    ..reading.clone()
                };
                stated.push(placer.resolve_after(
                    &reading,
                    &stated[0],
                    &held[0],
                    search.filters.countries,
                )?);
                held.push(reading);
                let mut alone = Pool::default();
                self.gather(
                    held,
                    stated,
                    index..index + 1,
                    search,
                    request,
                    accept,
                    &mut alone,
                )?;
                alone
                    .candidates
                    .retain(|candidate| candidate.hit.features.number == Some(true));
                answered |= alone.found_inside(held, held.len());
                found.append(&mut alone.candidates);
            }
            for mut candidate in found {
                candidate.hit.signals.reading = (*source).min(usize::from(u8::MAX)) as u8;
                pool.candidates.push(candidate);
            }
            if answered {
                break;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::test_corpus::*;
    use crate::test_support::TempDir;
    use crate::util::random::SplitMix64;
    use std::sync::LazyLock;

    const SEED: u64 = 300;
    const PAIRS: usize = 8;
    const LATIN: &str = "abcdefghijklmnopqrstuvwxyz";
    const CYRILLIC: &str = "абвгдежзиклмнопрстуфхцчшщюя";
    const JOINERS: [&str; 4] = [" ", ". ", ".", ""];

    struct Pair {
        street: String,
        number: String,
        marked: String,
        plain_id: String,
        marked_id: String,
        plain_town: String,
        marked_town: String,
        plain_at: [f64; 2],
        marked_at: [f64; 2],
    }

    fn word(random: &mut SplitMix64, letters: &str, from: usize, to: usize) -> String {
        let letters = letters.chars().collect::<Vec<_>>();
        (0..from + random.below(to - from + 1))
            .map(|_| letters[random.below(letters.len())])
            .collect()
    }

    static PAIRED: LazyLock<Vec<Pair>> = LazyLock::new(|| {
        let mut random = SplitMix64(SEED);
        (0..PAIRS)
            .map(|index| {
                let letters = if index % 2 == 0 { LATIN } else { CYRILLIC };
                let marker = word(&mut random, letters, 2, 6);
                let number = if index % 4 < 2 {
                    100 + random.below(300)
                } else {
                    1 + random.below(99)
                };
                let joiner = JOINERS[index / 2 % JOINERS.len()];
                let name = |random: &mut SplitMix64| word(random, letters, 7, 10);
                let lon = -170.0 + index as f64 * 20.0;
                Pair {
                    street: name(&mut random),
                    number: number.to_string(),
                    marked: format!("{marker}{joiner}{number}"),
                    plain_id: format!("osm:node:{}", 10_000 + index),
                    marked_id: format!("osm:node:{}", 20_000 + index),
                    plain_town: name(&mut random),
                    marked_town: name(&mut random),
                    plain_at: [lon, 10.0],
                    marked_at: [lon, 40.0],
                }
            })
            .collect()
    });

    static GENERATED: LazyLock<TempDir> = LazyLock::new(|| {
        corpus("search-marked-numbers", |writer| {
            for pair in &*PAIRED {
                for (id, number, town, at) in [
                    (
                        &pair.plain_id,
                        &pair.number,
                        &pair.plain_town,
                        pair.plain_at,
                    ),
                    (
                        &pair.marked_id,
                        &pair.marked,
                        &pair.marked_town,
                        pair.marked_at,
                    ),
                ] {
                    let record = address_record(id, number, &pair.street, Some(town), None);
                    write_located(writer, record, at, None);
                }
            }
        })
    });

    impl Pair {
        fn queries(&self) -> [String; 4] {
            [
                format!("{} {}", self.number, self.street),
                format!("{} {}", self.street, self.number),
                format!("{} {}", self.marked, self.street),
                format!("{} {}", self.street, self.marked),
            ]
        }
    }

    fn around([lon, lat]: [f64; 2]) -> BoundingBox {
        BoundingBox {
            min_lon: lon - 0.1,
            min_lat: lat - 0.1,
            max_lon: lon + 0.1,
            max_lat: lat + 0.1,
        }
    }

    fn answered(searcher: &TextSearcher, options: &TextSearchOptions) -> Vec<TextSearchHit> {
        searcher.search(options).expect("search")
    }

    fn without_markers(searcher: &TextSearcher, options: &TextSearchOptions) -> Vec<TextSearchHit> {
        READS_MARKED_NUMBERS.set(false);
        let hits = searcher.search(options);
        READS_MARKED_NUMBERS.set(true);
        hits.expect("search")
    }

    #[test]
    fn a_house_is_found_by_its_stored_number_and_by_the_bare_number() {
        let searcher = TextSearcher::open(&*GENERATED).expect("searcher");
        for pair in &*PAIRED {
            for query in pair.queries() {
                let hits = answered(&searcher, &TextSearchOptions::new(&query, 5));
                let mut ids = hit_ids(&hits);
                ids.sort_unstable();
                assert_eq!(ids, [&pair.plain_id, &pair.marked_id], "{query}");
            }
        }
    }

    #[test]
    fn the_favoured_house_leads_however_its_number_is_written() {
        let searcher = TextSearcher::open(&*GENERATED).expect("searcher");
        for pair in &*PAIRED {
            for query in pair.queries() {
                for (id, town, at) in [
                    (&pair.plain_id, &pair.plain_town, pair.plain_at),
                    (&pair.marked_id, &pair.marked_town, pair.marked_at),
                ] {
                    let near = TextSearchOptions {
                        focus: Some(at),
                        ..TextSearchOptions::new(&query, 5)
                    };
                    let within = TextSearchOptions {
                        bbox: Some(around(at)),
                        ..TextSearchOptions::new(&query, 5)
                    };
                    let named = TextSearchOptions::new(format!("{query}, {town}"), 5);
                    for options in [near, within, named] {
                        let hits = answered(&searcher, &options);
                        assert_eq!(hits[0].record.id, *id, "{options:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn the_marker_breaks_a_tie_nothing_else_does() {
        let searcher = TextSearcher::open(&*GENERATED).expect("searcher");
        for pair in &*PAIRED {
            let [bare, _, marked, _] = pair.queries();
            for (query, first) in [(bare, &pair.plain_id), (marked, &pair.marked_id)] {
                let hits = answered(&searcher, &TextSearchOptions::new(&query, 5));
                assert_eq!(hits[0].record.id, *first, "{query}");
            }
        }
    }

    fn keeps_the_order(pack: &TempDir, queries: Vec<String>) {
        let searcher = TextSearcher::open(pack).expect("searcher");
        let mut checked = 0;
        for query in queries {
            let options = TextSearchOptions::new(&query, 40);
            let mut before = without_markers(&searcher, &options);
            before
                .retain(|hit| !hit.fallback && hit.matched.housenumber == Some(PartMatch::Matched));
            let mut after = answered(&searcher, &options);
            after.retain(|hit| before.iter().any(|held| held.record_id == hit.record_id));
            checked += before.len();
            assert_eq!(hit_ids(&after), hit_ids(&before), "{query}");
        }
        assert!(checked > 0);
    }

    #[test]
    fn houses_found_without_markers_stay_in_the_same_order() {
        let queries = PAIRED.iter().flat_map(|pair| {
            pair.queries()
                .into_iter()
                .flat_map(|query| [format!("{query}, {}", pair.plain_town), query])
        });
        keeps_the_order(&GENERATED, queries.collect());
    }

    #[test]
    fn stored_houses_found_without_markers_stay_in_the_same_order() {
        keeps_the_order(&NUMBERS, stored_queries(&NUMBERS));
        keeps_the_order(&RANKING, stored_queries(&RANKING));
    }

    #[test]
    fn a_query_without_a_number_is_answered_as_without_markers() {
        for (pack, queries) in [
            (
                &*GENERATED,
                PAIRED
                    .iter()
                    .flat_map(|pair| {
                        [
                            pair.street.clone(),
                            pair.marked_town.clone(),
                            format!("{}, {}", pair.street, pair.marked_town),
                        ]
                    })
                    .collect::<Vec<_>>(),
            ),
            (
                &*NUMBERS,
                stored_queries(&NUMBERS)
                    .into_iter()
                    .map(|query| query.replace(|character: char| character.is_ascii_digit(), ""))
                    .filter(|query| query.chars().any(char::is_alphabetic))
                    .collect(),
            ),
        ] {
            let searcher = TextSearcher::open(pack).expect("searcher");
            for query in queries {
                let options = TextSearchOptions::new(&query, 40);
                let before = without_markers(&searcher, &options);
                assert_eq!(
                    hit_ids(&answered(&searcher, &options)),
                    hit_ids(&before),
                    "{query}"
                );
            }
        }
    }

    static FLATS: LazyLock<TempDir> = LazyLock::new(|| {
        corpus("search-flat-numbers", |writer| {
            let mut random = SplitMix64(SEED);
            for unit in 0..90 {
                let unit = word(&mut random, LATIN, 4, 8) + &"x".repeat(unit % 3);
                for number in 1..4 {
                    let id = format!("osm:node:{}", 30_000 + random.below(1 << 30));
                    let mut flat =
                        address_record(&id, &number.to_string(), "Quarry Road", None, None);
                    flat.address.unit = Some(unit.clone());
                    let lon = random.below(100) as f64;
                    write_located(writer, flat, [lon, 20.0], None);
                }
            }
            let marked = address_record("osm:node:29001", "No 2", "Station Road", None, None);
            write_located(writer, marked, [101.0, 3.0], None);
            let plain = address_record("osm:node:29002", "2", "Harbour Road", None, None);
            write_located(writer, plain, [102.0, 3.0], None);
        })
    });

    fn work_of(searcher: &TextSearcher, query: &str) -> [usize; 3] {
        for counter in [&TEXT_SEARCHES, &MARKER_PROBES, &MARKER_LOOKUPS] {
            counter.set(0);
        }
        answered(searcher, &TextSearchOptions::new(query, 5));
        [&TEXT_SEARCHES, &MARKER_PROBES, &MARKER_LOOKUPS].map(std::thread::LocalKey::get)
    }

    #[test]
    fn a_word_that_only_names_flats_marks_no_house() {
        let searcher = TextSearcher::open(&*FLATS).expect("searcher");
        assert_eq!(searcher.marker_words.0, ["no "]);
    }

    #[test]
    fn a_number_written_without_a_word_costs_no_search_unless_a_marked_house_is_there() {
        let searcher = TextSearcher::open(&*FLATS).expect("searcher");
        for (query, probes) in [
            ("1 Quarry Road", 0),
            ("3 Quarry Road", 0),
            ("2 Quarry Road", 1),
            ("2 Harbour Road", 1),
        ] {
            READS_MARKED_NUMBERS.set(false);
            let [plain, ..] = work_of(&searcher, query);
            READS_MARKED_NUMBERS.set(true);
            let [searches, probed, lookups] = work_of(&searcher, query);
            assert_eq!(searches, plain, "{query}");
            assert!(probed <= probes, "{query}: {probed}");
            assert!(
                lookups <= 8 * searcher.marker_words.0.len(),
                "{query}: {lookups}"
            );
        }
        let hits = answered(&searcher, &TextSearchOptions::new("2 Station Road", 5));
        assert_eq!(hits[0].record.id, "osm:node:29001");
    }

    #[test]
    fn a_bare_number_finds_houses_after_the_commonest_words_only() {
        let mut random = SplitMix64(SEED);
        let common = (0..UNWRITTEN_WORDS)
            .map(|_| word(&mut random, CYRILLIC, 5, 9))
            .collect::<Vec<_>>();
        let pack = corpus("search-many-markers", |writer| {
            let houses = common
                .iter()
                .flat_map(|word| [(word.as_str(), 5), (word, 6)]);
            for (index, (word, number)) in houses.chain([("дв", 5)]).enumerate() {
                let id = format!("osm:node:{}", 40_000 + index);
                let street = format!("{word} Lane");
                let house = address_record(&id, &format!("{word} {number}"), &street, None, None);
                write_located(writer, house, [index as f64, 20.0], None);
            }
        });
        let searcher = TextSearcher::open(&pack).expect("searcher");
        let first = |query: &str| {
            let hits = answered(&searcher, &TextSearchOptions::new(query, 1));
            hits.first()
                .filter(|hit| hit.matched.housenumber == Some(PartMatch::Matched))
                .map(|hit| hit.record.id.clone())
        };
        let last = format!("osm:node:{}", 40_000 + 2 * UNWRITTEN_WORDS);
        assert_eq!(first("5 дв Lane"), None);
        assert_eq!(first("дв 5, дв Lane"), Some(last));
        assert_eq!(
            first(&format!("5 {} Lane", common[0])).as_deref(),
            Some("osm:node:40000")
        );
    }

    fn stored_queries(pack: &TempDir) -> Vec<String> {
        let searcher = TextSearcher::open(pack).expect("searcher");
        let mut labels = (0..searcher.pack.records().record_count())
            .map(|row| searcher.pack.record_summary(row).expect("summary").label)
            .collect::<Vec<_>>();
        labels.sort_unstable();
        labels.dedup();
        labels
    }
}
