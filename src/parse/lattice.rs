use crate::country::CountryCode;

mod abbreviations;
mod cut;
mod decode;
pub mod dictionary;
mod features;
mod forward_backward;
pub mod postcode;
pub(crate) mod training;
pub mod weights;

use std::{
    cell::RefCell,
    collections::HashMap,
    fmt,
    rc::Rc,
    sync::{Arc, OnceLock},
};

use crate::error::Result;
use levenshtein_automata::LevenshteinAutomatonBuilder;
use unicode_script::{Script, UnicodeScript};

use self::{
    decode::Lattice,
    dictionary::{Dictionaries, Field, Match},
    features::{FeatureSet, TokenInfo},
    postcode::Table,
    weights::Weights,
};
use super::types::{Label, Tagged, Tagger};
use crate::util::street_words::expand_address_abbreviations;
use crate::util::street_words::expand_final_direction;
use crate::{
    container::Container,
    pack::places,
    record::PlaceLayer,
    util::fold::{Piece, search_key, search_pieces, search_spans},
    util::memo::Memo,
};

pub const MAX_SPAN_TOKENS: usize = 5;
pub const MAX_UNSPACED_SPAN: usize = 10;
pub const N_BEST: usize = 3;
const MAX_COUNTRY_TOKENS: usize = 4;
const CONSTRAINED_PATHS: usize = 8;
const MAX_CANDIDATE_COUNTRIES: usize = 3;
const MIN_FUZZY_CHARS: usize = 4;
const TWO_EDIT_CHARS: usize = 8;
const MAX_TWO_EDIT_CHARS: usize = 16;
const MAX_FUZZY_CHARS: usize = 32;
const MIN_FUZZY_POI_CHARS: usize = 6;
const MIN_PREFIX_CHARS: usize = 2;
const FIELD_BREAKS: [char; 4] = [',', ';', '\n', '|'];
pub const JOINERS: [char; 3] = ['.', '/', '-'];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tokens {
    pub words: Vec<String>,
    pub breaks: Vec<bool>,
    pub joiners: Vec<Option<char>>,
}

impl Tokens {
    pub fn new(text: &str) -> Self {
        let mut tokens = Self::default();
        let mut pending_break = false;
        let mut gap = Gap::None;
        search_pieces(text, |piece| match piece {
            Piece::Word(word) => {
                tokens.push(word.to_string(), pending_break, gap.joiner());
                pending_break = false;
                gap = Gap::None;
            }
            Piece::Gap(character) => {
                gap = match gap {
                    Gap::None if JOINERS.contains(&character) => Gap::Joiner(character),
                    _ => Gap::Other,
                };
                if FIELD_BREAKS.contains(&character) && !tokens.words.is_empty() {
                    pending_break = true;
                }
            }
        });
        tokens
    }

    pub fn from_words<S: AsRef<str>>(words: &[S]) -> Self {
        Self {
            words: words.iter().map(|word| word.as_ref().to_string()).collect(),
            breaks: vec![false; words.len()],
            joiners: vec![None; words.len()],
        }
    }

    pub(crate) fn prefix(&self, end: usize) -> Self {
        Self {
            words: self.words[..end].to_vec(),
            breaks: self.breaks[..end].to_vec(),
            joiners: self.joiners[..end].to_vec(),
        }
    }

    pub(crate) fn push(&mut self, word: String, break_before: bool, joiner: Option<char>) {
        let first = self.words.is_empty();
        self.breaks.push(break_before && !first);
        self.joiners.push(joiner.filter(|_| !first));
        self.words.push(word);
    }

    pub fn len(&self) -> usize {
        self.words.len()
    }

    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
    }
}

const UNSPACED_SCRIPTS: [Script; 7] = [
    Script::Han,
    Script::Hiragana,
    Script::Katakana,
    Script::Thai,
    Script::Lao,
    Script::Khmer,
    Script::Myanmar,
];

pub fn is_unspaced(character: char) -> bool {
    if character.is_ascii() {
        return false;
    }
    let scripts = character.script_extension();
    !scripts.is_common()
        && !scripts.is_inherited()
        && UNSPACED_SCRIPTS
            .iter()
            .any(|script| scripts.contains_script(*script))
}

fn is_neutral(word: &str) -> bool {
    !word.is_empty()
        && word.chars().all(|character| {
            let scripts = character.script_extension();
            scripts.is_common() || scripts.is_inherited()
        })
}

pub(crate) const NUMBER_MARKERS: &str = include_str!("lattice/data/house_number_markers.txt");
pub(crate) const PLACE_MARKERS: &str = include_str!("lattice/data/glue_markers.txt");
const NUMERALS: &str = include_str!("lattice/data/numerals.tsv");

pub fn numeral_value(character: char) -> Option<u32> {
    static TABLE: OnceLock<HashMap<char, u32>> = OnceLock::new();
    TABLE
        .get_or_init(|| {
            NUMERALS
                .lines()
                .filter_map(|line| {
                    let (character, value) = line.split_once('\t')?;
                    let mut chars = character.chars();
                    let character = chars.next().filter(|_| chars.next().is_none())?;
                    Some((character, value.trim().parse().ok()?))
                })
                .collect()
        })
        .get(&character)
        .copied()
}

pub fn is_numeral(character: char) -> bool {
    character.is_numeric() || numeral_value(character).is_some()
}

fn after_number_sign(text: &str) -> Vec<bool> {
    let mut signed = Vec::new();
    let mut sign = false;
    search_pieces(text, |piece| match piece {
        Piece::Word(_) => {
            signed.push(sign && !signed.is_empty());
            sign = false;
        }
        Piece::Gap('#') => sign = true,
        Piece::Gap(character) => sign &= character.is_whitespace(),
    });
    signed
}

pub fn mask_numerals(key: &str) -> Option<String> {
    let mut masked = String::with_capacity(key.len());
    let mut numbered = false;
    for character in key.chars() {
        if is_numeral(character) {
            if !masked.ends_with('#') {
                masked.push('#');
            }
            numbered = true;
        } else {
            masked.push(character);
        }
    }
    (numbered && masked.chars().any(char::is_alphabetic)).then_some(masked)
}

