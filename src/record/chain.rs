use std::cmp::Ordering;

use super::{PlaceLayer, RowIndex};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum TownClaim {
    AddressLevel,
    Settlement(u8),
    UsualLevel,
}

impl TownClaim {
    pub(crate) fn to_byte(claim: Option<Self>) -> u8 {
        match claim {
            None => 0,
            Some(Self::AddressLevel) => 1,
            Some(Self::UsualLevel) => 2,
            Some(Self::Settlement(rank)) => rank.saturating_add(3),
        }
    }

    pub(crate) fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0 => None,
            1 => Some(Self::AddressLevel),
            2 => Some(Self::UsualLevel),
            rank => Some(Self::Settlement(rank - 3)),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ChainArea<K> {
    pub(crate) key: K,
    pub(crate) label: PlaceLayer,
    pub(crate) admin_level: Option<u8>,
    pub(crate) size: f64,
    pub(crate) town: Option<TownClaim>,
}

pub(crate) type NamedTiers<K> = [Option<K>; PlaceLayer::ALL.len()];

impl<K: Copy + Ord> ChainArea<K> {
    fn level_rank(&self) -> u8 {
        self.admin_level.unwrap_or(u8::MAX)
    }

    pub(crate) fn outside_in(left: &Self, right: &Self) -> Ordering {
        right
            .size
            .total_cmp(&left.size)
            .then_with(|| left.level_rank().cmp(&right.level_rank()))
            .then_with(|| left.key.cmp(&right.key))
    }

