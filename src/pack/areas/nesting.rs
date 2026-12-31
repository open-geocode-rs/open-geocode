use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
};

use rustc_hash::{FxHashMap, FxHashSet};
use serde::Serialize;

use crate::record::{
    PlaceLayer,
    chain::{ChainArea, ChainTown, NamedTiers, name_chain},
};

use super::block::AtomBlock;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct NestingReport {
    pub chains: u64,
    pub misordered_chains: u64,
    pub chains_with_an_unnamed_area: u64,
    pub inversions: Vec<Inversion>,
}

impl NestingReport {
    pub(crate) fn misordered(&self) -> Option<String> {
        (self.misordered_chains != 0).then(|| {
            format!(
                "{} chains of areas name a finer tier larger than a coarser one",
                self.misordered_chains
            )
        })
    }

    pub(crate) fn refusal(&self) -> Option<String> {
        self.misordered().or_else(|| {
            (!self.inversions.is_empty()).then(|| {
                format!(
                    "{} pairs of areas are named inside out",
                    self.inversions.len()
                )
            })
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Inversion {
    pub coarser: String,
    pub finer: String,
}

#[derive(Default)]
pub(crate) struct NestingCheck {
    report: NestingReport,
    around: FxHashMap<u64, Vec<u64>>,
    named: FxHashSet<(u64, u64)>,
}

impl NestingCheck {
    pub(crate) fn block<A>(
        &mut self,
        block: &AtomBlock<A>,
        area: impl Fn(&A) -> Option<ChainArea<u64>>,
        town: impl Fn(usize) -> Option<u64>,
    ) {
        let areas = block.areas().iter().map(area).collect::<Vec<_>>();
        let chains = block.every_chain().map(|chain| {
            chain
                .iter()
                .filter_map(|&id| areas[id as usize])
                .collect::<Vec<_>>()
        });
        let mut around = BTreeMap::<u64, Vec<u64>>::new();
        let mut named = BTreeSet::new();
        for (at, chain) in chains.enumerate() {
            let mut keys = chain.iter().map(|area| area.key).collect::<Vec<_>>();
            keys.sort_unstable();
            for key in &keys {
                around
                    .entry(*key)
                    .and_modify(|held| held.retain(|area| keys.binary_search(area).is_ok()))
                    .or_insert_with(|| keys.clone());
            }
            let tiers = name_chain(chain.iter().copied(), town(at).map(ChainTown::Area));
            named.extend(self.chain(&chain, &tiers));
        }
        self.named.extend(
            named
                .into_iter()
                .filter(|(coarser, finer)| around[coarser].binary_search(finer).is_ok()),
        );
        for (key, areas) in around {
            self.keep_around(key, areas);
        }
    }

    fn chain(&mut self, chain: &[ChainArea<u64>], named: &NamedTiers<u64>) -> Vec<(u64, u64)> {
        let size = |key: u64| {
            chain
                .iter()
                .find(|area| area.key == key)
                .map_or(0.0, |area| area.size)
        };
        let mut tiers = PlaceLayer::ADMIN
            .into_iter()
            .filter_map(|tier| named[tier as usize])
            .collect::<Vec<_>>();
        let [region, town] =
            [PlaceLayer::Region, PlaceLayer::Locality].map(|tier| named[tier as usize]);
        if let (Some(region), Some(town)) = (region, town)
            && size(town) > size(region)
            && let Some(at) = tiers.iter().position(|&key| key == region)
        {
            tiers.retain(|&key| key != town);
            tiers.insert(at, town);
        }
        self.report.chains += 1;
        self.report.misordered_chains +=
            u64::from(tiers.windows(2).any(|pair| size(pair[0]) < size(pair[1])));
        self.report.chains_with_an_unnamed_area += u64::from(
            chain
                .iter()
                .any(|area| area.label != PlaceLayer::Place && !named.contains(&Some(area.key))),
        );
        tiers
            .iter()
            .enumerate()
            .flat_map(|(at, &coarser)| tiers[at + 1..].iter().map(move |&finer| (coarser, finer)))
            .filter(|(coarser, finer)| coarser != finer)
            .collect()
    }

    fn keep_around(&mut self, key: u64, areas: Vec<u64>) {
        match self.around.entry(key) {
            std::collections::hash_map::Entry::Occupied(mut held) => held
                .get_mut()
                .retain(|area| areas.binary_search(area).is_ok()),
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(areas);
            }
        }
    }

    pub(crate) fn merge(mut self, other: Self) -> Self {
        self.report.chains += other.report.chains;
        self.report.misordered_chains += other.report.misordered_chains;
        self.report.chains_with_an_unnamed_area += other.report.chains_with_an_unnamed_area;
        self.named.extend(other.named);
        for (key, areas) in other.around {
            self.keep_around(key, areas);
        }
        self
    }

    pub(crate) fn finish(self, name: impl Fn(u64) -> String) -> NestingReport {
        let holds = |inner: u64, outer: u64| self.around[&inner].binary_search(&outer).is_ok();
        let mut inversions = self
            .named
            .iter()
            .copied()
            .filter(|&(coarser, finer)| holds(coarser, finer) && !holds(finer, coarser))
            .collect::<Vec<_>>();
        inversions.sort_unstable();
        NestingReport {
            inversions: inversions
                .into_iter()
                .map(|(coarser, finer)| Inversion {
                    coarser: name(coarser),
                    finer: name(finer),
                })
                .collect(),
            ..self.report
        }
    }
}

impl<A> AtomBlock<A> {
    fn every_chain(&self) -> impl Iterator<Item = Cow<'_, [u32]>> {
        let borders = self
            .edge_chains()
            .filter(|[left, right]| left != right)
            .collect::<BTreeSet<_>>();
        self.chains
            .iter()
            .map(|chain| Cow::Borrowed(chain.as_slice()))
            .chain(borders.into_iter().map(|sides| {
                let both = sides
                    .iter()
                    .flat_map(|&side| &self.chains[side as usize])
                    .copied()
                    .collect::<BTreeSet<_>>();
                Cow::Owned(both.into_iter().collect())
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZES: [(PlaceLayer, f64); 4] = [
        (PlaceLayer::Country, 100.0),
        (PlaceLayer::Region, 50.0),
        (PlaceLayer::District, 20.0),
        (PlaceLayer::Locality, 10.0),
    ];

    fn refusal(sizes: [(PlaceLayer, f64); 4]) -> Option<String> {
        let mut named = NamedTiers::<u64>::default();
        let chain = sizes.map(|(tier, size)| {
            named[tier as usize] = Some(tier as u64);
            ChainArea {
                key: tier as u64,
                label: tier,
                admin_level: None,
                size,
            }
        });
        let mut check = NestingCheck::default();
        check.chain(&chain, &named);
        check.finish(|key| key.to_string()).refusal()
    }

    fn resized(tier: PlaceLayer, size: f64) -> [(PlaceLayer, f64); 4] {
        SIZES.map(|(other, held)| (other, if other == tier { size } else { held }))
    }

    #[test]
    fn a_finer_tier_larger_than_a_coarser_one_is_refused() {
        assert_eq!(refusal(SIZES), None);
        let reason = "1 chains of areas name a finer tier larger than a coarser one";
        for (tier, size) in [
            (PlaceLayer::Region, 101.0),
            (PlaceLayer::District, 51.0),
            (PlaceLayer::Locality, 21.0),
        ] {
            assert_eq!(refusal(resized(tier, size)).as_deref(), Some(reason));
        }
    }

    #[test]
    fn only_a_town_larger_than_its_region_may_stand_before_it() {
        assert_eq!(refusal(resized(PlaceLayer::Locality, 51.0)), None);
        for size in [21.0, 50.0, 101.0] {
            let refused = refusal(resized(PlaceLayer::Locality, size));
            assert!(refused.is_some(), "{size}");
        }
        let mut district = resized(PlaceLayer::Locality, 60.0);
        district[2].1 = 55.0;
        assert!(refusal(district).is_some());
    }
}
