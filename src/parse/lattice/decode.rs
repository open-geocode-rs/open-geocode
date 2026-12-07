use crate::error::{Error, Result};

use super::{CountryCode, Units, weights::Weights};
use crate::{
    parse::types::Label,
    util::codec::{get_string, get_u8, get_u32, get_u64, put_str, put_u64},
};

pub(super) const LABELS: usize = Label::ALL.len();
pub(super) const START: usize = LABELS;
pub(super) const END: usize = LABELS + 1;
pub(super) const STATES: usize = LABELS + 2;

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Span {
    pub start: usize,
    pub end: usize,
    pub features: Vec<u32>,
    pub country_features: Vec<(CountryCode, u32)>,
}

impl Span {
    pub(super) fn features_in(
        &self,
        country: Option<CountryCode>,
    ) -> impl Iterator<Item = u32> + '_ {
        self.features.iter().copied().chain(
            self.country_features
                .iter()
                .filter(move |(code, _)| Some(*code) == country)
                .map(|(_, feature)| *feature),
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Lattice {
    pub(super) len: usize,
    pub(super) units: Units,
    pub(super) spans: Vec<Span>,
    pub(super) candidates: Vec<CountryCode>,
    pub(super) places: Vec<(usize, usize, Vec<u32>)>,
    pub(super) corrections: Vec<(usize, usize, Label, String)>,
    by_end: Vec<Vec<usize>>,
}

impl Lattice {
    pub(super) fn new(units: Units, spans: Vec<Span>, candidates: Vec<CountryCode>) -> Self {
        let len = units.len();
        let mut by_end = vec![Vec::new(); len + 1];
        for (index, span) in spans.iter().enumerate() {
            by_end[span.end].push(index);
        }
        Self {
            len,
            units,
            spans,
            candidates,
            places: Vec::new(),
            corrections: Vec::new(),
            by_end,
        }
    }

    pub(super) fn place(&self, start: usize, end: usize) -> Option<&[u32]> {
        self.places
            .iter()
            .find(|place| place.0 == start && place.1 == end)
            .map(|place| place.2.as_slice())
    }

    pub(crate) fn resident_bytes(&self) -> usize {
        use std::mem::size_of;
        let tokens = &self.units.tokens;
        size_of::<Self>()
            + tokens.words.capacity() * size_of::<String>()
            + tokens.words.iter().map(String::capacity).sum::<usize>()
            + tokens.breaks.capacity()
            + tokens.joiners.capacity() * size_of::<Option<char>>()
            + self.units.token_of.capacity() * size_of::<usize>()
            + self.units.glued.capacity()
            + self.spans.capacity() * size_of::<Span>()
            + self
                .spans
                .iter()
                .map(|span| {
                    span.features.capacity() * size_of::<u32>()
                        + span.country_features.capacity() * size_of::<(CountryCode, u32)>()
                })
                .sum::<usize>()
            + self.candidates.capacity() * size_of::<CountryCode>()
            + self.places.capacity() * size_of::<(usize, usize, Vec<u32>)>()
            + self
                .places
                .iter()
                .map(|place| place.2.capacity() * size_of::<u32>())
                .sum::<usize>()
            + self.corrections.capacity() * size_of::<(usize, usize, Label, String)>()
            + self
                .corrections
                .iter()
                .map(|(_, _, _, name)| name.capacity())
                .sum::<usize>()
            + self.by_end.capacity() * size_of::<Vec<usize>>()
            + self
                .by_end
                .iter()
                .map(|spans| spans.capacity() * size_of::<usize>())
                .sum::<usize>()
    }

    pub(crate) fn encode(&self, out: &mut Vec<u8>) {
        let units = &self.units;
        put_u64(out, units.len() as u64);
        for index in 0..units.len() {
            put_str(out, &units.tokens.words[index]);
            out.push(u8::from(units.tokens.breaks[index]) | (u8::from(units.glued[index]) << 1));
            put_u64(out, units.tokens.joiners[index].map_or(0, u64::from));
            put_u64(out, units.token_of[index] as u64);
        }
        put_u64(out, self.spans.len() as u64);
        for span in &self.spans {
            put_u64(out, span.start as u64);
            put_u64(out, span.end as u64);
            put_u64(out, span.features.len() as u64);
            for feature in &span.features {
                put_u64(out, u64::from(*feature));
            }
            put_u64(out, span.country_features.len() as u64);
            for (country, feature) in &span.country_features {
                put_u64(out, u64::from(country.to_u16()));
                put_u64(out, u64::from(*feature));
            }
        }
        put_u64(out, self.candidates.len() as u64);
        for country in &self.candidates {
            put_u64(out, u64::from(country.to_u16()));
        }
        put_u64(out, self.places.len() as u64);
        for (start, end, ids) in &self.places {
            put_u64(out, *start as u64);
            put_u64(out, *end as u64);
            put_u64(out, ids.len() as u64);
            for id in ids {
                put_u64(out, u64::from(*id));
            }
        }
        put_u64(out, self.corrections.len() as u64);
        for (start, end, label, name) in &self.corrections {
            put_u64(out, *start as u64);
            put_u64(out, *end as u64);
            out.push(*label as u8);
            put_str(out, name);
        }
    }

    pub(crate) fn decode(input: &mut &[u8]) -> Result<Self> {
        let country = |input: &mut &[u8]| -> Result<CountryCode> {
            u16::try_from(get_u64(input)?)
                .ok()
                .and_then(CountryCode::from_u16)
                .ok_or(Error::Decode("invalid country in a lattice"))
        };
        let count = |input: &mut &[u8]| -> Result<usize> {
            usize::try_from(get_u64(input)?)
                .map_err(|_| Error::Decode("lattice length out of range"))
        };
        let mut units = Units::default();
        for _ in 0..count(input)? {
            units.tokens.words.push(get_string(input)?);
            let flags = get_u8(input)?;
            units.tokens.breaks.push(flags & 1 != 0);
            units.glued.push(flags & 2 != 0);
            let joiner = match get_u64(input)? {
                0 => None,
                code => Some(
                    u32::try_from(code)
                        .ok()
                        .and_then(char::from_u32)
                        .ok_or(Error::Decode("invalid joiner in a lattice"))?,
                ),
            };
            units.tokens.joiners.push(joiner);
            units.token_of.push(count(input)?);
        }
        let span_count = count(input)?;
        let mut spans = Vec::with_capacity(span_count.min(input.len()));
        for _ in 0..span_count {
            let start = count(input)?;
            let end = count(input)?;
            let features = (0..count(input)?)
                .map(|_| get_u32(input))
                .collect::<Result<Vec<_>>>()?;
            let country_features = (0..count(input)?)
                .map(|_| Ok((country(input)?, get_u32(input)?)))
                .collect::<Result<Vec<_>>>()?;
            if start >= end || end > units.len() {
                return Err(Error::Decode("invalid span in a lattice"));
            }
            spans.push(Span {
                start,
                end,
                features,
                country_features,
            });
        }
        let candidates = (0..count(input)?)
            .map(|_| country(input))
            .collect::<Result<Vec<_>>>()?;
        let mut places = Vec::new();
        for _ in 0..count(input)? {
            let start = count(input)?;
            let end = count(input)?;
            let ids = (0..count(input)?)
                .map(|_| get_u32(input))
                .collect::<Result<Vec<_>>>()?;
            places.push((start, end, ids));
        }
        let mut corrections = Vec::new();
        for _ in 0..count(input)? {
            let start = count(input)?;
            let end = count(input)?;
            let label = *Label::ALL
                .get(usize::from(get_u8(input)?))
                .ok_or(Error::Decode("invalid label in a lattice"))?;
            corrections.push((start, end, label, get_string(input)?));
        }
        let mut lattice = Self::new(units, spans, candidates);
        lattice.places = places;
        lattice.corrections = corrections;
        Ok(lattice)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Segment {
    pub span: usize,
    pub label: Label,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Path {
    pub(super) segments: Vec<Segment>,
    pub country: Option<CountryCode>,
    pub score: f32,
}

impl Path {
    pub(super) fn segments(&self, lattice: &Lattice) -> Vec<(usize, usize, Label)> {
        self.segments
            .iter()
            .map(|segment| {
                let span = &lattice.spans[segment.span];
                (span.start, span.end, segment.label)
            })
            .collect()
    }

    pub(super) fn labels(&self, lattice: &Lattice) -> Vec<Label> {
        let mut labels = Vec::with_capacity(lattice.len);
        for segment in &self.segments {
            let span = &lattice.spans[segment.span];
            labels.extend(std::iter::repeat_n(segment.label, span.end - span.start));
        }
        labels
    }
}

pub(super) fn countries(lattice: &Lattice) -> Vec<Option<CountryCode>> {
    if lattice.candidates.is_empty() {
        vec![None]
    } else {
        lattice.candidates.iter().copied().map(Some).collect()
    }
}

pub(super) fn best(
    lattice: &Lattice,
    weights: &Weights,
    n: usize,
    allows: Option<Allows<'_>>,
) -> Vec<Path> {
    let mut paths = every_country(lattice, weights, n, allows);
    let mut seen = Vec::new();
    paths.retain(|path| {
        let labels = path.labels(lattice);
        let new = !seen.contains(&labels);
        if new {
            seen.push(labels);
        }
        new
    });
    paths.truncate(n);
    paths
}

pub(super) fn previous_states(start: usize) -> std::ops::Range<usize> {
    if start == 0 {
        START..START + 1
    } else {
        0..LABELS
    }
}

#[cfg(test)]
pub(super) fn decode_gold(
    lattice: &Lattice,
    weights: &Weights,
    country: Option<CountryCode>,
    k: usize,
    gold: &[Label],
) -> Vec<Path> {
    let allows =
        |span: &Span, label: Label| gold[span.start..span.end].iter().all(|gold| *gold == label);
    decode(lattice, weights, country, k, Some(&allows))
}

pub(super) type Allows<'a> = &'a dyn Fn(&Span, Label) -> bool;

pub(super) fn best_allowed(
    lattice: &Lattice,
    weights: &Weights,
    allows: Allows<'_>,
) -> Option<Path> {
    every_country(lattice, weights, 1, Some(allows))
        .into_iter()
        .next()
}

fn every_country(
    lattice: &Lattice,
    weights: &Weights,
    k: usize,
    allows: Option<Allows<'_>>,
) -> Vec<Path> {
    let mut paths = countries(lattice)
        .into_iter()
        .flat_map(|country| decode(lattice, weights, country, k, allows))
        .collect::<Vec<_>>();
    paths.sort_by(|left, right| right.score.total_cmp(&left.score));
    paths
}

pub(super) fn decode(
    lattice: &Lattice,
    weights: &Weights,
    country: Option<CountryCode>,
    k: usize,
    allows: Option<Allows<'_>>,
) -> Vec<Path> {
    let k = k.max(1);
    let transitions = weights.transitions(country);
    let mut cells = vec![vec![Vec::<Entry>::new(); STATES]; lattice.len + 1];
    cells[0][START].push(Entry {
        score: 0.0,
        hash: HASH_SEED,
        back: None,
    });
    for end in 1..=lattice.len {
        for &span_index in &lattice.by_end[end] {
            let span = &lattice.spans[span_index];
            let starts = previous_states(span.start);
            for label in Label::ALL {
                if allows.is_some_and(|allows| !allows(span, label)) {
                    continue;
                }
                let next = label as usize;
                let edge = weights.edge(span, label, country);
                let mut hash_extension = HashExtension::new(next, span.end - span.start);
                for previous in starts.clone() {
                    let transition = transitions.get(previous, next);
                    for rank in 0..cells[span.start][previous].len() {
                        let entry = &cells[span.start][previous][rank];
                        let candidate = Entry {
                            score: entry.score + transition + edge,
                            hash: hash_extension.apply(entry.hash),
                            back: Some(Back {
                                span: span_index,
                                previous,
                                rank,
                            }),
                        };
                        insert(&mut cells[end][next], candidate, k);
                    }
                }
            }
        }
    }
    let mut finals = Vec::new();
    for (label, cell) in cells[lattice.len].iter().enumerate().take(LABELS) {
        for (rank, entry) in cell.iter().enumerate() {
            finals.push((entry.score + transitions.get(label, END), label, rank));
        }
    }
    finals.sort_by(|left, right| right.0.total_cmp(&left.0));
    finals
        .into_iter()
        .take(k)
        .map(|(score, label, rank)| {
            let mut segments = Vec::new();
            let (mut position, mut state, mut rank) = (lattice.len, label, rank);
            while let Some(back) = cells[position][state][rank].back {
                segments.push(Segment {
                    span: back.span,
                    label: Label::ALL[state],
                });
                position = lattice.spans[back.span].start;
                state = back.previous;
                rank = back.rank;
            }
            segments.reverse();
            Path {
                segments,
                country,
                score,
            }
        })
        .collect()
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    score: f32,
    hash: u64,
    back: Option<Back>,
}

#[derive(Debug, Clone, Copy)]
struct Back {
    span: usize,
    previous: usize,
    rank: usize,
}

const HASH_SEED: u64 = 0xcbf2_9ce4_8422_2325;
const HASH_PRIME: u64 = 0x0000_0100_0000_01b3;

struct HashExtension {
    label: u64,
    tokens: usize,
}

impl HashExtension {
    fn new(label: usize, tokens: usize) -> Self {
        Self {
            label: label as u64 + 1,
            tokens,
        }
    }

    fn apply(&mut self, mut hash: u64) -> u64 {
        for _ in 0..self.tokens {
            hash = (hash ^ self.label).wrapping_mul(HASH_PRIME);
        }
        hash
    }
}

fn insert(cell: &mut Vec<Entry>, candidate: Entry, k: usize) {
    if let Some(same) = cell.iter_mut().find(|entry| entry.hash == candidate.hash) {
        if candidate.score > same.score {
            *same = candidate;
            cell.sort_by(|left, right| right.score.total_cmp(&left.score));
        }
        return;
    }
    if cell.len() == k
        && cell
            .last()
            .is_some_and(|last| last.score >= candidate.score)
    {
        return;
    }
    cell.push(candidate);
    cell.sort_by(|left, right| right.score.total_cmp(&left.score));
    cell.truncate(k);
}
