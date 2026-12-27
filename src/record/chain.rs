use std::cmp::Ordering;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use super::{PlaceLayer, RowIndex};

/// Where an area of a result comes from.
///
/// - `address`: the result's address states this town.
/// - `nearby_addresses`: the addresses in the same areas state this town.
/// - `map`: OpenStreetMap links the areas to this city or settlement.
/// - `fallback`: none of these choose, so the admin levels and the town
///   points of the map do.
/// - `point`: an area in `hierarchy` that is near the result and is not known
///   to cover it, such as a town that is mapped as a point.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum AreaSource {
    Address,
    NearbyAddresses,
    Map,
    Fallback,
    Point,
}

impl AreaSource {
    const OF_A_TOWN: [Self; 4] = [
        Self::Address,
        Self::NearbyAddresses,
        Self::Map,
        Self::Fallback,
    ];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct TownBasis {
    pub source: AreaSource,
    pub settlement_name: bool,
}

impl TownBasis {
    pub(crate) const BYTES: u8 = 2 * AreaSource::OF_A_TOWN.len() as u8;

    pub(crate) fn to_byte(self) -> u8 {
        2 * self.source as u8 + u8::from(self.settlement_name)
    }

    pub(crate) fn from_byte(byte: u8) -> Option<Self> {
        Some(Self {
            source: *AreaSource::OF_A_TOWN.get(usize::from(byte / 2))?,
            settlement_name: byte % 2 == 1,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChainTown<K> {
    Area(K),
    Point(K, u8),
}

impl<K: Copy> ChainTown<K> {
    pub(crate) fn key(self) -> K {
        match self {
            Self::Area(key) | Self::Point(key, _) => key,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ChainArea<K> {
    pub(crate) key: K,
    pub(crate) label: PlaceLayer,
    pub(crate) admin_level: Option<u8>,
    pub(crate) size: f64,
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
    pub(crate) nearby: Vec<RowIndex>,
    pub(crate) basis: Option<TownBasis>,
}

impl Covering {
    pub(crate) fn of(
        mut areas: Vec<ChainArea<RowIndex>>,
        town: Option<(ChainTown<RowIndex>, TownBasis)>,
    ) -> Self {
        areas.sort_unstable_by(ChainArea::outside_in);
        Self {
            tiers: name_chain(areas.iter().copied(), town.map(|(town, _)| town)),
            areas: areas.into_iter().map(|area| area.key).collect(),
            nearby: Vec::new(),
            basis: town.map(|(_, basis)| basis),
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

    pub(crate) fn with_the_areas_nearby(&self) -> Vec<RowIndex> {
        let mut listed = [self.areas.as_slice(), &self.nearby].concat();
        for (tier, area) in PlaceLayer::ALL.into_iter().zip(self.tiers) {
            let Some(area) = area.filter(|area| !listed.contains(area)) else {
                continue;
            };
            let is_finer = |listed: &RowIndex| {
                self.tiers_of(*listed)
                    .any(|other| other > tier && other != PlaceLayer::Place)
            };
            let at = listed.iter().position(is_finer).unwrap_or(listed.len());
            listed.insert(at, area);
        }
        listed
    }

    pub(crate) fn name(&mut self, tier: PlaceLayer, area: RowIndex) {
        self.tiers[tier as usize] = Some(area);
    }
}

pub(crate) fn name_chain<K: Copy + Ord>(
    areas: impl IntoIterator<Item = ChainArea<K>>,
    town: Option<ChainTown<K>>,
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

    let anchors = [PlaceLayer::Country, PlaceLayer::Region].map(|tier| named[tier as usize]);
    let town_area = town.and_then(|town| match town {
        ChainTown::Area(key) => Some(key),
        ChainTown::Point(..) => None,
    });
    let is_part_of_the_point = |area: &ChainArea<K>| match (town, area.admin_level) {
        (Some(ChainTown::Point(_, rank)), Some(level)) => level.saturating_mul(2) >= rank,
        _ => false,
    };
    named[PlaceLayer::Locality as usize] = town.map(ChainTown::key);
    let around = around
        .iter()
        .filter(|area| area.label != PlaceLayer::Place || Some(area.key) == town_area)
        .collect::<Vec<_>>();
    let starts_inside =
        town_area.is_some() && !around.iter().any(|area| Some(area.key) == town_area);
    let mut last = if starts_inside {
        PlaceLayer::Locality
    } else {
        PlaceLayer::Region
    };
    let mut inside_town = town.is_none() || starts_inside;
    for (at, area) in around.iter().enumerate() {
        if !inside_town && is_part_of_the_point(area) {
            last = last.max(PlaceLayer::Locality);
            inside_town = true;
        }
        let is_drawn_twice = || {
            last >= PlaceLayer::Locality
                && around
                    .get(at + 1)
                    .is_some_and(|next| next.size.total_cmp(&area.size).is_eq())
        };
        if Some(area.key) == town_area {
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
        .filter(|area| Some(area.key) != town_area)
        .min_by(|left, right| ChainArea::smaller(left, right))
        .map(|area| area.key);
    named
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
        }
    }

    fn drawn_chain(random: &mut SplitMix64) -> Vec<ChainArea<u32>> {
        (0..random.below(16) as u32)
            .map(|key| ChainArea {
                key,
                label: PlaceLayer::ALL[random.below(PlaceLayer::ALL.len())],
                admin_level: (random.below(5) > 0).then(|| 2 + random.below(10) as u8),
                size: random.below(12) as f64,
            })
            .collect()
    }

    fn drawn_town(random: &mut SplitMix64, chain: &[ChainArea<u32>]) -> Option<ChainTown<u32>> {
        match random.below(3) {
            0 => Some(ChainTown::Point(98, 16 + random.below(4) as u8)),
            1 if !chain.is_empty() => Some(ChainTown::Area(chain[random.below(chain.len())].key)),
            _ => None,
        }
    }

    fn every_chain(check: impl Fn(u64, &mut SplitMix64, Vec<ChainArea<u32>>)) {
        for seed in 0..CASES {
            let mut random = SplitMix64(seed);
            let chain = drawn_chain(&mut random);
            check(seed, &mut random, chain);
        }
    }

    fn tiers(
        chain: &[ChainArea<u32>],
        town: Option<ChainTown<u32>>,
    ) -> Vec<(PlaceLayer, ChainArea<u32>)> {
        let named = name_chain(chain.iter().copied(), town);
        PlaceLayer::ADMIN
            .into_iter()
            .filter_map(|tier| {
                let key = named[tier as usize]?;
                Some((tier, *chain.iter().find(|area| area.key == key)?))
            })
            .collect()
    }

    fn named_tiers(chain: &[ChainArea<u32>], town: Option<u32>) -> Vec<(PlaceLayer, u32)> {
        tiers(chain, town.map(ChainTown::Area))
            .into_iter()
            .map(|(tier, area)| (tier, area.key))
            .collect()
    }

    #[test]
    fn no_finer_tier_is_larger_and_no_two_tiers_fight_for_an_area_in_any_chain() {
        every_chain(|seed, random, chain| {
            let mut named = tiers(&chain, drawn_town(random, &chain));
            let town = (named.iter())
                .find(|(tier, _)| *tier == PlaceLayer::Locality)
                .map_or(0.0, |(_, area)| area.size);
            named.retain(|(tier, area)| *tier > PlaceLayer::Region || area.size >= town);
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
    fn a_city_around_coded_boroughs_keeps_the_borough_as_the_region() {
        let chain = [
            area(1, PlaceLayer::Country, 2, 90.0),
            area(2, PlaceLayer::Place, 6, 9.0),
            area(3, PlaceLayer::Region, 8, 3.0),
            area(4, PlaceLayer::Locality, 9, 1.0),
        ];
        assert_eq!(
            named_tiers(&chain, Some(2)),
            [
                (PlaceLayer::Country, 1),
                (PlaceLayer::Region, 3),
                (PlaceLayer::Locality, 2),
                (PlaceLayer::SubLocality, 4),
            ]
        );
    }

    #[test]
    fn the_order_areas_arrive_in_never_changes_a_name() {
        every_chain(|seed, random, mut chain| {
            let town = drawn_town(random, &chain);
            let named = name_chain(chain.iter().copied(), town);
            random.shuffle(&mut chain);
            let shuffled = name_chain(chain.iter().copied(), town);
            assert_eq!(shuffled, named, "seed {seed}");
        });
    }

    #[test]
    fn an_area_inside_all_others_changes_no_tier_around_it_unless_it_can_anchor_the_chain() {
        every_chain(|seed, random, chain| {
            let inner = ChainArea {
                key: 99,
                size: -1.0,
                ..area(
                    0,
                    PlaceLayer::ALL[random.below(PlaceLayer::ALL.len())],
                    11,
                    0.0,
                )
            };
            if matches!(inner.label, PlaceLayer::Country | PlaceLayer::Region) {
                return;
            }
            let town = drawn_town(random, &chain);
            let keys = |chain: &[ChainArea<u32>]| {
                let named = tiers(chain, town).into_iter();
                named
                    .map(|(tier, area)| (tier, area.key))
                    .collect::<Vec<_>>()
            };
            let before = keys(&chain);
            let mut grown = chain.clone();
            grown.push(inner);
            let mut after = keys(&grown);
            after.retain(|(_, key)| *key != 99);
            assert_eq!(after, before, "seed {seed}: {inner:?} in {chain:?}");
        });
    }

    #[test]
    fn a_county_and_a_borough_on_one_ground_inside_a_city_take_one_tier() {
        let chain = [
            area(1, PlaceLayer::Country, 2, 90.0),
            area(2, PlaceLayer::Region, 4, 50.0),
            area(3, PlaceLayer::SubRegion, 5, 9.0),
            area(4, PlaceLayer::District, 6, 3.0),
            area(5, PlaceLayer::SubDistrict, 7, 3.0),
            area(6, PlaceLayer::Neighbourhood, 10, 1.0),
        ];
        assert_eq!(
            named_tiers(&chain, Some(3)),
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
        assert_eq!(named_tiers(&paris, Some(4)), expected);
        let mut turned = paris;
        turned.reverse();
        assert_eq!(named_tiers(&turned, Some(4)), expected);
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
        let named = named_tiers(&chain, Some(20));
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
            named_tiers(&chain, None),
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
            named_tiers(&chain, None),
            [(PlaceLayer::Country, 3), (PlaceLayer::Region, 2)]
        );
    }

    #[test]
    fn a_city_mapped_above_the_town_level_is_the_town_and_the_borough_lies_inside_it() {
        let chain = [
            area(1, PlaceLayer::Country, 2, 100.0),
            area(2, PlaceLayer::Region, 4, 90.0),
            area(3, PlaceLayer::District, 6, 30.0),
            area(4, PlaceLayer::Locality, 8, 10.0),
            area(5, PlaceLayer::Neighbourhood, 10, 1.0),
        ];
        assert_eq!(
            named_tiers(&chain, Some(3)),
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
    fn a_town_point_is_the_town_of_any_chain_and_the_areas_are_only_ordered_around_it() {
        every_chain(|seed, random, chain| {
            let point = ChainTown::Point(98, 16 + random.below(4) as u8);
            let named = name_chain(chain.iter().copied(), Some(point));
            assert_eq!(
                named[PlaceLayer::Locality as usize],
                Some(98),
                "seed {seed}"
            );
        });
    }

    #[test]
    fn an_area_goes_unnamed_only_when_no_tier_is_free_on_its_side_of_the_town() {
        every_chain(|seed, random, mut chain| {
            for (at, area) in chain.iter_mut().enumerate() {
                area.size = 100.0 - at as f64;
                area.label = area
                    .label
                    .max(PlaceLayer::SubRegion)
                    .min(PlaceLayer::SubNeighbourhood);
            }
            let town = (!chain.is_empty()).then(|| random.below(chain.len()));
            let key = town.map(|at| ChainTown::Area(chain[at].key));
            let named = name_chain(chain.iter().copied(), key);
            let unnamed = |areas: &[ChainArea<u32>], tiers: &[PlaceLayer]| {
                let is_free = tiers.iter().any(|tier| named[*tier as usize].is_none());
                let is_unnamed = |area: &ChainArea<u32>| !named.contains(&Some(area.key));
                let innermost_is_taken = tiers
                    .last()
                    .is_some_and(|tier| named[*tier as usize].is_some());
                areas.iter().any(is_unnamed) && is_free && !innermost_is_taken
            };
            let (above, inside) = PlaceLayer::ADMIN.split_at(PlaceLayer::Locality as usize);
            let split = town.unwrap_or(0);
            assert!(!unnamed(&chain[..split], above), "seed {seed}: {chain:?}");
            assert!(
                !unnamed(&chain[split..], &inside[1..]),
                "seed {seed}: {chain:?}"
            );
        });
    }

    #[test]
    fn a_village_is_the_town_before_the_usual_level_around_it() {
        let chain = [
            area(1, PlaceLayer::Region, 4, 90.0),
            area(2, PlaceLayer::Locality, 8, 10.0),
            area(3, PlaceLayer::SubLocality, 9, 5.0),
        ];
        assert_eq!(
            named_tiers(&chain, Some(3)),
            [
                (PlaceLayer::Region, 1),
                (PlaceLayer::SubRegion, 2),
                (PlaceLayer::Locality, 3),
            ]
        );
    }

    #[test]
    fn a_basis_reads_back_from_its_byte() {
        for byte in 0..=u8::MAX {
            let basis = TownBasis::from_byte(byte);
            assert_eq!(basis.is_some(), byte < TownBasis::BYTES);
            assert_eq!(basis.map(TownBasis::to_byte), basis.map(|_| byte));
        }
    }

    #[test]
    fn a_city_state_is_both_region_and_town() {
        let chain = [
            area(1, PlaceLayer::Country, 2, 100.0),
            area(2, PlaceLayer::Region, 4, 20.0),
            area(3, PlaceLayer::SubLocality, 9, 3.0),
        ];
        assert_eq!(
            named_tiers(&chain, Some(2)),
            [
                (PlaceLayer::Country, 1),
                (PlaceLayer::Region, 2),
                (PlaceLayer::Locality, 2),
                (PlaceLayer::SubLocality, 3),
            ]
        );
        let names = named_tiers(&chain, Some(2))
            .into_iter()
            .map(|(_, key)| key)
            .collect::<BTreeSet<_>>();
        assert_eq!(names.len(), 3);
    }
}
