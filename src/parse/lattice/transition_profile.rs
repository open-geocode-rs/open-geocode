use std::collections::BTreeMap;

use super::{
    CountryCode, Label,
    decode::{Lattice, STATES},
    features,
};

type Adjustment = (Label, Label, f32);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Evidence {
    Postcode,
    RegionAndPostcode,
}

#[derive(Debug, Clone, PartialEq)]
struct AdjustedTransitions {
    preferred: Vec<f32>,
    fallback: Option<(Evidence, Vec<f32>)>,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct TransitionProfile(BTreeMap<CountryCode, AdjustedTransitions>);

impl TransitionProfile {
    pub(super) fn from_countries(countries: &BTreeMap<CountryCode, Vec<f32>>) -> Self {
        use Label::{Locality, Postcode, Region, Street};

        let postal = |amount| [(Locality, Region, amount), (Region, Postcode, amount)];
        let japan = [(Region, Locality, 4.0), (Locality, Street, 2.0)];
        let russia = [(Locality, Street, 0.5), (Region, Locality, 0.5)];
        let common = postal(1.0);
        let uk = postal(2.0);
        let india = postal(0.5);

        let settings = [
            ("JP", japan.as_slice(), None),
            ("US", common.as_slice(), None),
            ("CA", common.as_slice(), None),
            ("BR", common.as_slice(), None),
            (
                "GB",
                [].as_slice(),
                Some((Evidence::Postcode, uk.as_slice())),
            ),
            (
                "IN",
                india.as_slice(),
                Some((Evidence::RegionAndPostcode, india.as_slice())),
            ),
            ("RU", russia.as_slice(), None),
        ];
        Self(
            settings
                .into_iter()
                .filter_map(|(code, edits, conditional)| {
                    let code = CountryCode::parse(code).expect("valid country code");
                    let mut preferred = countries.get(&code)?.clone();
                    apply(&mut preferred, edits);
                    let fallback = conditional.map(|(evidence, extra)| {
                        let fallback = preferred.clone();
                        apply(&mut preferred, extra);
                        (evidence, fallback)
                    });
                    Some((
                        code,
                        AdjustedTransitions {
                            preferred,
                            fallback,
                        },
                    ))
                })
                .collect(),
        )
    }

    pub(super) fn transitions(
        &self,
        code: CountryCode,
        lattice: Option<&Lattice>,
    ) -> Option<&[f32]> {
        let adjusted = self.0.get(&code)?;
        if let (Some(lattice), Some((evidence, fallback))) = (lattice, &adjusted.fallback)
            && !evidence.supported(lattice, code)
        {
            return Some(fallback);
        }
        Some(&adjusted.preferred)
    }
}

fn apply(table: &mut [f32], edits: &[Adjustment]) {
    for &(from, to, amount) in edits {
        table[from as usize * STATES + to as usize] += std::f32::consts::LN_2 * amount;
    }
}

impl Evidence {
    fn supported(self, lattice: &Lattice, country: CountryCode) -> bool {
        lattice.spans.iter().any(|span| {
            span.country_features
                .iter()
                .any(|(code, feature)| *code == country && features::is_postcode_country(*feature))
                && (self == Self::Postcode
                    || lattice.spans.iter().any(|region| {
                        region.end == span.start && features::is_exact_region_in(region, country)
                    }))
        })
    }
}
