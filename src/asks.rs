use std::{collections::BTreeSet, sync::OnceLock};

use icu_normalizer::DecomposingNormalizerBorrowed;

use crate::{
    categories,
    categories::{Kind, Weights},
    search::{MIN_AUTOCOMPLETE_QUERY_CHARS, typed_width},
    util::fold::search_key,
};

const LONGEST_RUN: usize = 5;
const LIKELY: f32 = 0.1;
const A_PLACE: f32 = 0.7;

#[derive(Debug, PartialEq, Eq)]
enum Answer {
    Kind(Kind),
    Somewhere,
}

impl Answer {
    fn of(name: &str) -> Option<Self> {
        match name {
            "none" => Some(Self::Somewhere),
            preset => categories::of_preset(preset).map(Self::Kind),
        }
    }
}

struct Model {
    buckets: usize,
    width: usize,
    least: f32,
    scale: f32,
    answers: Vec<Answer>,
    wider: Vec<Box<[usize]>>,
    bias: Vec<f32>,
    layer: Vec<i8>,
    table: Vec<i8>,
}

pub(crate) fn load() {
    model();
}

#[derive(Debug, Default)]
pub(crate) struct Guess {
    kinds: Vec<(Kind, f32)>,
    of_any_kind: f32,
    of_somewhere: f32,
    sure: bool,
    weights: Weights,
}

impl Guess {
    pub(crate) fn is_sure(&self) -> bool {
        self.sure
    }

    pub(crate) fn is_likely(&self) -> bool {
        self.kinds
            .first()
            .is_some_and(|(_, share)| *share >= LIKELY)
    }

    pub(crate) fn is_somewhere(&self) -> bool {
        !self.sure && self.of_somewhere > A_PLACE
    }

    pub(crate) fn weights(&self) -> &Weights {
        &self.weights
    }

    pub(crate) fn best_first(&self) -> impl Iterator<Item = (Kind, f32)> {
        self.kinds.iter().copied()
    }

    pub(crate) fn is_surely_not(&self, steps: &[Vec<Kind>]) -> bool {
        self.sure
            && self.kinds.first().is_some_and(|(best, _)| {
                let mut asked = steps.iter().flatten();
                !asked.any(|kind| kind.includes(*best) || best.includes(*kind))
            })
    }

    pub(crate) fn steps(&self) -> Vec<Vec<Kind>> {
        let mut told = BTreeSet::new();
        let mut steps = Vec::new();
        for (kind, share) in &self.kinds {
            if *share < LIKELY && !steps.is_empty() {
                break;
            }
            if !told.iter().any(|wider: &Kind| wider.includes(*kind)) {
                told.insert(*kind);
                steps.push(vec![*kind]);
            }
        }
        steps
    }
}

pub(crate) fn read(text: &str) -> Guess {
    let model = model();
    let long = |key: &String| typed_width(key) >= MIN_AUTOCOMPLETE_QUERY_CHARS;
    let Some(key) = search_key(text).filter(long) else {
        return Guess::default();
    };
    let mut guess = Guess::default();
    for ((&share, answer), wider) in model
        .shares(&key)
        .iter()
        .zip(&model.answers)
        .zip(&model.wider)
    {
        match answer {
            Answer::Somewhere => guess.of_somewhere = share,
            Answer::Kind(kind) => {
                guess.of_any_kind += share;
                guess.kinds.push((*kind, share));
                guess.weights.add(wider, share);
            }
        }
    }
    guess.kinds.sort_by(|(_, a), (_, b)| b.total_cmp(a));
    let has_a_likely_kind = guess
        .kinds
        .first()
        .is_some_and(|(_, share)| *share >= LIKELY);
    guess.sure = guess.of_any_kind >= model.least && has_a_likely_kind;
    guess
}

impl Model {
    fn read(bytes: &[u8]) -> Option<Self> {
        let mut rest = bytes;
        let mut word = || {
            let (head, tail) = rest.split_first_chunk::<4>()?;
            rest = tail;
            Some(*head)
        };
        let buckets = usize::try_from(u32::from_le_bytes(word()?)).ok()?;
        let width = usize::try_from(u32::from_le_bytes(word()?)).ok()?;
        let outputs = usize::try_from(u32::from_le_bytes(word()?)).ok()?;
        let named = usize::try_from(u32::from_le_bytes(word()?)).ok()?;
        let least = f32::from_le_bytes(word()?);
        let scale = f32::from_le_bytes(word()?);
        let bias = (0..outputs)
            .map(|_| word().map(f32::from_le_bytes))
            .collect::<Option<Vec<_>>>()?;
        let (names, weights) = rest.split_at_checked(named)?;
        let answers = std::str::from_utf8(names)
            .ok()?
            .lines()
            .map(Answer::of)
            .collect::<Option<Vec<_>>>()?;
        let signed = |bytes: &[u8]| bytes.iter().map(|byte| byte.cast_signed()).collect();
        let (layer, table) = weights.split_at_checked(outputs * width)?;
        let wider = answers
            .iter()
            .map(|answer| match answer {
                Answer::Kind(kind) => categories::holding(*kind),
                Answer::Somewhere => Box::default(),
            })
            .collect();
        (buckets.is_power_of_two() && table.len() == buckets * width && answers.len() == outputs)
            .then(|| Self {
                buckets,
                width,
                least,
                scale,
                answers,
                wider,
                bias,
                layer: signed(layer),
                table: signed(table),
            })
    }

