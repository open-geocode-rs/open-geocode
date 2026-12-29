use crate::{
    error::Result,
    parse::lattice,
    record::Layer,
    search::{
        Completion, Request, TextAutocompleteOptions, TextSearchHit, TextSearcher, TypedPlaces,
        autocomplete_number, autocomplete_query_tokens, search_key, within_bias, words_start_as,
    },
};

use super::{WEAK_ROW, is_place};

const STREETS_READ: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadAs {
    Name,
    Kind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Called {
    Otherwise,
    Begun,
    ButForItsDirection,
    AsTyped,
}

#[derive(Debug)]
struct TypedName {
    words: Vec<String>,
    forms: Vec<Vec<String>>,
}

impl TypedName {
    fn of(words: Vec<String>) -> Self {
        let forms = words
            .iter()
            .map(|word| lattice::forms_both_ways(word))
            .collect();
        Self { words, forms }
    }

    fn says(&self, name: &[&str]) -> bool {
        self.words.len() == name.len()
            && (self.words.iter().zip(&self.forms).zip(name)).all(|((typed, forms), word)| {
                typed == word || forms.iter().any(|form| form == word)
            })
    }

    fn calls(&self, name: &str, is_direction: impl Fn(&str) -> bool) -> Called {
        let said = name.split_whitespace().collect::<Vec<_>>();
        let undirected = || {
            let first = said.iter().position(|word| !is_direction(word))?;
            let last = said.iter().rposition(|word| !is_direction(word))?;
            let rest = &said[first..=last];
            (rest.len() > 1).then_some(rest)
        };
        if self.says(&said) {
            Called::AsTyped
        } else if undirected().is_some_and(|name| self.says(name)) {
            Called::ButForItsDirection
        } else if words_start_as(name, &self.words, false) {
            Called::Begun
        } else {
            Called::Otherwise
        }
    }

    fn may_be_shortened(&self) -> bool {
        self.forms.iter().any(|forms| !forms.is_empty())
    }
}

impl TextSearcher {
    pub(crate) fn seat_typed_street(
        &self,
        options: &TextAutocompleteOptions,
        places: &TypedPlaces<'_>,
        read_as: ReadAs,
        hits: &mut Vec<TextSearchHit>,
        rows: usize,
    ) -> Result<()> {
        let key = search_key(options.query.trim()).unwrap_or_default();
        let words = autocomplete_query_tokens(&key);
        if options.layer.is_some() || words.is_empty() || autocomplete_number(&words).is_some() {
            return Ok(());
        }
        let typed = TypedName::of(words);
        let called = hits
            .iter()
            .map(|hit| self.called(&typed, hit))
            .collect::<Result<Vec<_>>>()?;
        let mut street = None::<(Called, TextSearchHit)>;
        for (hit, &called) in hits.iter().zip(&called) {
            keep_better(&mut street, called, hit, options.focus);
        }
        if street
            .as_ref()
            .is_none_or(|(called, _)| *called < Called::AsTyped)
        {
            self.look_for_street(options, &typed, places.request(), &mut street)?;
        }
        let Some((street_called, street)) = street else {
            return Ok(());
        };
        let leads = street_called >= Called::ButForItsDirection && read_as == ReadAs::Name;
        if !leads && (options.focus.is_none() || rows <= WEAK_ROW) {
            return Ok(());
        }
        let goes_before = |(hit, &called): (&TextSearchHit, &Called)| {
            called >= Called::ButForItsDirection.max(street_called)
                || called == Called::Begun && (!leads || is_place(&hit.record.layer))
        };
        let before = hits
            .iter()
            .zip(&called)
            .take_while(|row| goes_before(*row))
            .count();
        let called_so = called
            .iter()
            .rposition(|called| *called == Called::AsTyped)
            .map_or(0, |last| last + 1);
        let highest = if leads { 0 } else { called_so.max(WEAK_ROW) };
        let seat = before
            .max(highest)
            .min(rows.saturating_sub(1))
            .min(hits.len());
        let from = hits
            .iter()
            .position(|hit| hit.record_id == street.record_id);
        if from.is_some_and(|from| from <= seat) || places.placement(&street)?.is_outside() {
            return Ok(());
        }
        if let Some(from) = from {
            hits.remove(from);
        }
        if from.is_none_or(|from| from >= rows) && hits.len() >= rows {
            let gives_way = (seat..rows).rfind(|&at| !is_place(&hits[at].record.layer));
            match gives_way {
                Some(at) => hits[at..rows].rotate_left(1),
                None if !leads => return Ok(()),
                None => {}
            }
        }
        hits.insert(seat, street);
        Ok(())
    }

    pub(crate) fn seat_typed_name_before_houses(
        &self,
        query: &str,
        hits: &mut [TextSearchHit],
    ) -> Result<()> {
        let is_house = |hit: &TextSearchHit| hit.features.number == Some(true);
        let Some(house) = hits.first().filter(|hit| is_house(hit)) else {
            return Ok(());
        };
        let key = search_key(query.trim()).unwrap_or_default();
        let words = autocomplete_query_tokens(&key);
        let address = &house.record.address;
        let mut street = words.clone();
        if let Some(number) = address.housenumber.as_deref().and_then(search_key)
            && let Some(at) = street.iter().position(|word| *word == number)
        {
            street.remove(at);
        }
        let named = address.street.as_deref().and_then(search_key);
        let is_typed_out = named.is_some_and(|named| {
            TypedName::of(street).calls(&named, |word| self.is_direction(word)) > Called::Begun
        });
        if is_typed_out {
            return Ok(());
        }
        let typed = TypedName::of(words);
        let mut seat = 0;
        for at in 0..hits.len() {
            if hits[at].record.layer == Layer::Poi.as_str()
                && self.called(&typed, &hits[at])? == Called::AsTyped
            {
                hits[seat..=at].rotate_right(1);
                seat += 1;
            }
        }
        Ok(())
    }

    fn is_direction(&self, word: &str) -> bool {
        self.tagger.dictionaries().is_direction(word)
    }

    fn look_for_street(
        &self,
        options: &TextAutocompleteOptions,
        typed: &TypedName,
        request: &Request,
        best: &mut Option<(Called, TextSearchHit)>,
    ) -> Result<()> {
        let streets = TextAutocompleteOptions {
            layer: Some(Layer::Street.as_str().to_string()),
            limit: STREETS_READ,
            ..options.clone()
        };
        let completions: &[_] = if typed.may_be_shortened() {
            &[Completion::InOrder, Completion::AllWords]
        } else {
            &[Completion::InOrder]
        };
        for &completion in completions {
            for street in self
                .completion(request)
                .autocomplete_as(&streets, completion)?
            {
                let called = self.called(typed, &street)?;
                keep_better(best, called, &street, options.focus);
            }
            if best
                .as_ref()
                .is_some_and(|(called, _)| *called == Called::AsTyped)
            {
                break;
            }
        }
        Ok(())
    }

    fn called(&self, typed: &TypedName, hit: &TextSearchHit) -> Result<Called> {
        let names = self.rank_names(hit)?;
        Ok(names
            .own
            .iter()
            .chain(&names.alt)
            .filter_map(|name| name.words.as_deref())
            .map(|name| typed.calls(name, |word| self.is_direction(word)))
            .max()
            .unwrap_or(Called::Otherwise))
    }
}

fn keep_better(
    best: &mut Option<(Called, TextSearchHit)>,
    called: Called,
    hit: &TextSearchHit,
    focus: Option<[f64; 2]>,
) {
    let least = best.as_ref().map_or(Called::Otherwise, |(best, _)| *best);
    if called > least
        && hit.record.layer == Layer::Street.as_str()
        && focus.is_none_or(|focus| within_bias(hit, focus))
    {
        *best = Some((called, hit.clone()));
    }
}