    fn smaller(left: &Self, right: &Self) -> Ordering {
        left.size
            .total_cmp(&right.size)
            .then_with(|| left.key.cmp(&right.key))
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Covering {
    pub(crate) tiers: NamedTiers<RowIndex>,
    pub(crate) areas: Vec<RowIndex>,
}

impl Covering {
    pub(crate) fn of(mut areas: Vec<ChainArea<RowIndex>>) -> Self {
        areas.sort_unstable_by(ChainArea::outside_in);
        Self {
            tiers: name_chain(areas.iter().copied()),
            areas: areas.into_iter().map(|area| area.key).collect(),
        }
    }

    pub(crate) fn tier(&self, tier: PlaceLayer) -> Option<RowIndex> {
        self.tiers[tier as usize]
    }

    pub(crate) fn tiers_of(&self, area: RowIndex) -> impl Iterator<Item = PlaceLayer> {
        PlaceLayer::ALL
            .into_iter()
            .zip(self.tiers)
            .filter_map(move |(tier, held)| (held == Some(area)).then_some(tier))
    }

    pub(crate) fn dot_town(&self) -> Option<RowIndex> {
        self.tier(PlaceLayer::Locality)
            .filter(|town| !self.areas.contains(town))
    }

    pub(crate) fn first_inside_the_town(&self) -> usize {
        let is_inside = |area: &RowIndex| {
            self.tiers_of(*area)
                .any(|tier| tier > PlaceLayer::Locality && tier != PlaceLayer::Place)
        };
        self.areas
            .iter()
            .position(is_inside)
            .unwrap_or(self.areas.len())
    }

    pub(crate) fn name(&mut self, tier: PlaceLayer, area: RowIndex) {
        self.tiers[tier as usize] = Some(area);
    }
}

pub(crate) fn name_chain<K: Copy + Ord>(
    areas: impl IntoIterator<Item = ChainArea<K>>,
) -> NamedTiers<K> {
    let mut named = [None; PlaceLayer::ALL.len()];
    let mut areas = areas.into_iter().collect::<Vec<_>>();
    areas.sort_unstable_by(ChainArea::outside_in);

    let mut around = areas.as_slice();
    if let Some(country) = around
        .iter()
        .rposition(|area| area.label == PlaceLayer::Country)
    {
        named[PlaceLayer::Country as usize] = Some(around[country].key);
        around = &around[country..];
    }
    if let Some(region) = around
        .iter()
        .position(|area| area.label == PlaceLayer::Region)
    {
        named[PlaceLayer::Region as usize] = Some(around[region].key);
        around = &around[region..];
    }

    let town = town_among(around);
    let anchors = [PlaceLayer::Country, PlaceLayer::Region].map(|tier| named[tier as usize]);
    named[PlaceLayer::Locality as usize] = town;
    let around = around
        .iter()
        .filter(|area| area.label != PlaceLayer::Place || Some(area.key) == town)
        .collect::<Vec<_>>();
    let mut last = PlaceLayer::Region;
    let mut inside_town = town.is_none();
    for (at, area) in around.iter().enumerate() {
        let is_drawn_twice = || {
            last >= PlaceLayer::Locality
                && around
                    .get(at + 1)
                    .is_some_and(|next| next.size.total_cmp(&area.size).is_eq())
        };
        if Some(area.key) == town {
            last = PlaceLayer::Locality;
            inside_town = true;
        } else if !anchors.contains(&Some(area.key))
            && !is_drawn_twice()
            && let Some(tier) = next_tier(area.label, last, inside_town)
        {
            named[tier as usize] = Some(area.key);
            last = tier;
        }
    }
    named[PlaceLayer::Place as usize] = areas
        .iter()
        .filter(|area| area.label == PlaceLayer::Place && area.admin_level.is_none())
        .filter(|area| Some(area.key) != town)
        .min_by(|left, right| ChainArea::smaller(left, right))
        .map(|area| area.key);
    named
}

fn town_among<K: Copy + Ord>(areas: &[ChainArea<K>]) -> Option<K> {
    areas
        .iter()
        .filter_map(|area| Some((area.town?, area)))
        .min_by(|(left_claim, left), (right_claim, right)| {
            left_claim
                .cmp(right_claim)
                .then_with(|| ChainArea::smaller(left, right))
        })
        .map(|(_, area)| area.key)
}

fn next_tier(label: PlaceLayer, last: PlaceLayer, inside_town: bool) -> Option<PlaceLayer> {
    let open = |tier: &PlaceLayer| {
        *tier > last
            && *tier != PlaceLayer::Locality
            && (inside_town || *tier < PlaceLayer::Locality)
    };
    let free = || PlaceLayer::ADMIN.into_iter().filter(open);
    free().find(|tier| *tier == label).or_else(|| free().next())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use crate::util::random::SplitMix64;

    use super::*;

    const CASES: u64 = 4_000;

    fn area(key: u32, label: PlaceLayer, admin_level: u8, size: f64) -> ChainArea<u32> {
        ChainArea {
            key,
            label,
            admin_level: Some(admin_level),
            size,
            town: (label == PlaceLayer::Locality).then_some(TownClaim::UsualLevel),
        }
    }

    fn settled(rank: u8, area: ChainArea<u32>) -> ChainArea<u32> {
        ChainArea {
            town: Some(TownClaim::Settlement(rank)),
            ..area
        }
    }

    fn drawn_chain(random: &mut SplitMix64) -> Vec<ChainArea<u32>> {
        (0..random.below(16) as u32)
            .map(|key| ChainArea {
                key,
                label: PlaceLayer::ALL[random.below(PlaceLayer::ALL.len())],
                admin_level: (random.below(5) > 0).then(|| 2 + random.below(10) as u8),
                size: random.below(12) as f64,
                town: TownClaim::from_byte(random.below(14).saturating_sub(7) as u8),
            })
            .collect()
    }

    fn every_chain(check: impl Fn(u64, &mut SplitMix64, Vec<ChainArea<u32>>)) {
        for seed in 0..CASES {
            let mut random = SplitMix64(seed);
            let chain = drawn_chain(&mut random);
            check(seed, &mut random, chain);
        }
    }

    fn tiers(chain: &[ChainArea<u32>]) -> Vec<(PlaceLayer, ChainArea<u32>)> {
        let named = name_chain(chain.iter().copied());
        PlaceLayer::ADMIN
            .into_iter()
            .filter_map(|tier| {
                let key = named[tier as usize]?;
                Some((tier, *chain.iter().find(|area| area.key == key)?))
            })
            .collect()
    }

    fn named_tiers(chain: &[ChainArea<u32>]) -> Vec<(PlaceLayer, u32)> {
        tiers(chain)
            .into_iter()
            .map(|(tier, area)| (tier, area.key))
            .collect()
    }

    #[test]
    fn no_finer_tier_is_larger_and_no_two_tiers_fight_for_an_area_in_any_chain() {
        every_chain(|seed, _, chain| {
            let named = tiers(&chain);
            assert!(
                named
                    .windows(2)
                    .all(|pair| pair[0].1.size >= pair[1].1.size),
                "seed {seed}: {named:?}"
            );
            for (at, (tier, area)) in named.iter().enumerate() {
                let other = named[..at].iter().find(|(_, held)| held.key == area.key);
                assert!(
                    other.is_none() || *tier == PlaceLayer::Locality,
                    "seed {seed}: {named:?}"
                );
            }
        });
    }

    #[test]
    fn the_order_areas_arrive_in_never_changes_a_name() {
        every_chain(|seed, random, mut chain| {
            let named = name_chain(chain.iter().copied());
            random.shuffle(&mut chain);
            assert_eq!(name_chain(chain.iter().copied()), named, "seed {seed}");
        });
    }

    #[test]
    fn an_area_inside_all_others_changes_no_tier_around_it_unless_it_can_anchor_the_chain() {
        every_chain(|seed, random, chain| {
            let mut inner = ChainArea {
                key: 99,
                size: -1.0,
                ..area(
                    0,
                    PlaceLayer::ALL[random.below(PlaceLayer::ALL.len())],
                    11,
                    0.0,
                )
            };
            inner.town = TownClaim::from_byte(random.below(7) as u8);
            let can_anchor = inner.town.is_some()
                || matches!(inner.label, PlaceLayer::Country | PlaceLayer::Region);
            if can_anchor {
                return;
            }
            let before = named_tiers(&chain);
            let mut grown = chain.clone();
            grown.push(inner);
            let mut after = named_tiers(&grown);
            after.retain(|(_, key)| *key != 99);
            assert_eq!(after, before, "seed {seed}: {inner:?} in {chain:?}");
        });
    }

    #[test]
    fn a_county_and_a_borough_on_one_ground_inside_a_city_take_one_tier() {
        let chain = [
            area(1, PlaceLayer::Country, 2, 90.0),
            area(2, PlaceLayer::Region, 4, 50.0),
            settled(0, area(3, PlaceLayer::SubRegion, 5, 9.0)),
            area(4, PlaceLayer::District, 6, 3.0),
            area(5, PlaceLayer::SubDistrict, 7, 3.0),
            area(6, PlaceLayer::Neighbourhood, 10, 1.0),
        ];
        assert_eq!(
            named_tiers(&chain),
            [
                (PlaceLayer::Country, 1),
                (PlaceLayer::Region, 2),
                (PlaceLayer::Locality, 3),
                (PlaceLayer::SubLocality, 5),
                (PlaceLayer::Neighbourhood, 6),
            ]
        );
    }

    #[test]
    fn areas_on_equal_ground_are_named_by_level_in_any_order() {
        let paris = [
            area(1, PlaceLayer::Region, 4, 100.0),
            area(2, PlaceLayer::District, 6, 10.0),
            area(3, PlaceLayer::SubDistrict, 7, 10.0),
            area(4, PlaceLayer::Locality, 8, 10.0),
        ];
        let expected = [
            (PlaceLayer::Region, 1),
            (PlaceLayer::District, 2),
            (PlaceLayer::SubDistrict, 3),
            (PlaceLayer::Locality, 4),
        ];
        assert_eq!(named_tiers(&paris), expected);
        let mut turned = paris;
        turned.reverse();
        assert_eq!(named_tiers(&turned), expected);
    }

    #[test]
    fn a_chain_with_more_areas_than_tiers_leaves_the_rest_unnamed_and_keeps_its_town() {
        let mut chain = vec![
            area(0, PlaceLayer::Country, 2, 100.0),
            area(1, PlaceLayer::Region, 4, 90.0),
            area(20, PlaceLayer::Locality, 8, 40.0),
        ];
        chain.extend((2..8).map(|key| area(key, PlaceLayer::District, 6, 80.0 - f64::from(key))));
        chain.extend(
            (21..27).map(|key| area(key, PlaceLayer::Neighbourhood, 10, 60.0 - f64::from(key))),
        );
        let named = named_tiers(&chain);
        assert!(named.contains(&(PlaceLayer::Locality, 20)), "{named:?}");
        assert_eq!(
            named,
            [
                (PlaceLayer::Country, 0),
                (PlaceLayer::Region, 1),
                (PlaceLayer::District, 2),
                (PlaceLayer::SubDistrict, 3),
                (PlaceLayer::Locality, 20),
                (PlaceLayer::Neighbourhood, 21),
                (PlaceLayer::SubNeighbourhood, 22),
            ]
        );
    }

    #[test]
    fn a_grouping_around_the_region_is_not_named() {
        let chain = [
            area(1, PlaceLayer::Country, 2, 100.0),
            area(2, PlaceLayer::Place, 3, 90.0),
            area(3, PlaceLayer::Region, 4, 20.0),
        ];
        assert_eq!(
            named_tiers(&chain),
            [(PlaceLayer::Country, 1), (PlaceLayer::Region, 3)]
        );
    }

    #[test]
    fn on_a_border_the_smaller_country_is_the_country() {
        let chain = [
            area(1, PlaceLayer::Country, 2, 100.0),
            area(2, PlaceLayer::Region, 4, 30.0),
            area(3, PlaceLayer::Country, 2, 50.0),
        ];
        assert_eq!(
            named_tiers(&chain),
            [(PlaceLayer::Country, 3), (PlaceLayer::Region, 2)]
        );
    }

    #[test]
    fn a_city_mapped_above_the_town_level_is_the_town_and_the_borough_lies_inside_it() {
        let toronto = settled(0, area(3, PlaceLayer::District, 6, 30.0));
        let chain = [
            area(1, PlaceLayer::Country, 2, 100.0),
            area(2, PlaceLayer::Region, 4, 90.0),
            toronto,
            area(4, PlaceLayer::Locality, 8, 10.0),
            area(5, PlaceLayer::Neighbourhood, 10, 1.0),
        ];
        assert_eq!(
            named_tiers(&chain),
            [
                (PlaceLayer::Country, 1),
                (PlaceLayer::Region, 2),
                (PlaceLayer::Locality, 3),
                (PlaceLayer::SubLocality, 4),
                (PlaceLayer::Neighbourhood, 5),
            ]
        );
    }

    #[test]
    fn a_level_that_addresses_name_is_the_town_around_or_inside_any_settlement() {
        every_chain(|seed, random, mut chain| {
            let Some(at) = (!chain.is_empty()).then(|| random.below(chain.len())) else {
                return;
            };
            for area in &mut chain {
                area.label = area.label.max(PlaceLayer::SubRegion);
                area.town = area.town.max(Some(TownClaim::Settlement(0)));
            }
            chain[at].town = Some(TownClaim::AddressLevel);
            let town = name_chain(chain.iter().copied())[PlaceLayer::Locality as usize];
            assert_eq!(town, Some(chain[at].key), "seed {seed}: {chain:?}");
        });
    }

    #[test]
    fn a_village_is_the_town_before_the_usual_level_around_it() {
        let chain = [
            area(1, PlaceLayer::Region, 4, 90.0),
            area(2, PlaceLayer::Locality, 8, 10.0),
            settled(2, area(3, PlaceLayer::SubLocality, 9, 5.0)),
        ];
        assert_eq!(
            named_tiers(&chain),
            [
                (PlaceLayer::Region, 1),
                (PlaceLayer::SubRegion, 2),
                (PlaceLayer::Locality, 3),
            ]
        );
    }

    #[test]
    fn a_claim_reads_back_from_its_byte() {
        for byte in 0..=u8::MAX {
            assert_eq!(TownClaim::to_byte(TownClaim::from_byte(byte)), byte);
        }
    }

    #[test]
    fn a_city_state_is_both_region_and_town() {
        let berlin = settled(0, area(2, PlaceLayer::Region, 4, 20.0));
        let chain = [
            area(1, PlaceLayer::Country, 2, 100.0),
            berlin,
            area(3, PlaceLayer::SubLocality, 9, 3.0),
        ];
        assert_eq!(
            named_tiers(&chain),
            [
                (PlaceLayer::Country, 1),
                (PlaceLayer::Region, 2),
                (PlaceLayer::Locality, 2),
                (PlaceLayer::SubLocality, 3),
            ]
        );
        let names = named_tiers(&chain)
            .into_iter()
            .map(|(_, key)| key)
            .collect::<BTreeSet<_>>();
        assert_eq!(names.len(), 3);
    }
}
