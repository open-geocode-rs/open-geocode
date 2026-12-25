use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
};

use rustc_hash::{FxHashMap, FxHashSet};
use serde::Serialize;

use crate::record::{
    PlaceLayer,
    chain::{ChainArea, name_chain},
};

use super::block::AtomBlock;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ChainReport {
    pub chains: u64,
    pub misordered_chains: u64,
    pub chains_with_an_unnamed_area: u64,
    pub inversions: Vec<Inversion>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Inversion {
    pub coarser: String,
    pub finer: String,
}

#[derive(Default)]
pub(super) struct ChainCheck {
    report: ChainReport,
    around: FxHashMap<u64, Vec<u64>>,
    named: FxHashSet<(u64, u64)>,
}

impl ChainCheck {
    pub(super) fn block<A>(
        &mut self,
        block: &AtomBlock<A>,
        area: impl Fn(&A) -> Option<ChainArea<u64>>,
    ) {
        let areas = block.areas().iter().map(area).collect::<Vec<_>>();
        self.chains(block.every_chain().map(|chain| {
            chain
                .iter()
                .filter_map(|&id| areas[id as usize])
                .collect::<Vec<_>>()
        }));
    }

    fn chains(&mut self, chains: impl IntoIterator<Item = Vec<ChainArea<u64>>>) {
        let mut around = BTreeMap::<u64, Vec<u64>>::new();
        let mut named = BTreeSet::new();
        for chain in chains {
            let mut keys = chain.iter().map(|area| area.key).collect::<Vec<_>>();
            keys.sort_unstable();
            for key in &keys {
                around
                    .entry(*key)
                    .and_modify(|held| held.retain(|area| keys.binary_search(area).is_ok()))
                    .or_insert_with(|| keys.clone());
            }
            named.extend(self.chain(&chain));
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

    fn chain(&mut self, chain: &[ChainArea<u64>]) -> Vec<(u64, u64)> {
        let named = name_chain(chain.iter().copied());
        let tiers = PlaceLayer::ADMIN
            .into_iter()
            .filter_map(|tier| named[tier as usize])
            .collect::<Vec<_>>();
        let size = |key: u64| {
            chain
                .iter()
                .find(|area| area.key == key)
                .map_or(0.0, |area| area.size)
        };
        self.report.chains += 1;
        self.report.misordered_chains +=
            u64::from(tiers.windows(2).any(|pair| size(pair[0]) < size(pair[1])));
        self.report.chains_with_an_unnamed_area += u64::from(
            chain
                .iter()
                .any(|area| area.layer != PlaceLayer::Place && !named.contains(&Some(area.key))),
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

    pub(super) fn merge(mut self, other: Self) -> Self {
        self.report.chains += other.report.chains;
        self.report.misordered_chains += other.report.misordered_chains;
        self.report.chains_with_an_unnamed_area += other.report.chains_with_an_unnamed_area;
        self.named.extend(other.named);
        for (key, areas) in other.around {
            self.keep_around(key, areas);
        }
        self
    }

    pub(super) fn finish(self, name: impl Fn(u64) -> String) -> ChainReport {
        let holds = |inner: u64, outer: u64| self.around[&inner].binary_search(&outer).is_ok();
        let mut inversions = self
            .named
            .iter()
            .copied()
            .filter(|&(coarser, finer)| holds(coarser, finer) && !holds(finer, coarser))
            .collect::<Vec<_>>();
        inversions.sort_unstable();
        ChainReport {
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

    fn area(key: u64, layer: PlaceLayer, admin_level: u8, size: f64) -> ChainArea<u64> {
        ChainArea {
            key,
            layer,
            secondary: None,
            admin_level: Some(admin_level),
            size,
        }
    }

    fn checked(blocks: &[Vec<Vec<ChainArea<u64>>>]) -> ChainReport {
        let mut check = ChainCheck::default();
        for block in blocks {
            check.chains(block.iter().cloned());
        }
        check.finish(|key| key.to_string())
    }

    #[test]
    fn a_coarser_tier_inside_a_finer_one_is_reported_once() {
        let municipality = area(1, PlaceLayer::District, 7, 2.0);
        let unit = area(2, PlaceLayer::SubDistrict, 6, 8.0);
        let report = checked(&[
            vec![vec![unit], vec![municipality, unit]],
            vec![vec![municipality, unit]],
        ]);
        assert_eq!(report.chains, 3);
        assert_eq!(report.misordered_chains, 2);
        assert_eq!(
            report.inversions,
            [Inversion {
                coarser: "1".into(),
                finer: "2".into(),
            }]
        );
    }

    #[test]
    fn an_overlap_that_looks_nested_in_one_block_is_no_inversion() {
        let district = area(1, PlaceLayer::District, 6, 9.0);
        let town = area(2, PlaceLayer::Locality, 8, 5.0);
        let report = checked(&[vec![vec![town], vec![district, town]], vec![vec![district]]]);
        assert_eq!(report.inversions, []);
        assert_eq!(report.misordered_chains, 0);
    }

    #[test]
    fn two_areas_of_one_tier_leave_one_unnamed() {
        let province = area(1, PlaceLayer::Region, 5, 9.0);
        let municipality = area(2, PlaceLayer::Region, 6, 5.0);
        let grouping = area(3, PlaceLayer::Place, 3, 20.0);
        let report = checked(&[vec![
            vec![province, grouping],
            vec![province, municipality, grouping],
        ]]);
        assert_eq!(report.chains_with_an_unnamed_area, 1);
    }

    #[test]
    fn blocks_checked_apart_report_what_blocks_checked_together_do() {
        let district = area(1, PlaceLayer::District, 7, 2.0);
        let unit = area(2, PlaceLayer::SubDistrict, 6, 8.0);
        let town = area(3, PlaceLayer::Locality, 8, 9.0);
        let blocks = [
            vec![vec![unit], vec![district, unit, town]],
            vec![vec![town], vec![unit, town]],
            vec![vec![district, unit]],
        ];
        let apart = blocks
            .iter()
            .map(|block| {
                let mut check = ChainCheck::default();
                check.chains(block.iter().cloned());
                check
            })
            .fold(ChainCheck::default(), ChainCheck::merge)
            .finish(|key| key.to_string());
        assert_eq!(apart, checked(&blocks));
    }
}
