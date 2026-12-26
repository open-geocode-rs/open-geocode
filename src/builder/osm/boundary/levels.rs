use std::collections::BTreeMap;

use serde::Serialize;

use crate::record::PlaceLayer;

const CONVENTIONAL_REGION_LEVEL: u8 = 4;

const ABOVE_TOWN: [PlaceLayer; 3] = [
    PlaceLayer::SubRegion,
    PlaceLayer::District,
    PlaceLayer::SubDistrict,
];
const INSIDE_TOWN: [PlaceLayer; 3] = [
    PlaceLayer::SubLocality,
    PlaceLayer::Neighbourhood,
    PlaceLayer::SubNeighbourhood,
];

pub(super) type LevelLabels = BTreeMap<u8, Option<PlaceLayer>>;

#[derive(Debug, Clone, Default)]
pub(super) struct Level {
    pub(super) areas: u64,
    pub(super) first_order_ground: f64,
    pub(super) settled_ground: f64,
}

#[derive(Debug, Clone, Default)]
pub(super) struct CountryLevels(pub(super) BTreeMap<u8, Level>);

impl CountryLevels {
    pub(super) fn region(&self) -> Option<u8> {
        by_ground(&self.0, |level| level.first_order_ground)
            .first()
            .copied()
            .or_else(|| {
                self.0
                    .contains_key(&CONVENTIONAL_REGION_LEVEL)
                    .then_some(CONVENTIONAL_REGION_LEVEL)
            })
    }

    pub(super) fn below_the_region(&self) -> Self {
        let region = self.region();
        let mut levels = self.0.clone();
        levels.retain(|level, _| region.is_none_or(|region| *level > region));
        Self(levels)
    }

    pub(super) fn usual_towns(&self) -> Vec<u8> {
        by_ground(&self.below_the_region().0, |level| level.settled_ground)
    }

    pub(super) fn labels(&self, town: Option<u8>) -> LevelLabels {
        let below_region = self.below_the_region().0;
        let mut labels = self
            .0
            .keys()
            .map(|&level| (level, None))
            .collect::<LevelLabels>();
        labels.extend(self.region().map(|level| (level, Some(PlaceLayer::Region))));
        labels.extend(town.map(|level| (level, Some(PlaceLayer::Locality))));
        let (above, inside): (Vec<_>, Vec<_>) = below_region
            .iter()
            .map(|(&level, held)| (level, held.areas))
            .filter(|&(level, _)| Some(level) != town)
            .partition(|&(level, _)| town.is_none_or(|town| level < town));
        for (mut side, tiers) in [(above, ABOVE_TOWN), (inside, INSIDE_TOWN)] {
            while side.len() > tiers.len()
                && let Some(rarest) = (0..side.len()).rev().min_by_key(|&at| side[at].1)
            {
                side.remove(rarest);
            }
            let conventional_first = usize::from(side.len() < tiers.len());
            let named = side
                .into_iter()
                .zip(tiers.into_iter().skip(conventional_first));
            labels.extend(named.map(|((level, _), tier)| (level, Some(tier))));
        }
        labels
    }
}

