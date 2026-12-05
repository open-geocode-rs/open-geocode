use crate::country::CountryCode;
use crate::parse::types::Label;

use super::{
    decode::{self, END, LABELS, Lattice, START, STATES, previous_states},
    weights::Weights,
};

pub(crate) fn span_edges(
    lattice: &Lattice,
    weights: &Weights,
    country: Option<CountryCode>,
) -> Vec<[f64; LABELS]> {
    lattice
        .spans
        .iter()
        .map(|span| weights.edges(span, country).map(f64::from))
        .collect()
}

pub(crate) fn span_order(lattice: &Lattice) -> Vec<usize> {
    let mut order = (0..lattice.spans.len()).collect::<Vec<_>>();
    order.sort_by_key(|index| lattice.spans[*index].end);
    order
}

pub(crate) struct ForwardBackward<'a> {
    pub(crate) golds: Option<&'a [u8]>,
    pub(crate) edges: Vec<[f64; LABELS]>,
    pub(crate) transitions: [[f64; STATES]; STATES],
    pub(crate) alpha: Vec<[f64; STATES]>,
    pub(crate) beta: Vec<[f64; STATES]>,
    pub(crate) log_z: f64,
}

impl<'a> ForwardBackward<'a> {
    pub(crate) fn new(
        lattice: &Lattice,
        weights: &Weights,
        country: Option<CountryCode>,
        golds: Option<&'a [u8]>,
        order: &[usize],
        edges: Vec<[f64; LABELS]>,
    ) -> Self {
        let table = weights.transitions(country);
        let transitions: [[f64; STATES]; STATES] = std::array::from_fn(|previous| {
            std::array::from_fn(|next| f64::from(table.get(previous, next)))
        });
        let len = lattice.len;
        let mut alpha = vec![[f64::NEG_INFINITY; STATES]; len + 1];
        alpha[0][START] = 0.0;
        let mut sums = vec![[None; LABELS]; len + 1];
        for &index in order {
            let span = &lattice.spans[index];
            for label in Label::ALL {
                if !allowed(golds, index, label) {
                    continue;
                }
                let next = label as usize;
                let incoming =
                    *sums[span.start][next].get_or_insert_with(|| {
                        log_sum(previous_states(span.start).map(|previous| {
                            alpha[span.start][previous] + transitions[previous][next]
                        }))
                    });
                let value = incoming + edges[index][next];
                alpha[span.end][next] = log_add(alpha[span.end][next], value);
            }
        }
        let mut beta = vec![[f64::NEG_INFINITY; STATES]; len + 1];
        for label in 0..LABELS {
            beta[len][label] = transitions[label][END];
        }
        for &index in order.iter().rev() {
            let span = &lattice.spans[index];
            for label in Label::ALL {
                if !allowed(golds, index, label) {
                    continue;
                }
                let next = label as usize;
                let onward = edges[index][next] + beta[span.end][next];
                for previous in previous_states(span.start) {
                    beta[span.start][previous] = log_add(
                        beta[span.start][previous],
                        transitions[previous][next] + onward,
                    );
                }
            }
        }
        let log_z = log_sum((0..LABELS).map(|label| alpha[len][label] + beta[len][label]));
        Self {
            golds,
            edges,
            transitions,
            alpha,
            beta,
            log_z,
        }
    }
}

pub(crate) fn allowed(golds: Option<&[u8]>, index: usize, label: Label) -> bool {
    golds.is_none_or(|golds| golds[index] & (1 << label as u8) != 0)
}

pub(super) fn label_marginals(lattice: &Lattice, weights: &Weights) -> Vec<[f64; LABELS]> {
    let order = span_order(lattice);
    let readings = decode::countries(lattice)
        .into_iter()
        .map(|country| {
            let edges = span_edges(lattice, weights, country);
            ForwardBackward::new(lattice, weights, country, None, &order, edges)
        })
        .collect::<Vec<_>>();
    let total = log_sum(readings.iter().map(|reading| reading.log_z));
    let mut marginals = vec![[0.0; LABELS]; lattice.len];
    if !total.is_finite() {
        return marginals;
    }
    for reading in &readings {
        for (index, span) in lattice.spans.iter().enumerate() {
            for label in 0..LABELS {
                let onward = reading.edges[index][label] + reading.beta[span.end][label] - total;
                let probability = previous_states(span.start)
                    .map(|previous| {
                        (reading.alpha[span.start][previous]
                            + reading.transitions[previous][label]
                            + onward)
                            .exp()
                    })
                    .sum::<f64>();
                for unit in &mut marginals[span.start..span.end] {
                    unit[label] += probability;
                }
            }
        }
    }
    marginals
}

fn log_add(left: f64, right: f64) -> f64 {
    let high = left.max(right);
    let gap = -(left - right).abs();
    if high == f64::NEG_INFINITY || gap < -37.5 {
        return high;
    }
    high + (1.0 + gap.exp()).ln()
}

pub(crate) fn log_sum(values: impl Iterator<Item = f64>) -> f64 {
    values.fold(f64::NEG_INFINITY, log_add)
}
