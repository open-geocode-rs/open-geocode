use std::{collections::BTreeMap, path::Path};

use crate::{
    builder::progress::{BuildStage, Progress},
    error::Result,
    parse::lattice::dictionary_key,
    util::random::SplitMix64,
};

use super::super::{
    address::collect_clean_tags, boundary::town_rank, locations::degrees, pbf::for_each_block,
    tags::item,
};

const SAMPLE_CELL: i64 = 2_500_000;
const HOUSES_PER_CELL: usize = 16;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SettlementPoint {
    pub(crate) node: i64,
    pub(crate) rank: u8,
    pub(crate) name: String,
    pub(crate) item: Option<u32>,
    pub(crate) point: [f64; 2],
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SampledHouse {
    pub(crate) town: String,
    pub(crate) point: [f64; 2],
}

#[derive(Debug, Default)]
pub(crate) struct Evidence {
    pub(crate) settlements: Vec<SettlementPoint>,
    pub(crate) houses: Vec<SampledHouse>,
}

#[derive(Default)]
struct HouseSample(BTreeMap<[i64; 2], BTreeMap<(u64, i64), SampledHouse>>);

impl HouseSample {
    fn add(&mut self, node: i64, [lon, lat]: [i32; 2], town: String) {
        let cell = [
            (i64::from(lon) + 1_800_000_000).div_euclid(SAMPLE_CELL),
            (i64::from(lat) + 900_000_000).div_euclid(SAMPLE_CELL),
        ];
        let draw = SplitMix64(node.cast_unsigned()).next();
        let kept = self.0.entry(cell).or_default();
        let point = [degrees(lon), degrees(lat)];
        kept.insert((draw, node), SampledHouse { town, point });
        if kept.len() > HOUSES_PER_CELL {
            kept.pop_last();
        }
    }
}

enum Found {
    Settlement(SettlementPoint),
    House(i64, [i32; 2], String),
}

fn found<'a>(
    node: i64,
    at: [i32; 2],
    tags: impl Iterator<Item = (&'a str, &'a str)> + Clone,
) -> Vec<Found> {
    if !tags
        .clone()
        .any(|(key, _)| matches!(key, "place" | "addr:city"))
    {
        return Vec::new();
    }
    let tags = collect_clean_tags(tags);
    let key = |tag: &str| tags.get(tag).and_then(|name| dictionary_key(name));
    let settlement = || {
        Some(Found::Settlement(SettlementPoint {
            node,
            rank: town_rank(tags.get("place")?)?,
            name: key("name")?,
            item: item(&tags, "wikidata"),
            point: at.map(degrees),
        }))
    };
    let house = || {
        tags.get("addr:housenumber")?;
        Some(Found::House(node, at, key("addr:city")?))
    };
    settlement().into_iter().chain(house()).collect()
}

pub(super) fn read(input: &Path, progress: &Progress) -> Result<Evidence> {
    let mut settlements = Vec::new();
    let mut houses = HouseSample::default();
    for_each_block(
        input,
        progress,
        BuildStage::Scan,
        None,
        |_, block| {
            let mut rows = Vec::new();
            for group in block.groups() {
                for node in group.nodes() {
                    let at = [node.decimicro_lon(), node.decimicro_lat()];
                    rows.extend(found(node.id(), at, node.tags()));
                }
                for node in group.dense_nodes() {
                    let at = [node.decimicro_lon(), node.decimicro_lat()];
                    rows.extend(found(node.id(), at, node.tags()));
                }
            }
            Ok(rows)
        },
        |rows| {
            for row in rows {
                match row {
                    Found::Settlement(settlement) => settlements.push(settlement),
                    Found::House(node, at, town) => houses.add(node, at, town),
                }
            }
            Ok(())
        },
    )?;
    Ok(Evidence {
        settlements,
        houses: houses
            .0
            .into_values()
            .flat_map(BTreeMap::into_values)
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sample_is_the_same_in_any_order_and_when_it_is_sampled_again() {
        let mut random = SplitMix64(41);
        let mut houses = (1..=400)
            .map(|node| {
                let at = [0, 0].map(|_| random.below(5_000_000) as i32);
                (node, at)
            })
            .collect::<Vec<_>>();
        let sampled = |houses: &[(i64, [i32; 2])]| {
            let mut sample = HouseSample::default();
            for &(node, at) in houses {
                sample.add(node, at, "ashby".to_string());
            }
            let nodes = sample.0.values().flat_map(BTreeMap::keys);
            nodes.map(|&(_, node)| node).collect::<Vec<_>>()
        };
        let first = sampled(&houses);
        assert_eq!(first.len(), 4 * HOUSES_PER_CELL);
        random.shuffle(&mut houses);
        assert_eq!(sampled(&houses), first);
        houses.retain(|(node, _)| first.contains(node));
        assert_eq!(sampled(&houses), first);
    }

    #[test]
    fn only_settlements_and_houses_that_state_a_town_are_evidence() {
        let count = |tags: &[(&str, &str)]| found(7, [0, 0], tags.iter().copied()).len();
        assert_eq!(count(&[("place", "village"), ("name", "Ashby")]), 1);
        assert_eq!(count(&[("place", "suburb"), ("name", "Ashby")]), 0);
        assert_eq!(count(&[("place", "village")]), 0);
        let town = ("addr:city", "Ashby");
        assert_eq!(count(&[town, ("addr:housenumber", "4")]), 1);
        assert_eq!(count(&[town, ("addr:street", "Mill Lane")]), 0);
        assert_eq!(count(&[("addr:housenumber", "4")]), 0);
    }
}