pub fn dictionary_key(name: &str) -> Option<String> {
    let normalized = search_key(name)?;
    if normalized.is_ascii() {
        return Some(normalized);
    }
    let words = normalized.split(' ').collect::<Vec<_>>();
    let units = Units::of(&Tokens::from_words(&words));
    Some(units.key(0, units.len()))
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Units {
    pub tokens: Tokens,
    pub token_of: Vec<usize>,
    pub glued: Vec<bool>,
}

impl Units {
    pub fn of(tokens: &Tokens) -> Self {
        let mut units = Self {
            tokens: Tokens::default(),
            token_of: Vec::with_capacity(tokens.len()),
            glued: Vec::with_capacity(tokens.len()),
        };
        for (index, word) in tokens.words.iter().enumerate() {
            if !word.chars().any(is_unspaced) {
                units.push(tokens, index, word.clone(), true);
                continue;
            }
            let mut first = true;
            let mut run = String::new();
            for character in word.chars() {
                if is_unspaced(character) {
                    if !run.is_empty() {
                        units.push(tokens, index, std::mem::take(&mut run), first);
                        first = false;
                    }
                    units.push(tokens, index, character.to_string(), first);
                    first = false;
                } else {
                    run.push(character);
                }
            }
            if !run.is_empty() {
                units.push(tokens, index, run, first);
            }
        }
        units
    }

    fn push(&mut self, tokens: &Tokens, index: usize, text: String, first: bool) {
        let glued = !first
            || (!tokens.breaks[index]
                && tokens.joiners[index].is_none()
                && self.tokens.words.last().is_some_and(|before| {
                    let unspaced_before = before.chars().last().is_some_and(is_unspaced);
                    let unspaced_after = text.chars().next().is_some_and(is_unspaced);
                    (unspaced_before && (unspaced_after || is_neutral(&text)))
                        || (unspaced_after && is_neutral(before))
                }));
        self.tokens.push(
            text,
            first && tokens.breaks[index],
            tokens.joiners[index].filter(|_| first),
        );
        self.token_of.push(index);
        self.glued.push(glued);
    }

    pub fn len(&self) -> usize {
        self.tokens.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tokens.is_empty()
    }

    fn key(&self, start: usize, end: usize) -> String {
        let mut key = String::new();
        for index in start..end {
            if index > start && !self.glued[index] {
                key.push(' ');
            }
            key.push_str(&self.tokens.words[index]);
        }
        key
    }

    fn runs(&self) -> Vec<(usize, usize)> {
        let mut runs = Vec::new();
        let mut start = 0;
        for end in 1..=self.len() {
            if end == self.len() || !self.glued[end] {
                if end - start > 1 {
                    runs.push((start, end));
                }
                start = end;
            }
        }
        runs
    }

    fn unspaced(&self, start: usize, end: usize) -> bool {
        self.glued[start + 1..end].iter().all(|glued| *glued)
    }

    fn of_tokens(&self, start: usize, end: usize) -> (usize, usize) {
        let first = |token: usize| self.token_of.partition_point(|of| *of < token);
        (first(start), first(end))
    }

    pub fn expand(&self, labels: &[Label]) -> Vec<Label> {
        self.token_of.iter().map(|token| labels[*token]).collect()
    }

    pub fn collapse(&self, labels: &[Label]) -> Vec<Label> {
        let mut out: Vec<Label> = Vec::new();
        let mut counts = [0usize; Label::ALL.len()];
        let mut first_seen = [usize::MAX; Label::ALL.len()];
        for (index, label) in labels.iter().enumerate() {
            let label = *label as usize;
            counts[label] += self.tokens.words[index].chars().count();
            first_seen[label] = first_seen[label].min(index);
            let last_of_token = self.token_of.get(index + 1) != Some(&self.token_of[index]);
            if last_of_token {
                let best = (0..Label::ALL.len())
                    .filter(|label| counts[*label] > 0)
                    .max_by(|left, right| {
                        counts[*left]
                            .cmp(&counts[*right])
                            .then(first_seen[*right].cmp(&first_seen[*left]))
                    })
                    .map_or(Label::Other, |label| Label::ALL[label]);
                out.push(best);
                counts = [0; Label::ALL.len()];
                first_seen = [usize::MAX; Label::ALL.len()];
            }
        }
        out
    }

    pub fn pieces(&self, segments: &[(usize, usize, Label)]) -> Vec<Tagged> {
        self.corrected_pieces(segments, &[]).0
    }

    fn corrected_pieces(
        &self,
        segments: &[(usize, usize, Label)],
        corrections: &[(usize, usize, Label, String)],
    ) -> (Vec<Tagged>, Vec<Option<String>>) {
        let by_unit = self.unit_corrections(segments, corrections);
        let mut pieces: Vec<Tagged> = Vec::with_capacity(segments.len());
        let mut corrected: Vec<Option<String>> = Vec::with_capacity(segments.len());
        let mut open_run = false;
        for &(start, end, label) in segments {
            let single = end - start == 1;
            for (unit, correction) in (start..end).zip(&by_unit[start..end]) {
                let word = &self.tokens.words[unit];
                let joins = self.glued[unit]
                    && (unit > start || (single && open_run) || label == Label::Street);
                match pieces.last_mut() {
                    Some(last) if joins && last.label == label => {
                        last.token.push_str(word);
                        *corrected.last_mut().expect("one per piece") = None;
                    }
                    _ => {
                        pieces.push(Tagged {
                            token: word.clone(),
                            label,
                        });
                        corrected.push(correction.clone());
                    }
                }
            }
            open_run = single;
        }
        (pieces, corrected)
    }

    fn unit_corrections(
        &self,
        segments: &[(usize, usize, Label)],
        corrections: &[(usize, usize, Label, String)],
    ) -> Vec<Option<String>> {
        let mut labels = vec![Label::Other; self.len()];
        for &(start, end, label) in segments {
            labels[start..end].fill(label);
        }
        let mut candidates = corrections
            .iter()
            .filter(|(start, end, label, _)| labels[*start..*end].iter().all(|at| at == label))
            .collect::<Vec<_>>();
        candidates.sort_by_key(|(start, end, label, _)| {
            (
                !segments.contains(&(*start, *end, *label)),
                std::cmp::Reverse(end - start),
            )
        });
        let mut by_unit = vec![None; self.len()];
        let mut decided = vec![false; self.len()];
        for (start, end, _, name) in candidates {
            if decided[*start..*end].iter().any(|decided| *decided) {
                continue;
            }
            if let Some(words) = self.correction(*start, *end, name) {
                for (unit, word) in (*start..*end).zip(words) {
                    by_unit[unit] = word;
                    decided[unit] = true;
                }
            }
        }
        by_unit
    }

    fn correction(&self, start: usize, end: usize, name: &str) -> Option<Vec<Option<String>>> {
        if self.glued[start..end].iter().any(|glued| *glued) {
            return None;
        }
        let expanded = expand_key(&self.key(start, end));
        let written = expanded.split(' ').collect::<Vec<_>>();
        let named = name.split(' ').collect::<Vec<_>>();
        (written.len() == end - start && named.len() == written.len()).then(|| {
            written
                .iter()
                .zip(named)
                .map(|(written, named)| (*written != named).then(|| named.to_string()))
                .collect()
        })
    }
}

#[derive(Debug, Clone, Copy)]
enum Gap {
    None,
    Joiner(char),
    Other,
}

impl Gap {
    fn joiner(self) -> Option<char> {
        match self {
            Self::Joiner(character) => Some(character),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlaceNesting {
    #[default]
    Unchecked,
    Nested,
    Apart,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedQuery {
    pub tokens: Vec<Tagged>,
    pub pieces: Vec<Tagged>,
    pub corrections: Vec<Option<String>>,
    pub country: Option<CountryCode>,
    pub score: f32,
    pub nesting: PlaceNesting,
    pub towns_apart: bool,
}

impl ParsedQuery {
    pub fn words(&self, label: Label) -> impl Iterator<Item = &str> {
        self.tokens
            .iter()
            .filter(move |tagged| tagged.label == label)
            .map(|tagged| tagged.token.as_str())
    }
}

#[derive(Debug)]
pub struct Explanation {
    lattice: Lattice,
    signed: Vec<bool>,
    pub best: f32,
}

fn signed_allows(lattice: &Lattice, signed: &[bool], span: &decode::Span, label: Label) -> bool {
    label == Label::Unit
        || !(span.start..span.end)
            .any(|unit| signed.get(lattice.units.token_of[unit]) == Some(&true))
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LabelSet(u16);

impl LabelSet {
    pub fn with(self, label: Label) -> Self {
        Self(self.0 | (1 << label as u16))
    }

    pub fn contains(self, label: Label) -> bool {
        self.0 & (1 << label as u16) != 0
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }
}

pub struct LatticeTagger {
    dictionaries: Dictionaries,
    places: Option<Arc<places::Reader>>,
    postcodes: &'static Table,
    weights: Weights,
    near_names: Memo<(Field, u8, String), Option<(String, Match)>>,
}

pub(crate) fn automaton_builder(edits: u8) -> &'static LevenshteinAutomatonBuilder {
    static BUILDERS: [OnceLock<LevenshteinAutomatonBuilder>; 2] =
        [OnceLock::new(), OnceLock::new()];
    BUILDERS[usize::from(edits - 1)].get_or_init(|| LevenshteinAutomatonBuilder::new(edits, true))
}

pub(crate) fn other_forms(word: &str) -> Vec<String> {
    let table = abbreviations::abbreviations();
    let mut forms = table.full_forms(word).to_vec();
    for form in table.unglued(word) {
        if !forms.contains(&form) {
            forms.push(form);
        }
    }
    for (spelled, alike) in SPELLED_ALIKE {
        if word.contains(spelled) {
            let form = word.replace(spelled, alike);
            if !forms.contains(&form) {
                forms.push(form);
            }
        }
    }
    forms
}

const SPELLED_ALIKE: [(&str, &str); 2] = [("ij", "y"), ("y", "ij")];

pub(crate) fn forms_both_ways(word: &str) -> Vec<String> {
    let mut forms = other_forms(word);
    for form in abbreviations::abbreviations().short_forms(word) {
        if !form.contains(' ') && !forms.contains(form) {
            forms.push(form.clone());
        }
    }
    forms
}

pub(crate) struct AbbreviationText {
    pub(crate) text: String,
    pub(crate) form: &'static str,
}

pub(crate) fn abbreviation_texts(text: &str) -> Vec<AbbreviationText> {
    #[cfg(test)]
    if ABBREVIATIONS_OFF.get() {
        return Vec::new();
    }
    let spans = search_spans(text);
    let characters = text.chars().collect::<Vec<_>>();
    let words = spans
        .iter()
        .map(|span| span.key.as_str())
        .collect::<Vec<_>>();
    abbreviations::abbreviations()
        .rewritten(&words)
        .into_iter()
        .filter_map(|(range, form)| {
            let (start, end) = (spans[range.start].start, spans[range.end - 1].end());
            if characters[start..end]
                .iter()
                .any(|gap| FIELD_BREAKS.contains(gap))
            {
                return None;
            }
            let after = &characters[end..];
            let (dot, after) = match after {
                ['.', after @ ..] => (" ", after),
                _ => ("", after),
            };
            let text = characters[..start]
                .iter()
                .copied()
                .chain(form.chars())
                .chain(dot.chars())
                .chain(after.iter().copied())
                .collect();
            Some(AbbreviationText { text, form })
        })
        .collect()
}

#[cfg(test)]
thread_local! {
    pub(crate) static ABBREVIATIONS_OFF: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(crate) fn abbreviations_written_apart() -> Vec<(String, String)> {
    let mut pairs = abbreviations::abbreviations()
        .apart
        .iter()
        .filter(|(short, _)| short.contains(' '))
        .flat_map(|(short, fulls)| fulls.iter().map(|full| (short.clone(), full.clone())))
        .collect::<Vec<_>>();
    pairs.sort();
    pairs
}

pub(crate) fn full_form(word: &str) -> Option<&'static str> {
    abbreviations::abbreviations()
        .full_forms(word)
        .iter()
        .map(String::as_str)
        .min()
}

pub(crate) fn glued_stem(word: &str) -> Option<&str> {
    glued_parts(word).map(|(stem, _)| stem)
}

pub(crate) fn glued_parts(word: &str) -> Option<(&str, &str)> {
    abbreviations::abbreviations().split_glued(word)
}

impl fmt::Debug for LatticeTagger {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LatticeTagger")
            .field("dictionaries", &self.dictionaries)
            .field("places", &self.places)
            .finish_non_exhaustive()
    }
}

impl LatticeTagger {
    pub fn from_container(container: &Container) -> Result<Self> {
        let dictionaries = Dictionaries::open(container)?;
        let weights = Weights::from_container(container)?.unwrap_or_else(Weights::built_in);
        Ok(Self::new(dictionaries, weights))
    }

    pub fn new(dictionaries: Dictionaries, weights: Weights) -> Self {
        Self {
            dictionaries,
            places: None,
            postcodes: Table::global(),
            weights,
            near_names: Memo::default(),
        }
    }

    pub fn with_places(mut self, places: Arc<places::Reader>) -> Self {
        self.places = Some(places);
        self
    }

    pub fn cut(&self, tokens: &Tokens) -> Tokens {
        self.cut_unspaced(tokens).unwrap_or_else(|| tokens.clone())
    }

    fn cut_unspaced(&self, tokens: &Tokens) -> Option<Tokens> {
        tokens
            .words
            .iter()
            .any(|word| word.chars().any(is_unspaced))
            .then(|| cut::cut(tokens, &self.dictionaries))
    }

    pub fn dictionaries(&self) -> &Dictionaries {
        &self.dictionaries
    }

    pub fn weights(&self) -> &Weights {
        &self.weights
    }

    pub fn set_weights(&mut self, weights: Weights) {
        self.weights = weights;
    }

    pub(crate) fn into_weights(self) -> Weights {
        self.weights
    }

    pub fn names_street(&self, words: &[String]) -> bool {
        let Some(key) = dictionary_key(&words.join(" ")) else {
            return false;
        };
        let names = |key: &str| self.dictionaries.contains(Field::Street, key);
        names(&key)
            || names(&expand_key(&key))
            || spellings(&key).iter().any(|spelling| names(spelling))
    }

    pub fn parse(&self, query: &str) -> Vec<ParsedQuery> {
        self.parse_explained(query).0
    }

    pub fn parse_explained(&self, query: &str) -> (Vec<ParsedQuery>, Option<Explanation>) {
        self.parse_explained_n(query, N_BEST)
    }

    pub fn parse_explained_n(
        &self,
        query: &str,
        n: usize,
    ) -> (Vec<ParsedQuery>, Option<Explanation>) {
        self.parse_explained_in(query, n, &Suppression::default())
    }

    pub fn parse_address_line_n(
        &self,
        query: &str,
        n: usize,
    ) -> (Vec<ParsedQuery>, Option<Explanation>) {
        self.parse_explained_in(query, n, &Suppression::address_line())
    }

    fn parse_explained_in(
        &self,
        query: &str,
        n: usize,
        suppression: &Suppression,
    ) -> (Vec<ParsedQuery>, Option<Explanation>) {
        let tokens = Tokens::new(query);
        if tokens.is_empty() {
            return (Vec::new(), None);
        }
        let signed = after_number_sign(query);
        let lattice = self.lattice(&tokens, suppression);
        let mut parsed = self.parse_lattice(&tokens, &lattice, n, &signed);
        let mut explanation = Explanation {
            best: parsed.first().map_or(0.0, |parse| parse.score),
            lattice,
            signed,
        };
        let Some(at) = self.trailing_country(&tokens).filter(|&at| {
            !explanation
                .signed
                .get(at..)
                .unwrap_or_default()
                .contains(&true)
        }) else {
            return (parsed, Some(explanation));
        };
        let country = &tokens.words[at..];
        let prefix = tokens.prefix(at);
        let prefix_lattice = self.lattice(&prefix, suppression);
        let signed_prefix = &explanation.signed[..at.min(explanation.signed.len())];
        for mut reading in self.parse_lattice(&prefix, &prefix_lattice, n, signed_prefix) {
            let words = country.iter().map(|word| Tagged {
                token: word.clone(),
                label: Label::Country,
            });
            reading.tokens.extend(words.clone());
            reading.pieces.extend(words);
            reading
                .corrections
                .extend(std::iter::repeat_n(None, country.len()));
            match parsed.iter_mut().find(|held| held.tokens == reading.tokens) {
                Some(held) => held.score = held.score.max(reading.score),
                None => parsed.push(reading),
            }
        }
        Self::band(&mut parsed);
        parsed.truncate(n);
        if let Some(best) = parsed.first() {
            explanation.best = best.score;
        }
        (parsed, Some(explanation))
    }

    pub fn explain(
        &self,
        explanation: &Explanation,
        labels: impl Fn(&str) -> LabelSet,
    ) -> Option<f32> {
        let lattice = &explanation.lattice;
        let allowed = lattice
            .units
            .tokens
            .words
            .iter()
            .map(|word| labels(word))
            .collect::<Vec<_>>();
        let allows = |span: &decode::Span, label: Label| {
            signed_allows(lattice, &explanation.signed, span, label)
                && allowed[span.start..span.end]
                    .iter()
                    .all(|set| set.is_empty() || set.contains(label))
        };
        decode::best_allowed(lattice, &self.weights, &allows).map(|path| path.score)
    }

    fn trailing_country(&self, tokens: &Tokens) -> Option<usize> {
        (1..=MAX_COUNTRY_TOKENS.min(tokens.len().saturating_sub(1)))
            .rev()
            .map(|count| tokens.len() - count)
            .find(|&at| {
                tokens.joiners[at].is_none()
                    && dictionary_key(&tokens.words[at..].join(" ")).is_some_and(|key| {
                        self.dictionaries
                            .get(Field::Country, &key)
                            .is_some_and(|entry| entry.country.is_some())
                    })
            })
    }

    pub fn parse_tokens(&self, tokens: &Tokens, n: usize) -> Vec<ParsedQuery> {
        if tokens.is_empty() || n == 0 {
            return Vec::new();
        }
        let lattice = self.lattice(tokens, &Suppression::default());
        self.parse_lattice(tokens, &lattice, n, &[])
    }

    fn parse_lattice(
        &self,
        tokens: &Tokens,
        lattice: &Lattice,
        n: usize,
        signed: &[bool],
    ) -> Vec<ParsedQuery> {
        if n == 0 {
            return Vec::new();
        }
        let flat = |span: &decode::Span, label: Label| signed_allows(lattice, signed, span, label);
        let allows: Option<decode::Allows<'_>> = signed.contains(&true).then_some(&flat);
        let nesting = self.nesting(lattice);
        let mut paths = decode::best(lattice, &self.weights, n, allows);
        if !paths.iter().all(|path| {
            Self::is_well_formed(lattice, path) && nesting.of(path).nesting != PlaceNesting::Apart
        }) {
            let addresses = decode::best(lattice, &self.weights, n.max(CONSTRAINED_PATHS), allows)
                .into_iter()
                .filter(|path| Self::is_well_formed(lattice, path))
                .collect::<Vec<_>>();
            if !addresses.is_empty() {
                paths = addresses;
            }
        }
        let cut = self.cut_unspaced(tokens);
        let cut_units = cut.as_ref().map(Units::of);
        let (words, units) = cut
            .as_ref()
            .zip(cut_units.as_ref())
            .filter(|(_, units)| units.len() == lattice.units.len())
            .map_or((&tokens.words, &lattice.units), |(cut, units)| {
                (&cut.words, units)
            });
        let mut parsed = paths
            .into_iter()
            .map(|path| {
                let labels = path.labels(lattice);
                let verdict = nesting.of(&path);
                let (pieces, corrections) = lattice
                    .units
                    .corrected_pieces(&path.segments(lattice), &lattice.corrections);
                ParsedQuery {
                    tokens: words
                        .iter()
                        .zip(units.collapse(&labels))
                        .map(|(token, label)| Tagged {
                            token: token.clone(),
                            label,
                        })
                        .collect(),
                    pieces,
                    corrections,
                    country: path.country,
                    score: path.score,
                    nesting: verdict.nesting,
                    towns_apart: verdict.towns_apart,
                }
            })
            .collect::<Vec<_>>();
        Self::band(&mut parsed);
        parsed.truncate(n);
        parsed
    }

    fn is_well_formed(lattice: &Lattice, path: &decode::Path) -> bool {
        let labels = path.labels(lattice);
        for label in [Label::Country, Label::Region, Label::Postcode] {
            let fields = labels
                .iter()
                .enumerate()
                .filter(|(index, at)| **at == label && (*index == 0 || labels[index - 1] != label))
                .count();
            if fields > 1 {
                return false;
            }
        }
        let numberless_house = path.segments.iter().any(|segment| {
            let span = &lattice.spans[segment.span];
            segment.label == Label::HouseNumber
                && !lattice
                    .units
                    .key(span.start, span.end)
                    .chars()
                    .any(is_numeral)
        });
        !numberless_house
    }

    fn nesting<'a>(&'a self, lattice: &'a Lattice) -> Nesting<'a> {
        Nesting {
            table: self.places.as_deref(),
            lattice,
            ids: RefCell::default(),
            pairs: RefCell::default(),
        }
    }

    fn place_ids(&self, key: &str) -> Vec<u32> {
        let Some(table) = &self.places else {
            return Vec::new();
        };
        table
            .named(key)
            .into_iter()
            .filter(|&id| {
                table.entry(id).is_ok_and(|entry| {
                    matches!(entry.kind, places::Kind::Outline | places::Kind::Dot)
                })
            })
            .collect()
    }

    fn band(readings: &mut [ParsedQuery]) {
        readings.sort_by(|left, right| {
            left.towns_apart
                .cmp(&right.towns_apart)
                .then(right.score.total_cmp(&left.score))
        });
    }

    fn lattice(&self, tokens: &Tokens, suppression: &Suppression) -> Lattice {
        let units = Units::of(tokens);
        let suppression = suppression.in_units(&units);
        let tokens = &units.tokens;
        let infos = tokens
            .words
            .iter()
            .map(|word| TokenInfo::new(word, &self.dictionaries))
            .collect::<Vec<_>>();
        let mut countries = CountryVotes::default();
        let mut spans = Vec::new();
        let mut single = Vec::with_capacity(tokens.len());
        let mut covers = vec![0u16; tokens.len()];
        let longest = MAX_SPAN_TOKENS.max(MAX_UNSPACED_SPAN);
        let runs = units.runs();
        let mut phrases = Phrases::new(self, &units, longest);
        let mut areas = Vec::new();
        let mut places = Vec::new();
        let mut glued_spans = Vec::new();
        let mut corrections = Vec::new();
        for start in 0..tokens.len() {
            for end in start + 1..=(start + longest).min(tokens.len()) {
                if end - start > MAX_SPAN_TOKENS && !units.unspaced(start, end) {
                    break;
                }
                let mut set = FeatureSet::new(tokens, &infos, start, end);
                let mut evidence = end - start == 1;
                let kinds = phrases.kinds(start, end);
                if kinds != 0 {
                    evidence = true;
                    set.phrase(kinds);
                }
                set.phrase_neighbours(phrases.ending[start], phrases.starting[end]);
                if end - start == 1
                    && !infos[start].unspaced
                    && let Some(field) = self.glued_phrase(&tokens.words[start])
                    && self.postcode_matches(tokens, &infos, start, end).is_none()
                {
                    evidence = true;
                    set.glued_phrase(field);
                }
                let key = SpanKey::new(phrases.take_key(start, end), &infos[start..end]);
                let glued = end - start > 1 && units.unspaced(start, end);
                if (end - start == 1 && !infos[start].unspaced) || glued {
                    set.affixes(&key.key);
                }
                if glued && runs.contains(&(start, end)) {
                    evidence = true;
                }
                let mut area = false;
                let mut street = false;
                let mut dominant: Option<(Field, u64)> = None;
                let mut uses = Vec::new();
                for field in Field::NAMES {
                    if suppression.hides(field, start, end) {
                        continue;
                    }
                    if let Some((hit, name)) = self.lookup(field, &key) {
                        evidence = true;
                        uses.push((field, hit.entry.count, hit.distance));
                        street |= field == Field::Street;
                        if let (Some(name), Some(label)) = (name, field_label(field)) {
                            corrections.push((start, end, label, name));
                        }
                        if hit.distance == 0 && Field::AREAS.contains(&field) {
                            areas.push((start, end, field == Field::Region));
                            area = true;
                        }
                        set.dictionary_hit(field, &hit, key.key.chars().count());
                        if dominant.is_none_or(|(_, count)| hit.entry.count > count) {
                            dominant = Some((field, hit.entry.count));
                        }
                        if end - start > 1 {
                            for (unit, cover) in covers[start..end].iter_mut().enumerate() {
                                if let Some(feature) = features::cover(field, unit == 0) {
                                    *cover |= 1 << (feature - features::cover_base());
                                }
                            }
                        }
                        if let Some(country) = hit.entry.country {
                            countries.vote(country, field.country_vote(hit.distance, end - start));
                        }
                    }
                }
                if let Some((field, _)) = dominant {
                    set.dominant_field(field);
                }
                if uses.len() > 1 {
                    let total = uses.iter().map(|(_, count, _)| count).sum::<u64>();
                    for (field, count, _) in &uses {
                        set.dictionary_share(*field, *count, total);
                    }
                }
                let numbered = glued && key.key.starts_with(is_numeral);
                if end == tokens.len() && !numbered && key.key.chars().count() >= MIN_PREFIX_CHARS {
                    for field in Field::NAMES {
                        let exact = uses
                            .iter()
                            .any(|(used, _, distance)| *used == field && *distance == 0);
                        if !exact
                            && !suppression.hides(field, start, end)
                            && self.dictionaries.begins(field, &key.key)
                        {
                            evidence = true;
                            set.dictionary_prefix(field);
                        }
                    }
                }
                if !street && !suppression.hides(Field::Street, start, end) {
                    let held = |field: Field| {
                        [&key.key, &key.expanded]
                            .into_iter()
                            .any(|key| self.dictionaries.contains(field, key))
                    };
                    if held(Field::StreetBare) {
                        evidence = true;
                        set.street_alias(false);
                    } else if held(Field::StreetTail) {
                        evidence = true;
                        set.street_alias(true);
                    }
                }
                if area {
                    let ids = [&key.key, &key.expanded]
                        .into_iter()
                        .map(|key| self.place_ids(key))
                        .find(|ids| !ids.is_empty());
                    if let Some(ids) = ids {
                        places.push((start, end, ids));
                    }
                }
                if is_number_in_parts(tokens, &infos, start, end)
                    || is_glued_numeral(&units, &infos, start, end)
                {
                    evidence = true;
                    set.number_in_parts();
                }
                if let Some(matches) = self.postcode_matches(tokens, &infos, start, end) {
                    evidence = true;
                    set.postcode_any();
                    for country in matches {
                        set.postcode_in(country);
                        countries.postcode(country, self.dictionaries.country_weight(country));
                    }
                }
                if end - start == 1 {
                    single.push(spans.len());
                }
                if evidence {
                    spans.push(set.into_span());
                } else if glued {
                    glued_spans.push(set);
                }
            }
        }
        let chains = Chains::new(&areas);
        for span in &mut spans {
            if let Some(chain) = chains.of(&units, span.start, span.end) {
                span.features.push(features::chain_feature(chain));
                if chain.region {
                    span.features.push(features::chain_region());
                }
            }
        }
        for mut set in glued_spans {
            let (start, end) = set.range();
            if let Some(chain) = chains.of(&units, start, end) {
                set.chain(chain.pieces, chain.region);
                spans.push(set.into_span());
            }
        }
        for (unit, bits) in covers.into_iter().enumerate() {
            for bit in (0..16).filter(|bit| bits & (1 << bit) != 0) {
                spans[single[unit]]
                    .features
                    .push(features::cover_base() + bit);
            }
        }
        for &(start, end) in runs.iter().filter(|(start, end)| end - start > longest) {
            let mut set = FeatureSet::new(tokens, &infos, start, end);
            set.affixes(&units.key(start, end));
            if let Some(chain) = chains.of(&units, start, end) {
                set.chain(chain.pieces, chain.region);
            }
            spans.push(set.into_span());
        }
        for span in &mut spans {
            features::ground(span);
            if suppression.is_address_line() {
                span.features.push(features::address_line());
            }
        }
        let candidates = countries.top(MAX_CANDIDATE_COUNTRIES, &self.weights);
        let mut lattice = Lattice::new(units, spans, candidates);
        lattice.places = places;
        lattice.corrections = corrections;
        lattice
    }

    fn glued_phrase(&self, word: &str) -> Option<Glued> {
        let split = word
            .char_indices()
            .skip(1)
            .find(|(index, character)| {
                let previous = word[..*index].chars().next_back().expect("a character");
                previous.is_numeric() != character.is_numeric()
            })
            .map(|(index, _)| index)?;
        let (head, tail) = word.split_at(split);
        let numeric = |part: &str| part.chars().all(char::is_numeric);
        let letters = |part: &str| part.chars().all(char::is_alphabetic);
        let phrase = match (numeric(head), numeric(tail)) {
            (true, false) if letters(tail) => tail,
            (false, true) if letters(head) => head,
            _ => return None,
        };
        [
            (Field::Level, Glued::Level),
            (Field::Unit, Glued::Unit),
            (Field::PoBox, Glued::PoBox),
        ]
        .into_iter()
        .find(|(field, _)| self.dictionaries.contains(*field, phrase))
        .map(|(_, glued)| glued)
        .or_else(|| dictionary::is_admin_type(phrase).then_some(Glued::AdminType))
    }

    fn lookup(&self, field: Field, key: &SpanKey) -> Option<(Match, Option<String>)> {
        let best = |keys: &mut dyn Iterator<Item = &String>| {
            keys.filter_map(|key| self.dictionaries.get(field, key))
                .max_by_key(|entry| entry.count)
        };
        let exact = best(
            &mut [Some(&key.key), Some(&key.expanded), key.masked.as_ref()]
                .into_iter()
                .flatten(),
        )
        .or_else(|| best(&mut key.spellings.iter()));
        if let Some(entry) = exact {
            return Some((Match { entry, distance: 0 }, None));
        }
        if !key.fuzzy || (field == Field::Poi && key.tokens < 2 && key.chars < MIN_FUZZY_POI_CHARS)
        {
            return None;
        }
        let edits = if field == Field::Poi { 1 } else { key.edits() };
        let Ok(near) = self
            .near_names
            .get_or((field, edits, key.expanded.clone()), || {
                Ok::<_, std::convert::Infallible>(self.dictionaries.fuzzy(
                    field,
                    &key.expanded,
                    edits,
                ))
            });
        near.map(|(name, hit)| (hit, Some(name)))
    }

    fn postcode_matches(
        &self,
        tokens: &Tokens,
        infos: &[TokenInfo],
        start: usize,
        end: usize,
    ) -> Option<Vec<CountryCode>> {
        if end - start > postcode::MAX_TOKENS
            || !infos[start..end].iter().any(|info| info.has_digit)
        {
            return None;
        }
        let words = &tokens.words[start..end];
        let mut matches = self.postcodes.matches(&words.join(" "));
        if words.len() > 1 {
            matches.extend(self.postcodes.matches(&words.concat()));
        }
        if let Some((prefix, rest)) = country_prefix(words) {
            let prefix = prefix.to_ascii_uppercase();
            matches.extend(
                self.postcodes
                    .matches(&rest)
                    .into_iter()
                    .filter(|country| country.as_str().starts_with(&prefix)),
            );
        }
        matches.sort_unstable();
        matches.dedup();
        (!matches.is_empty()).then_some(matches)
    }
}

impl Tagger for LatticeTagger {
    fn tag(&self, query: &str) -> Vec<Tagged> {
        let tokens = Tokens::new(query);
        self.parse_tokens(&tokens, 1)
            .into_iter()
            .next()
            .map_or_else(
                || {
                    tokens
                        .words
                        .into_iter()
                        .map(|token| Tagged {
                            token,
                            label: Label::Other,
                        })
                        .collect()
                },
                |parsed| parsed.tokens,
            )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Chain {
    pub pieces: usize,
    pub region: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Verdict {
    nesting: PlaceNesting,
    towns_apart: bool,
}

type Place = (usize, Label);

struct Nesting<'a> {
    table: Option<&'a places::Reader>,
    lattice: &'a Lattice,
    ids: RefCell<HashMap<Place, Rc<[u32]>>>,
    pairs: RefCell<HashMap<(Place, Place), bool>>,
}

impl Nesting<'_> {
    fn of(&self, path: &decode::Path) -> Verdict {
        let places = path
            .segments
            .iter()
            .filter(|segment| {
                matches!(
                    segment.label,
                    Label::Locality | Label::Region | Label::Country
                )
            })
            .map(|segment| (segment.span, segment.label))
            .collect::<Vec<_>>();
        let placed = places
            .iter()
            .copied()
            .filter(|&place| !self.ids(place).is_empty())
            .collect::<Vec<_>>();
        if placed.len() < 2 {
            return Verdict {
                nesting: PlaceNesting::Unchecked,
                towns_apart: false,
            };
        }
        if self.all_nest(&placed) {
            return Verdict {
                nesting: PlaceNesting::Nested,
                towns_apart: false,
            };
        }
        let towns = places
            .iter()
            .copied()
            .filter(|(_, label)| *label == Label::Locality)
            .collect::<Vec<_>>();
        let towns_verified =
            towns.iter().all(|&town| !self.ids(town).is_empty()) && self.all_nest(&towns);
        Verdict {
            nesting: PlaceNesting::Apart,
            towns_apart: !towns_verified,
        }
    }

    fn ids(&self, place: Place) -> Rc<[u32]> {
        if let Some(ids) = self.ids.borrow().get(&place) {
            return Rc::clone(ids);
        }
        let (span, label) = place;
        let span = &self.lattice.spans[span];
        let ids: Rc<[u32]> = match (self.table, self.lattice.place(span.start, span.end)) {
            (Some(table), Some(ids)) => ids
                .iter()
                .copied()
                .filter(|&id| {
                    table
                        .entry(id)
                        .is_ok_and(|entry| names_a_place_of(label, entry.tier))
                })
                .collect(),
            _ => Rc::from([]),
        };
        self.ids.borrow_mut().insert(place, Rc::clone(&ids));
        ids
    }

    fn all_nest(&self, places: &[Place]) -> bool {
        places.iter().enumerate().all(|(index, &left)| {
            places[index + 1..]
                .iter()
                .all(|&right| self.nest(left, right))
        })
    }

    fn nest(&self, left: Place, right: Place) -> bool {
        if let Some(&nests) = self.pairs.borrow().get(&(left, right)) {
            return nests;
        }
        let (lefts, rights) = (self.ids(left), self.ids(right));
        let nests = lefts.iter().any(|id| rights.contains(id))
            || self.table.is_some_and(|table| {
                lefts.iter().any(|&left| {
                    table.extent(left).is_ok_and(|left| {
                        rights.iter().any(|&right| {
                            table
                                .extent(right)
                                .is_ok_and(|right| right.intersects(&left))
                        })
                    })
                })
            });
        self.pairs.borrow_mut().insert((left, right), nests);
        nests
    }
}

fn names_a_place_of(label: Label, tier: Option<PlaceLayer>) -> bool {
    match label {
        Label::Country => tier == Some(PlaceLayer::Country),
        Label::Region => matches!(tier, Some(PlaceLayer::Region | PlaceLayer::SubRegion)),
        _ => true,
    }
}

struct Chains {
    from: HashMap<usize, Vec<(usize, bool)>>,
}

impl Chains {
    fn new(areas: &[(usize, usize, bool)]) -> Self {
        let mut from = HashMap::<usize, Vec<(usize, bool)>>::new();
        for &(start, end, region) in areas {
            from.entry(start).or_default().push((end, region));
        }
        Self { from }
    }

    fn of(&self, units: &Units, start: usize, end: usize) -> Option<Chain> {
        if end - start < 2 || self.from.is_empty() || !units.unspaced(start, end) {
            return None;
        }
        let mut best_by_offset = vec![None; end - start + 1];
        best_by_offset[0] = Some(Chain {
            pieces: 0,
            region: false,
        });
        let score = |chain: Chain| (chain.pieces, chain.region);
        for at in start..end {
            let Some(chain) = best_by_offset[at - start] else {
                continue;
            };
            for &(to, is_region) in self.from.get(&at).into_iter().flatten() {
                if to > end {
                    continue;
                }
                let next = Chain {
                    pieces: chain.pieces + 1,
                    region: chain.region || is_region,
                };
                let cell = &mut best_by_offset[to - start];
                if cell.is_none_or(|held| score(next) > score(held)) {
                    *cell = Some(next);
                }
            }
        }
        best_by_offset[end - start].filter(|chain| chain.pieces >= 2)
    }
}

struct Phrases {
    spans: Vec<(usize, usize, u8)>,
    keys: Vec<String>,
    first_key: Vec<usize>,
    ending: Vec<u8>,
    starting: Vec<u8>,
}

impl Phrases {
    fn new(tagger: &LatticeTagger, units: &Units, longest: usize) -> Self {
        let len = units.len();
        let mut phrases = Self {
            spans: Vec::new(),
            keys: Vec::with_capacity(len * MAX_SPAN_TOKENS),
            first_key: Vec::with_capacity(len),
            ending: vec![0; len + 1],
            starting: vec![0; len + 1],
        };
        for start in 0..len {
            phrases.first_key.push(phrases.keys.len());
            for end in start + 1..=(start + longest).min(len) {
                if end - start > MAX_SPAN_TOKENS && !units.unspaced(start, end) {
                    break;
                }
                let key = units.key(start, end);
                let kinds = Field::PHRASES
                    .iter()
                    .enumerate()
                    .filter(|(_, field)| tagger.dictionaries.contains(**field, &key))
                    .fold(0u8, |kinds, (bit, _)| kinds | (1 << bit));
                if kinds != 0 {
                    phrases.spans.push((start, end, kinds));
                    phrases.ending[end] |= kinds;
                    phrases.starting[start] |= kinds;
                }
                phrases.keys.push(key);
            }
        }
        phrases
    }

    fn take_key(&mut self, start: usize, end: usize) -> String {
        std::mem::take(&mut self.keys[self.first_key[start] + (end - start - 1)])
    }

    fn kinds(&self, start: usize, end: usize) -> u8 {
        self.spans
            .iter()
            .find(|span| span.0 == start && span.1 == end)
            .map_or(0, |span| span.2)
    }
}

struct SpanKey {
    key: String,
    expanded: String,
    masked: Option<String>,
    spellings: Vec<String>,
    fuzzy: bool,
    tokens: usize,
    chars: usize,
}

impl SpanKey {
    fn new(key: String, span: &[TokenInfo]) -> Self {
        let expanded = expand_key(&key);
        let chars = expanded.chars().count();
        let fuzzy = (MIN_FUZZY_CHARS..=MAX_FUZZY_CHARS).contains(&chars)
            && !span.iter().any(|info| info.has_digit || info.unspaced)
            && !span.iter().all(|info| info.known_word);
        Self {
            tokens: expanded.split(' ').count(),
            masked: mask_numerals(&key),
            spellings: spellings(&key),
            key,
            expanded,
            fuzzy,
            chars,
        }
    }

    fn edits(&self) -> u8 {
        if (TWO_EDIT_CHARS..=MAX_TWO_EDIT_CHARS).contains(&self.chars) {
            2
        } else {
            1
        }
    }
}

fn is_number_in_parts(tokens: &Tokens, infos: &[TokenInfo], start: usize, end: usize) -> bool {
    let digits = |info: &TokenInfo| info.shape == features::Shape::Digits;
    (2..=3).contains(&(end - start))
        && infos[start..end].iter().all(digits)
        && matches!(tokens.joiners[end - 1], Some('.' | '/'))
        && !start
            .checked_sub(1)
            .is_some_and(|before| digits(&infos[before]))
}

fn is_glued_numeral(units: &Units, infos: &[TokenInfo], start: usize, end: usize) -> bool {
    end - start >= 2
        && units.unspaced(start, end)
        && infos[start..end]
            .iter()
            .all(|info| info.shape == features::Shape::Digits)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Glued {
    Unit,
    PoBox,
    Level,
    AdminType,
}

fn country_prefix(words: &[String]) -> Option<(&str, String)> {
    let is_prefix = |part: &str| {
        (1..=2).contains(&part.len()) && part.bytes().all(|byte| byte.is_ascii_alphabetic())
    };
    match words {
        [first, rest @ ..] if !rest.is_empty() && is_prefix(first) => {
            Some((first.as_str(), rest.join(" ")))
        }
        [only] => {
            let split = only.find(|character: char| character.is_ascii_digit())?;
            let (prefix, rest) = only.split_at(split);
            is_prefix(prefix).then(|| (prefix, rest.to_string()))
        }
        _ => None,
    }
}

fn spellings(key: &str) -> Vec<String> {
    let mut spellings = abbreviations::abbreviations().spellings(key);
    for alias in dictionary::admin_aliases(key) {
        if !spellings.contains(&alias) {
            spellings.push(alias);
        }
    }
    spellings
}

fn field_label(field: Field) -> Option<Label> {
    match field {
        Field::Locality => Some(Label::Locality),
        Field::Region => Some(Label::Region),
        Field::Street => Some(Label::Street),
        Field::Country => Some(Label::Country),
        Field::Poi => Some(Label::Other),
        _ => None,
    }
}

fn expand_key(key: &str) -> String {
    let mut words = expand_address_abbreviations(key)
        .split_whitespace()
        .map(str::to_string)
        .collect::<Vec<_>>();
    expand_final_direction(&mut words);
    words.join(" ")
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Suppression {
    hidden: Vec<(Field, usize, usize)>,
    address_line: bool,
}

impl Suppression {
    pub(crate) fn hide(&mut self, field: Field, start: usize, end: usize) {
        self.hidden.push((field, start, end));
    }

    fn in_units(&self, units: &Units) -> Self {
        Self {
            hidden: self
                .hidden
                .iter()
                .map(|&(field, start, end)| {
                    let (start, end) = units.of_tokens(start, end);
                    (field, start, end)
                })
                .collect(),
            address_line: self.address_line,
        }
    }

    pub(crate) fn address_line() -> Self {
        Self {
            address_line: true,
            ..Self::default()
        }
    }

    pub(crate) fn is_address_line(&self) -> bool {
        self.address_line
    }

    pub(crate) fn set_address_line(&mut self) {
        self.address_line = true;
    }

    pub(crate) fn hidden(&self) -> &[(Field, usize, usize)] {
        &self.hidden
    }

    pub(crate) fn resident_bytes(&self) -> usize {
        self.hidden.capacity() * std::mem::size_of::<(Field, usize, usize)>()
    }

    fn hides(&self, field: Field, start: usize, end: usize) -> bool {
        self.hidden
            .iter()
            .any(|&(hidden, from, to)| hidden == field && start < to && from < end)
    }
}

#[derive(Debug, Default)]
struct CountryVotes {
    votes: Vec<(CountryCode, f32, f32)>,
}

impl CountryVotes {
    fn entry(&mut self, country: CountryCode) -> &mut (CountryCode, f32, f32) {
        let index = self
            .votes
            .iter()
            .position(|(code, ..)| *code == country)
            .unwrap_or_else(|| {
                self.votes.push((country, 0.0, 0.0));
                self.votes.len() - 1
            });
        &mut self.votes[index]
    }

    fn vote(&mut self, country: CountryCode, weight: f32) {
        self.entry(country).1 += weight;
    }

    fn postcode(&mut self, country: CountryCode, known: f32) {
        let entry = self.entry(country);
        entry.2 = entry.2.max(known + 1.0);
    }

    fn top(mut self, limit: usize, weights: &Weights) -> Vec<CountryCode> {
        self.votes.sort_by(|left, right| {
            let known = |code: &CountryCode| f32::from(u8::from(weights.knows(*code)));
            (right.1, right.2 + known(&right.0))
                .partial_cmp(&(left.1, left.2 + known(&left.0)))
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| left.0.cmp(&right.0))
        });
        self.votes
            .into_iter()
            .take(limit)
            .map(|(code, ..)| code)
            .collect()
    }
}

#[cfg(test)]
mod tests;