    fn shares(&self, key: &str) -> Vec<f32> {
        let mut mean = vec![0.0; self.width];
        let mut runs = 0.0;
        each_run(key, |run| {
            let row = (spot(run) as usize & (self.buckets - 1)) * self.width;
            for (sum, weight) in mean.iter_mut().zip(&self.table[row..row + self.width]) {
                *sum += f32::from(*weight);
            }
            runs += 1.0;
        });
        let mut scores = self
            .layer
            .chunks_exact(self.width)
            .zip(&self.bias)
            .map(|(row, bias)| {
                let sum = row
                    .iter()
                    .zip(&mean)
                    .map(|(weight, mean)| f32::from(*weight) * mean)
                    .sum::<f32>();
                sum * self.scale / f32::max(runs, 1.0) + bias
            })
            .collect::<Vec<_>>();
        let best = scores.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        for score in &mut scores {
            *score = (*score - best).exp();
        }
        let all = scores.iter().sum::<f32>();
        for score in &mut scores {
            *score /= all;
        }
        scores
    }
}

fn each_run(key: &str, mut read: impl FnMut(&str)) {
    let letters = key
        .split(' ')
        .map(|word| {
            word.chars().fold(String::new(), |mut letters, character| {
                if ('\u{ac00}'..='\u{d7a3}').contains(&character) {
                    let mut bytes = [0; 4];
                    let syllable = &*character.encode_utf8(&mut bytes);
                    letters.push_str(&DecomposingNormalizerBorrowed::new_nfd().normalize(syllable));
                } else {
                    letters.push(character);
                }
                letters
            })
        })
        .collect::<Vec<_>>();
    for word in &letters {
        let marked = format!("<{word}>");
        read(&marked);
        let ends = marked
            .char_indices()
            .map(|(at, _)| at)
            .chain([marked.len()])
            .collect::<Vec<_>>();
        for length in 1..=LONGEST_RUN {
            for span in ends.windows(length + 1) {
                let run = &marked[span[0]..span[length]];
                if run != "<" && run != ">" {
                    read(run);
                }
            }
        }
    }
    for pair in letters.windows(2) {
        read(&pair.join(" "));
    }
}

fn spot(run: &str) -> u32 {
    let hash = run.bytes().fold(0x811c_9dc5_u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    });
    hash ^ (hash >> 15)
}

fn model() -> &'static Model {
    static MODEL: OnceLock<Model> = OnceLock::new();
    MODEL.get_or_init(|| {
        let bytes = zstd::decode_all(&include_bytes!("../catalog/asks/asks.bin.zst")[..])
            .expect("catalog/asks/asks.bin.zst is zstd");
        Model::read(&bytes).expect("catalog/asks/asks.bin.zst is a table of letter runs")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_answers_as_it_did_where_it_was_taught() {
        let model = model();
        let checked = include_str!("../catalog/asks/asks-check.tsv");
        for line in checked.lines() {
            let [text, kind, share] = line.split('\t').collect::<Vec<_>>()[..] else {
                panic!("{line}");
            };
            let shares = model.shares(&search_key(text).expect("letters"));
            let (at, best) = shares
                .iter()
                .copied()
                .enumerate()
                .max_by(|(_, a), (_, b)| a.total_cmp(b))
                .expect("a kind");
            assert_eq!(
                Some(&model.answers[at]),
                Answer::of(kind).as_ref(),
                "{text}"
            );
            let taught = share.parse::<f32>().expect("a share");
            assert!((best - taught).abs() < 0.002, "{text}: {best} for {taught}");
        }
        assert!(checked.lines().count() > 150);
    }

    #[test]
    fn a_korean_syllable_half_typed_shares_the_runs_of_the_whole() {
        let runs = |key: &str| {
            let mut runs = std::collections::BTreeSet::new();
            each_run(key, |run| {
                runs.insert(run.to_string());
            });
            runs
        };
        let whole = runs("떡볶이");
        let shared = runs("떡보").intersection(&whole).count();
        assert!(shared > runs("떡").intersection(&whole).count());
    }

    #[test]
    fn a_text_of_one_or_two_letters_holds_too_little_to_guess_from() {
        for first in 'a'..='z' {
            for second in ('a'..='z').chain('0'..='9') {
                for text in [format!("{first}{second}"), format!("{first}&{second}")] {
                    assert!(!read(&text).is_likely(), "{text}");
                }
            }
        }
    }

    #[test]
    fn no_text_is_surely_a_kind_when_none_of_them_is_likely() {
        let checked = include_str!("../catalog/asks/asks-check.tsv");
        let taught = checked.lines().filter_map(|line| line.split('\t').next());
        for text in taught.chain(["sheffeild", "amsterfam", "bankok", "barcelna", "edinburg"]) {
            let guess = read(text);
            let best = guess.kinds.first().map_or(0.0, |(_, share)| *share);
            assert!(!guess.is_sure() || best >= LIKELY, "{text}: {best}");
            assert_eq!(guess.is_likely(), best >= LIKELY, "{text}");
        }
    }

    #[test]
    fn no_text_breaks_the_reader() {
        for text in [
            "",
            " ",
            "a",
            "é",
            "떡",
            "👍",
            "\u{fffd}",
            "ก็",
            &"x".repeat(256),
        ] {
            let shares = search_key(text).map(|key| model().shares(&key));
            assert!(shares.is_none_or(|shares| (shares.iter().sum::<f32>() - 1.0).abs() < 1e-3));
        }
    }
}