fn by_ground(levels: &BTreeMap<u8, Level>, ground: impl Fn(&Level) -> f64) -> Vec<u8> {
    let mut held = levels
        .iter()
        .filter(|(_, level)| ground(level) > 0.0)
        .collect::<Vec<_>>();
    held.sort_by(|(_, left), (_, right)| ground(right).total_cmp(&ground(left)));
    held.into_iter().map(|(&level, _)| level).collect()
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub(in crate::builder::osm) struct TownRule {
    pub(in crate::builder::osm) address_level: Option<u8>,
    pub(in crate::builder::osm) houses: u64,
    houses_in_a_settlement_area: u64,
    houses_in_an_area_of_level: BTreeMap<u8, u64>,
    pub(in crate::builder::osm) usual_level: Option<u8>,
    second_usual_level: Option<u8>,
}

impl TownRule {
    pub(super) fn new(levels: &CountryLevels) -> Self {
        let mut usual = levels.usual_towns().into_iter();
        Self {
            usual_level: usual.next(),
            second_usual_level: usual.next(),
            houses_in_an_area_of_level: levels
                .below_the_region()
                .0
                .into_keys()
                .map(|level| (level, 0))
                .collect(),
            ..Self::default()
        }
    }

    pub(super) fn add_house(&mut self, names_the_town: impl Fn(Option<u8>) -> bool) {
        self.houses += 1;
        self.houses_in_a_settlement_area += u64::from(names_the_town(None));
        for (&level, houses) in &mut self.houses_in_an_area_of_level {
            *houses += u64::from(names_the_town(Some(level)));
        }
        self.address_level = self
            .houses_in_an_area_of_level
            .iter()
            .rev()
            .max_by_key(|(_, houses)| **houses)
            .filter(|(_, houses)| **houses > self.houses_in_a_settlement_area)
            .map(|(&level, _)| level);
    }

    pub(super) fn town_level(&self) -> Option<u8> {
        self.address_level.or(self.usual_level)
    }
}

#[cfg(test)]
mod tests {
    use crate::util::random::SplitMix64;

    use super::*;

    const CASES: u64 = 2_000;

    fn drawn_levels(random: &mut SplitMix64) -> CountryLevels {
        let mut levels = CountryLevels::default();
        for level in 3..=11 {
            if random.coin() {
                let mut ground = || random.below(6).saturating_sub(2) as f64;
                let (first_order_ground, settled_ground) = (ground(), ground());
                levels.0.insert(
                    level,
                    Level {
                        areas: 1 + random.below(5) as u64,
                        first_order_ground,
                        settled_ground,
                    },
                );
            }
        }
        levels
    }

    #[test]
    fn labels_deepen_strictly_with_the_level_for_any_levels() {
        for seed in 0..CASES {
            let mut random = SplitMix64(seed);
            let levels = drawn_levels(&mut random);
            let below = levels.below_the_region().0;
            let town = below.keys().nth(random.below(below.len() + 1)).copied();
            let labels = levels.labels(town);
            let named = labels.values().flatten().collect::<Vec<_>>();
            assert!(
                named.is_sorted_by(|outer, inner| outer < inner),
                "seed {seed}: {labels:?}"
            );
            assert!(labels.keys().eq(levels.0.keys()), "seed {seed}: {labels:?}");
            if let Some(town) = town {
                assert_eq!(labels[&town], Some(PlaceLayer::Locality), "seed {seed}");
            }
        }
    }

    #[test]
    fn every_level_a_town_can_take_lies_below_the_region() {
        for seed in 0..CASES {
            let mut random = SplitMix64(seed);
            let levels = drawn_levels(&mut random);
            let mut rule = TownRule::new(&levels);
            for _ in 0..random.below(4) {
                let named = random.below(12) as u8;
                rule.add_house(|level| level == Some(named));
            }
            let Some(region) = levels.region() else {
                continue;
            };
            for level in [
                rule.address_level,
                rule.usual_level,
                rule.second_usual_level,
            ] {
                assert!(level.is_none_or(|level| level > region), "seed {seed}");
            }
        }
    }

    #[test]
    fn a_level_goes_unlabelled_before_a_more_common_one_does() {
        let level = |areas| Level {
            areas,
            ..Level::default()
        };
        let levels = CountryLevels(BTreeMap::from([
            (7, level(500)),
            (8, level(174)),
            (9, level(4_517)),
            (10, level(18_376)),
            (11, level(224)),
        ]));
        let labels = levels.labels(Some(7));
        assert_eq!(labels[&8], None);
        assert_eq!(labels[&9], Some(PlaceLayer::SubLocality));
        assert_eq!(labels[&10], Some(PlaceLayer::Neighbourhood));
        assert_eq!(labels[&11], Some(PlaceLayer::SubNeighbourhood));
    }

    #[test]
    fn the_level_most_houses_name_is_learned_in_any_order_and_a_tie_keeps_the_settlements() {
        let levels = CountryLevels(BTreeMap::from(
            [6, 8, 9].map(|level| (level, Level::default())),
        ));
        let (mut learned, mut kept) = (0, 0);
        for seed in 0..CASES {
            let mut random = SplitMix64(seed);
            let mut houses = (0..random.below(12))
                .map(|_| [None, Some(6), Some(8), Some(9)].map(|by| (by, random.coin())))
                .collect::<Vec<_>>();
            let rule = |houses: &[[(Option<u8>, bool); 4]]| {
                let mut rule = TownRule::new(&levels);
                for house in houses {
                    rule.add_house(|level| house.contains(&(level, true)));
                }
                rule
            };
            let first = rule(&houses);
            let named = |by: Option<u8>| {
                let named = houses.iter().filter(|house| house.contains(&(by, true)));
                named.count()
            };
            let best = [6, 8, 9].map(|level| named(Some(level)));
            if let Some(level) = first.address_level {
                learned += 1;
                assert_eq!(named(Some(level)), best.into_iter().max().unwrap_or(0));
                assert!(named(Some(level)) > named(None), "seed {seed}");
            } else {
                kept += 1;
                assert!(best.iter().all(|&by| by <= named(None)), "seed {seed}");
            }
            random.shuffle(&mut houses);
            assert_eq!(rule(&houses), first, "seed {seed}");
            houses.push([None, Some(6), Some(8), Some(9)].map(|by| (by, false)));
            assert_eq!(rule(&houses).address_level, first.address_level);
        }
        assert!(learned > 100 && kept > 100, "{learned} {kept}");
    }
}
