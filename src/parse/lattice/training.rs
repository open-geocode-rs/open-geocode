use std::{collections::HashMap, sync::OnceLock};

use rustc_hash::FxHashMap;

use crate::{country::CountryCode, parse::types::Label};

use super::{
    FIELD_BREAKS, FuzzyMatches, LatticeTagger, NUMERALS, Suppression, Tokens,
    abbreviations::abbreviations,
    decode::{self, END, LABELS, Lattice, STATES, previous_states},
    forward_backward::{ForwardBackward, allowed, log_sum, span_edges, span_order},
    weights::Weights,
};

pub(crate) use super::decode::Lattice as TrainingLattice;

impl TrainingLattice {
    pub(crate) fn for_training(
        tagger: &LatticeTagger,
        tokens: &Tokens,
        suppression: &Suppression,
        matches: &mut FuzzyMatches,
    ) -> Self {
        tagger.lattice_with(tokens, suppression, Some(matches))
    }

    pub(crate) fn best_labels(&self, weights: &Weights) -> Vec<Label> {
        decode::best(self, weights, 1, None)
            .into_iter()
            .next()
            .map(|path| self.units.collapse(&path.labels(self)))
            .unwrap_or_default()
    }
}

pub(crate) fn has_field_break(text: &str) -> bool {
    text.contains(FIELD_BREAKS)
}

pub(crate) fn street_forms(word: &str) -> Vec<String> {
    let table = abbreviations();
    let short = table.short_forms(word);
    if short.is_empty() {
        table.unglued(word)
    } else {
        short.to_vec()
    }
}

pub(crate) fn in_numerals(word: &str) -> String {
    static DIGITS: OnceLock<[Option<char>; 10]> = OnceLock::new();
    let digits = DIGITS.get_or_init(|| {
        let mut digits = [None; 10];
        for line in NUMERALS.lines() {
            if let Some((character, value)) = line.split_once('\t')
                && let (Some(character), Ok(value)) =
                    (character.chars().next(), value.trim().parse::<usize>())
                && value < 10
                && digits[value].is_none()
            {
                digits[value] = Some(character);
            }
        }
        digits
    });
    word.chars()
        .map(|character| {
            character
                .to_digit(10)
                .filter(|_| character.is_ascii_digit())
                .and_then(|digit| digits[digit as usize])
                .unwrap_or(character)
        })
        .collect()
}

#[derive(Debug)]
pub(crate) struct Model {
    weights: Weights,
    totals: Weights,
    squares: Weights,
    step: f32,
}

const LEARNING_RATE: f32 = 0.1;
const MIN_GRADIENT: f64 = 1e-4;

impl Model {
    pub(crate) fn from_weights(weights: Weights) -> Self {
        Self {
            weights,
            totals: Weights::zero(),
            squares: Weights::zero(),
            step: 1.0,
        }
    }

    pub(crate) fn learn(
        &mut self,
        lattice: &Lattice,
        gold: &[Label],
        free: &[u8],
        country: Option<CountryCode>,
    ) {
        let gold = lattice.units.expand(gold);
        let free = lattice
            .units
            .token_of
            .iter()
            .map(|token| free.get(*token).copied().unwrap_or(0))
            .collect::<Vec<_>>();
        let gradient = Gradient::of(lattice, &self.weights, &gold, &free, country);
        for (feature, (values, set)) in gradient.edge {
            for (label, value) in values.into_iter().enumerate() {
                if set & (1 << label) == 0 {
                    continue;
                }
                let index = feature * LABELS + label;
                let delta = adagrad(&mut self.squares.edge[index], value);
                self.weights.edge[index] += delta;
                self.totals.edge[index] += delta * self.step;
            }
        }
        for (country, values) in gradient.transitions {
            let kept = |value: f32| f64::from(value).abs() >= MIN_GRADIENT;
            if !values.iter().any(|value| kept(*value)) {
                continue;
            }
            let squares = table(&mut self.squares, country);
            let weights = table(&mut self.weights, country);
            let totals = table(&mut self.totals, country);
            for (index, value) in values.into_iter().enumerate() {
                if !kept(value) {
                    continue;
                }
                let delta = adagrad(&mut squares[index], value);
                weights[index] += delta;
                totals[index] += delta * self.step;
            }
        }
        self.step += 1.0;
    }

    pub(crate) fn averaged(&self) -> Weights {
        let average = |weights: &[f32], totals: &[f32]| {
            weights
                .iter()
                .zip(totals)
                .map(|(weight, total)| weight - total / self.step)
                .collect::<Vec<_>>()
        };
        Weights {
            edge: average(&self.weights.edge, &self.totals.edge),
            global: average(&self.weights.global, &self.totals.global),
            countries: self
                .weights
                .countries
                .iter()
                .map(|(country, table)| {
                    let totals = self.totals.countries.get(country);
                    let average = match totals {
                        Some(totals) => average(table, totals),
                        None => table.clone(),
                    };
                    (*country, average)
                })
                .collect(),
        }
    }
}

fn adagrad(squares: &mut f32, gradient: f32) -> f32 {
    *squares += gradient * gradient;
    LEARNING_RATE * gradient / (squares.sqrt() + 1e-6)
}

fn table(weights: &mut Weights, country: Option<CountryCode>) -> &mut Vec<f32> {
    match country {
        None => &mut weights.global,
        Some(country) => weights
            .countries
            .entry(country)
            .or_insert_with(|| vec![0.0; STATES * STATES]),
    }
}

#[derive(Debug, Default)]
struct Gradient {
    edge: FxHashMap<usize, ([f32; LABELS], u8)>,
    transitions: HashMap<Option<CountryCode>, Vec<f32>>,
}

