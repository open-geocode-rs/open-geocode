use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{
    country::CountryCode,
    error::Result,
    feature_properties::{Accuracy, PartMatch, QueryMatch},
    pack,
    search::{Pass, TextSearchHit, focus_band_of, sidecar},
};

pub const MODEL_VERSION: u32 = 2;

const SIDECAR_EXTENSION: &str = "confidence.json";

const POOLED_RIDGE: f64 = 1.0;

const COUNTRY_PRIOR: f64 = 10.0;

const MAX_NEWTON_STEPS: usize = 100;
const CONVERGED_STEP: f64 = 1e-10;

const MAX_DROPPED_WORDS: u8 = 4;

const LEGACY_FEATURES: usize = 23;
pub const FEATURES: usize = LEGACY_FEATURES + 18;

pub const FEATURE_NAMES: [&str; FEATURES] = [
    "bias",
    "pass_street",
    "pass_lenient",
    "one_edit",
    "two_edits",
    "prefix",
    "accuracy_interpolated",
    "accuracy_street",
    "accuracy_coarse",
    "postcode_agrees",
    "postcode_contradicts",
    "postcode_unknown",
    "area_agrees",
    "area_contradicts",
    "area_unknown",
    "number_matched",
    "number_missed",
    "unit_matched",
    "unit_missed",
    "disputed",
    "dropped_words",
    "margin",
    "lower_rank",
    "number_partial",
    "street_matched",
    "street_partial",
    "street_unmatched",
    "unit_partial",
    "postcode_partial",
    "locality_matched",
    "locality_partial",
    "region_matched",
    "region_partial",
    "country_matched",
    "country_partial",
    "reading",
    "parse_gap",
    "has_focus",
    "focus_band",
    "has_competitor",
    "same_match",
];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Agreement {
    #[default]
    Unstated,
    Agrees,
    Contradicts,
    Unknown,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Features {
    pub country: Option<CountryCode>,
    pub pass: Pass,
    pub edits: u8,
    pub prefix: bool,
    pub accuracy: Option<Accuracy>,
    pub postcode: Agreement,
    pub area: Agreement,
    pub number: Option<bool>,
    pub unit: Option<bool>,
    pub disputed: bool,
    pub dropped_words: u8,
    pub margin: f32,
    pub lower_rank: bool,
    pub numbered: bool,
    pub matched: QueryMatch,
    pub reading: u8,
    pub parse_gap: f32,
    pub focus_band: Option<u8>,
    pub competitor_matches: Option<bool>,
}

pub(super) fn observe(
    hit: &mut TextSearchHit,
    focus: Option<[f64; 2]>,
    competitor: Option<&TextSearchHit>,
) {
    let matched = hit.linkage();
    let features = &mut hit.features;
    features.matched = matched;
    features.reading = hit.signals.reading;
    features.parse_gap = hit.signals.parse_gap;
    features.focus_band = focus
        .zip(hit.record.point)
        .map(|_| focus_band_of(focus, hit.record.point));
    features.competitor_matches =
        competitor.map(|other| !matched.is_empty() && other.linkage() == matched);
}

impl Features {
    pub fn inputs(&self) -> [f64; FEATURES] {
        let flag = |value: bool| f64::from(u8::from(value));
        let agreement = |agreement: Agreement| {
            [
                flag(agreement == Agreement::Agrees),
                flag(agreement == Agreement::Contradicts),
                flag(agreement == Agreement::Unknown),
            ]
        };
        let [postcode_agrees, postcode_contradicts, postcode_unknown] = agreement(self.postcode);
        let [area_agrees, area_contradicts, area_unknown] = agreement(self.area);
        [
            1.0,
            flag(self.pass == Pass::Street),
            flag(self.pass == Pass::Lenient),
            flag(self.edits == 1),
            flag(self.edits >= 2),
            flag(self.prefix),
            flag(self.accuracy == Some(Accuracy::Interpolated)),
            flag(self.accuracy == Some(Accuracy::Street)),
            flag(matches!(
                self.accuracy,
                Some(Accuracy::Centroid | Accuracy::Approximate)
            )),
            postcode_agrees,
            postcode_contradicts,
            postcode_unknown,
            area_agrees,
            area_contradicts,
            area_unknown,
            flag(self.number == Some(true)),
            flag(self.number == Some(false)),
            flag(self.unit == Some(true)),
            flag(self.unit == Some(false)),
            flag(self.disputed),
            f64::from(self.dropped_words.min(MAX_DROPPED_WORDS)),
            f64::from(self.margin.clamp(0.0, 1.0)),
            flag(self.lower_rank),
            flag(self.matched.housenumber == Some(PartMatch::Partial)),
            flag(self.matched.street == Some(PartMatch::Matched)),
            flag(self.matched.street == Some(PartMatch::Partial)),
            flag(self.matched.street == Some(PartMatch::Unmatched)),
            flag(self.matched.unit == Some(PartMatch::Partial)),
            flag(self.matched.postcode == Some(PartMatch::Partial)),
            flag(self.matched.locality == Some(PartMatch::Matched)),
            flag(self.matched.locality == Some(PartMatch::Partial)),
            flag(self.matched.region == Some(PartMatch::Matched)),
            flag(self.matched.region == Some(PartMatch::Partial)),
            flag(self.matched.country == Some(PartMatch::Matched)),
            flag(self.matched.country == Some(PartMatch::Partial)),
            f64::from(self.reading),
            f64::from(self.parse_gap),
            flag(self.focus_band.is_some()),
            f64::from(self.focus_band.unwrap_or_default()),
            flag(self.competitor_matches.is_some()),
            flag(self.competitor_matches == Some(true)),
        ]
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Example {
    pub features: Features,
    pub correct: bool,
}

type Weights = [f64; FEATURES];

#[derive(Debug, Clone, PartialEq)]
pub struct Model {
    pooled: Weights,
    countries: BTreeMap<CountryCode, Weights>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Stored {
    version: u32,
    pack: String,
    features: Vec<String>,
    pooled: Vec<f64>,
    countries: BTreeMap<String, Vec<f64>>,
}

impl Model {
    pub fn new(pooled: Weights, countries: BTreeMap<CountryCode, Weights>) -> Self {
        Self { pooled, countries }
    }

    pub fn rate(&self, features: &Features) -> f32 {
        let weights = features
            .country
            .and_then(|country| self.countries.get(&country))
            .unwrap_or(&self.pooled);
        sigmoid(dot(weights, &features.inputs())) as f32
    }

    pub fn fit(examples: &[Example]) -> Self {
        let mut free = [POOLED_RIDGE; FEATURES];
        free[0] = 0.0;
        let pooled = fit_logistic(&examples.iter(), &[0.0; FEATURES], &free);
        let mut by_country = BTreeMap::<CountryCode, Vec<&Example>>::new();
        for example in examples {
            if let Some(country) = example.features.country {
                by_country.entry(country).or_default().push(example);
            }
        }
        let countries = by_country
            .into_iter()
            .map(|(country, examples)| {
                let weights =
                    fit_logistic(&examples.into_iter(), &pooled, &[COUNTRY_PRIOR; FEATURES]);
                (country, weights)
            })
            .collect();
        Self { pooled, countries }
    }

    pub fn countries(&self) -> impl Iterator<Item = CountryCode> + '_ {
        self.countries.keys().copied()
    }

    pub fn path(pack_file: &Path) -> PathBuf {
        pack_file.with_extension(SIDECAR_EXTENSION)
    }

    pub fn load(pack: &pack::Reader) -> Result<Option<Self>> {
        let path = Self::path(pack.path());
        let Some(text) = sidecar::read(&path)? else {
            return Ok(None);
        };
        let stored: Stored = serde_json::from_slice(&text)?;
        let refit = |why: &str| sidecar::refit(&path, why);
        let width = match stored.version {
            1 => LEGACY_FEATURES,
            MODEL_VERSION => FEATURES,
            _ => return Err(refit("is of another format version")),
        };
        if stored.features != FEATURE_NAMES[..width] {
            return Err(refit("rates other features"));
        }
        if stored.pack != sidecar::fingerprint(pack) {
            return Err(refit("was fit to another Pack"));
        }
        let weights = |values: Vec<f64>| -> Result<Weights> {
            if values.len() != width {
                return Err(refit("holds the wrong number of weights"));
            }
            let mut weights = [0.0; FEATURES];
            weights[..width].copy_from_slice(&values);
            Ok(weights)
        };
        let pooled = weights(stored.pooled)?;
        let countries = stored
            .countries
            .into_iter()
            .map(|(country, values)| {
                let country =
                    CountryCode::parse(&country).ok_or_else(|| refit("names no country"))?;
                Ok((country, weights(values)?))
            })
            .collect::<Result<_>>()?;
        Ok(Some(Self { pooled, countries }))
    }

    pub fn save(&self, pack: &pack::Reader) -> Result<PathBuf> {
        let path = Self::path(pack.path());
        let stored = Stored {
            version: MODEL_VERSION,
            pack: sidecar::fingerprint(pack),
            features: FEATURE_NAMES.iter().map(ToString::to_string).collect(),
            pooled: self.pooled.to_vec(),
            countries: self
                .countries
                .iter()
                .map(|(country, weights)| (country.to_string(), weights.to_vec()))
                .collect(),
        };
        sidecar::write(
            &path,
            SIDECAR_EXTENSION,
            serde_json::to_vec_pretty(&stored)?,
        )?;
        Ok(path)
    }
}

fn dot(weights: &Weights, inputs: &[f64; FEATURES]) -> f64 {
    weights
        .iter()
        .zip(inputs)
        .map(|(weight, input)| weight * input)
        .sum()
}

fn sigmoid(value: f64) -> f64 {
    1.0 / (1.0 + (-value).exp())
}

fn fit_logistic<'a>(
    examples: &(impl Iterator<Item = &'a Example> + Clone),
    prior: &Weights,
    strength: &Weights,
) -> Weights {
    let mut weights = *prior;
    for _ in 0..MAX_NEWTON_STEPS {
        let mut gradient = [0.0; FEATURES];
        let mut hessian = [[0.0; FEATURES]; FEATURES];
        for (index, strength) in strength.iter().enumerate() {
            gradient[index] = strength * (weights[index] - prior[index]);
            hessian[index][index] = strength + 1e-9;
        }
        for example in examples.clone() {
            let inputs = example.features.inputs();
            let chance = sigmoid(dot(&weights, &inputs));
            let error = chance - f64::from(u8::from(example.correct));
            let curvature = chance * (1.0 - chance);
            for row in 0..FEATURES {
                gradient[row] += error * inputs[row];
                for column in 0..FEATURES {
                    hessian[row][column] += curvature * inputs[row] * inputs[column];
                }
            }
        }
        let step = solve(hessian, gradient);
        let mut largest = 0.0f64;
        for (weight, step) in weights.iter_mut().zip(step) {
            *weight -= step;
            largest = largest.max(step.abs());
        }
        if largest < CONVERGED_STEP {
            break;
        }
    }
    weights
}

fn solve(mut matrix: [[f64; FEATURES]; FEATURES], mut vector: Weights) -> Weights {
    for column in 0..FEATURES {
        let pivot = (column..FEATURES)
            .max_by(|&left, &right| {
                matrix[left][column]
                    .abs()
                    .total_cmp(&matrix[right][column].abs())
            })
            .expect("a column has rows");
        matrix.swap(column, pivot);
        vector.swap(column, pivot);
        let (upper, lower) = matrix.split_at_mut(column + 1);
        let pivot_row = &upper[column];
        for (offset, row) in lower.iter_mut().enumerate() {
            let factor = row[column] / pivot_row[column];
            if factor == 0.0 {
                continue;
            }
            for (value, pivot) in row[column..].iter_mut().zip(&pivot_row[column..]) {
                *value -= factor * pivot;
            }
            vector[column + 1 + offset] -= factor * vector[column];
        }
    }
    let mut solution = [0.0; FEATURES];
    for row in (0..FEATURES).rev() {
        let known = (row + 1..FEATURES)
            .map(|index| matrix[row][index] * solution[index])
            .sum::<f64>();
        solution[row] = (vector[row] - known) / matrix[row][row];
    }
    solution
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::random::SplitMix64;

    fn synthetic(count: usize, country: Option<CountryCode>, seed: u64) -> Vec<Example> {
        let mut random = SplitMix64(seed);
        let mut draw = || random.next() as f64 / u64::MAX as f64;
        (0..count)
            .map(|_| {
                let features = Features {
                    country,
                    margin: draw() as f32,
                    edits: u8::from(draw() < 0.3),
                    ..Features::default()
                };
                let chance = sigmoid(
                    -1.0 + 4.0 * f64::from(features.margin) - 2.0 * f64::from(features.edits),
                );
                Example {
                    correct: draw() < chance,
                    features,
                }
            })
            .collect()
    }

    #[test]
    fn a_fit_recovers_a_monotone_law() {
        let model = Model::fit(&synthetic(4_000, None, 7));
        let margin = FEATURE_NAMES
            .iter()
            .position(|name| *name == "margin")
            .expect("margin");
        let typo = FEATURE_NAMES
            .iter()
            .position(|name| *name == "one_edit")
            .expect("one edit");
        assert!(
            (model.pooled[margin] - 4.0).abs() < 0.8,
            "{:?}",
            model.pooled
        );
        assert!((model.pooled[typo] + 2.0).abs() < 0.6, "{:?}", model.pooled);
        assert!((model.pooled[0] + 1.0).abs() < 0.5, "{:?}", model.pooled);

        let mut previous = 0.0;
        for step in 0..=10 {
            let features = Features {
                margin: step as f32 / 10.0,
                ..Features::default()
            };
            let rated = model.rate(&features);
            assert!((0.0..=1.0).contains(&rated));
            assert!(rated > previous, "confidence rises with the margin");
            let typo = model.rate(&Features {
                edits: 1,
                ..features
            });
            assert!(typo < rated, "a typo lowers it");
            previous = rated;
        }
    }

    #[test]
    fn a_country_of_few_examples_keeps_the_pooled_model() {
        let ca = CountryCode::parse("CA");
        let nz = CountryCode::parse("NZ");
        let mut examples = synthetic(3_000, ca, 1);
        examples.extend((0..5).map(|index| Example {
            features: Features {
                country: nz,
                margin: index as f32 / 10.0,
                ..Features::default()
            },
            correct: true,
        }));
        let model = Model::fit(&examples);
        let features = Features {
            margin: 0.2,
            ..Features::default()
        };
        let pooled = model.rate(&features);
        let new_zealand = model.rate(&Features {
            country: nz,
            ..features
        });
        let canada = model.rate(&Features {
            country: ca,
            ..features
        });
        assert!(
            (new_zealand - pooled).abs() < 0.15,
            "{new_zealand} strays from {pooled}"
        );
        assert!((canada - pooled).abs() < 0.05, "{canada} {pooled}");
        assert_eq!(
            model.countries().collect::<Vec<_>>(),
            [ca.unwrap(), nz.unwrap()]
        );
    }

    #[test]
    fn a_legacy_sidecar_keeps_its_pooled_and_country_probabilities_after_migration() {
        use crate::search::test_corpus::{address_record, corpus};
        let dir = corpus("confidence-migration", |writer| {
            writer
                .add(
                    &address_record("osm:node:1", "10", "Oak Road", None, None).into(),
                    None,
                )
                .expect("write");
        });
        let pack = pack::Reader::open(&dir).expect("pack");
        let path = Model::path(pack.path());
        let names = [
            "bias",
            "pass_street",
            "pass_lenient",
            "one_edit",
            "two_edits",
            "prefix",
            "accuracy_interpolated",
            "accuracy_street",
            "accuracy_coarse",
            "postcode_agrees",
            "postcode_contradicts",
            "postcode_unknown",
            "area_agrees",
            "area_contradicts",
            "area_unknown",
            "number_matched",
            "number_missed",
            "unit_matched",
            "unit_missed",
            "disputed",
            "dropped_words",
            "margin",
            "lower_rank",
        ];
        let mut pooled = vec![0.0; names.len()];
        pooled[21] = 2.0;
        let mut local = pooled.clone();
        local[22] = -3.0;
        let mut legacy = Stored {
            version: 1,
            pack: sidecar::fingerprint(&pack),
            features: names.map(String::from).to_vec(),
            pooled,
            countries: BTreeMap::from([("CA".to_string(), local)]),
        };
        let write = |stored: &Stored| {
            std::fs::write(&path, serde_json::to_vec(stored).expect("encode")).expect("write");
        };
        write(&legacy);
        let model = Model::load(&pack).expect("load").expect("v1");
        for (country, logit) in [(None, 1.0), (CountryCode::parse("CA"), -2.0)] {
            let features = Features {
                country,
                margin: 0.5,
                lower_rank: true,
                reading: 3,
                parse_gap: -1.5,
                focus_band: Some(5),
                competitor_matches: Some(true),
                ..Features::default()
            };
            assert_eq!(model.rate(&features), sigmoid(logit) as f32);
        }
        model.save(&pack).expect("save");
        let saved: Stored =
            serde_json::from_slice(&std::fs::read(&path).expect("read")).expect("stored");
        assert_eq!(saved.version, 2);
        assert_eq!(Model::load(&pack).expect("reload"), Some(model));
        legacy.features.swap(1, 2);
        write(&legacy);
        assert!(Model::load(&pack).is_err());
        legacy.features.swap(1, 2);
        legacy.pooled.push(0.0);
        write(&legacy);
        assert!(Model::load(&pack).is_err());
    }

    #[test]
    fn observed_parts_parser_focus_and_competition_stay_distinct() {
        let pack = pack::Reader::open(&*crate::search::test_corpus::RANKING).expect("pack");
        let mut hit = TextSearchHit::of_record(0, pack.record_summary(0).expect("address"));
        let mut other = TextSearchHit::of_record(1, pack.record_summary(1).expect("other"));
        let point = hit.record.point.expect("point");
        let value = |hit: &TextSearchHit, name: &str| {
            let index = FEATURE_NAMES
                .iter()
                .position(|field| *field == name)
                .expect("feature");
            hit.features.inputs()[index]
        };
        observe(&mut hit, None, None);
        assert_eq!(value(&hit, "has_focus"), 0.0);
        assert_eq!(value(&hit, "has_competitor"), 0.0);
        observe(&mut hit, None, Some(&other));
        assert_eq!(value(&hit, "same_match"), 0.0);
        hit.matched.street = Some(PartMatch::Matched);
        hit.matched.region = Some(PartMatch::Partial);
        hit.signals.reading = 2;
        hit.signals.parse_gap = -1.25;
        other.matched = hit.matched;
        observe(&mut hit, Some([point.lon, point.lat]), Some(&other));
        for name in [
            "street_matched",
            "region_partial",
            "has_focus",
            "has_competitor",
            "same_match",
        ] {
            assert_eq!(value(&hit, name), 1.0, "{name}");
        }
        assert_eq!(value(&hit, "region_matched"), 0.0);
        assert_eq!(value(&hit, "reading"), 2.0);
        assert_eq!(value(&hit, "parse_gap"), -1.25);
        assert_eq!(value(&hit, "focus_band"), 0.0);
        other.matched.street = Some(PartMatch::Partial);
        observe(&mut hit, Some([point.lon + 1.0, point.lat]), Some(&other));
        assert_eq!(value(&hit, "same_match"), 0.0);
        assert!(value(&hit, "focus_band") > 0.0);
    }
}