impl Gradient {
    fn of(
        lattice: &Lattice,
        weights: &Weights,
        gold: &[Label],
        free: &[u8],
        country: Option<CountryCode>,
    ) -> Self {
        let countries = decode::countries(lattice);
        let known = country.filter(|country| countries.contains(&Some(*country)));
        let wrong = |at: usize| known.is_some_and(|known| countries[at] != Some(known));
        let order = span_order(lattice);
        let golds = gold_labels(lattice, gold, free);
        let readings = countries
            .iter()
            .map(|country| {
                let edges = span_edges(lattice, weights, *country);
                (
                    ForwardBackward::new(lattice, weights, *country, None, &order, edges.clone()),
                    ForwardBackward::new(lattice, weights, *country, Some(&golds), &order, edges),
                )
            })
            .collect::<Vec<_>>();
        let total = |gold: bool| {
            log_sum(
                readings
                    .iter()
                    .enumerate()
                    .map(|(at, (all, constrained))| match gold {
                        true if wrong(at) => f64::NEG_INFINITY,
                        true => constrained.log_z,
                        false => all.log_z,
                    }),
            )
        };
        let (all_z, gold_z) = (total(false), total(true));
        let mut gradient = Self::default();
        if !gold_z.is_finite() {
            return gradient;
        }
        for (at, (country, (all, constrained))) in countries.iter().zip(&readings).enumerate() {
            for (reading, sign, z) in [(constrained, 1.0, gold_z), (all, -1.0, all_z)] {
                if sign > 0.0 && wrong(at) {
                    continue;
                }
                let share = (reading.log_z - z).exp();
                if share < MIN_GRADIENT {
                    continue;
                }
                reading.add_expectations(lattice, *country, sign * share, &mut gradient);
            }
        }
        gradient
    }
}

fn gold_labels(lattice: &Lattice, gold: &[Label], free: &[u8]) -> Vec<u8> {
    lattice
        .spans
        .iter()
        .map(|span| {
            (span.start..span.end).fold(u8::MAX, |allowed, unit| {
                allowed
                    & match free[unit] {
                        0 => 1 << gold[unit] as u8,
                        choices => choices,
                    }
            })
        })
        .collect()
}

impl ForwardBackward<'_> {
    fn add_expectations(
        &self,
        lattice: &Lattice,
        country: Option<CountryCode>,
        scale: f64,
        gradient: &mut Gradient,
    ) {
        if !self.log_z.is_finite() {
            return;
        }
        let mut transitions = vec![0.0f64; STATES * STATES];
        for (index, span) in lattice.spans.iter().enumerate() {
            let mut values = [0.0f32; LABELS];
            let mut set = 0u8;
            for label in Label::ALL {
                let next = label as usize;
                if !allowed(self.golds, index, label) {
                    continue;
                }
                let onward = self.edges[index][next] + self.beta[span.end][next] - self.log_z;
                let mut probability = 0.0;
                for previous in previous_states(span.start) {
                    let marginal = (self.alpha[span.start][previous]
                        + self.transitions[previous][next]
                        + onward)
                        .exp();
                    transitions[previous * STATES + next] += marginal;
                    probability += marginal;
                }
                let value = scale * probability;
                if value.abs() < MIN_GRADIENT {
                    continue;
                }
                values[next] = value as f32;
                set |= 1 << next;
            }
            if set == 0 {
                continue;
            }
            for feature in span.features_in(country) {
                let (sums, seen) = gradient.edge.entry(feature as usize).or_default();
                for (label, value) in values.iter().enumerate() {
                    if set & (1 << label) != 0 {
                        sums[label] += value;
                    }
                }
                *seen |= set;
            }
        }
        let len = lattice.len;
        for label in 0..LABELS {
            transitions[label * STATES + END] +=
                (self.alpha[len][label] + self.beta[len][label] - self.log_z).exp();
        }
        for table in std::iter::once(None).chain(country.map(Some)) {
            let target = gradient
                .transitions
                .entry(table)
                .or_insert_with(|| vec![0.0; STATES * STATES]);
            for (target, value) in target.iter_mut().zip(&transitions) {
                *target += (scale * value) as f32;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::dictionary::Dictionaries;
    use super::*;

    #[test]
    fn forward_backward_sums_every_labelling() {
        let tagger = LatticeTagger::new(Dictionaries::empty(), Weights::built_in());
        let lattice = tagger.lattice(&Tokens::new("kingsway 12"), &Suppression::default());
        assert_eq!(lattice.spans.len(), 2);
        let weights = Weights::built_in();
        let paths = decode::decode(&lattice, &weights, None, LABELS * LABELS, None);
        assert_eq!(paths.len(), LABELS * LABELS);
        let brute = log_sum(paths.iter().map(|path| f64::from(path.score)));
        let edges = span_edges(&lattice, &weights, None);
        let order = span_order(&lattice);
        let reading = ForwardBackward::new(&lattice, &weights, None, None, &order, edges);
        assert!(
            (reading.log_z - brute).abs() < 1e-3,
            "{} {brute}",
            reading.log_z
        );
        let mut gradient = Gradient::default();
        reading.add_expectations(&lattice, None, 1.0, &mut gradient);
        let bias = super::super::features::by_name("bias:bias") as usize;
        let (values, set) = gradient.edge[&bias];
        let total = (0..LABELS)
            .filter(|label| set & (1 << label) != 0)
            .map(|label| values[label])
            .sum::<f32>();
        assert!((total - 2.0).abs() < 1e-3, "{total}");
    }
}
