use std::collections::HashMap;

use rayon::prelude::*;
use rstar::{RTree, primitives::GeomWithData, primitives::Rectangle};

use crate::{
    builder::osm::{areas::PlacePoint, containment::Shapes, spill::put_strs},
    error::Result,
    pack::LanguageNames,
    util::{
        codec::{get_string, get_u8, get_u64, put_str, put_u64},
        fold::search_key,
    },
};

use super::{
    BoundaryCandidate, COUNTRY_ADMIN_LEVEL, contains_for_level_assignment, envelope_from_rect,
    town_rank,
};

const TOWNS_INSIDE: usize = 5;
const PARTS_OF_A_TOWN: [&str; 4] = ["suburb", "borough", "quarter", "neighbourhood"];

pub(in crate::builder::osm) fn is_part_of_a_town(place: &str) -> bool {
    PARTS_OF_A_TOWN.contains(&place)
}

#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::builder::osm) struct LinkedTown {
    pub(in crate::builder::osm) rank: u8,
    pub(in crate::builder::osm) name: String,
    pub(in crate::builder::osm) alt_names: Vec<String>,
    pub(in crate::builder::osm) language_names: LanguageNames,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct TownLinks {
    pub(super) linked: Vec<LinkedTown>,
    pub(super) tagged: Option<u8>,
    pub(super) central: Option<LinkedTown>,
    pub(super) towns_inside: Vec<String>,
    pub(super) is_part_of_a_town: bool,
}

impl TownLinks {
    pub(super) fn rank(&self) -> Option<u8> {
        let linked = self.linked.iter().map(|town| town.rank);
        linked.chain(self.tagged).min()
    }

    pub(super) fn settlement(&self) -> Option<&LinkedTown> {
        self.linked.first().or(self.central.as_ref())
    }

    pub(super) fn has_one_settlement_name(&self) -> bool {
        self.settlement().is_some_and(|settlement| {
            self.linked
                .iter()
                .filter(|town| town.rank == settlement.rank)
                .all(|town| search_key(&town.name) == search_key(&settlement.name))
        })
    }

    pub(super) fn put(&self, out: &mut Vec<u8>) {
        for towns in [&self.linked[..], self.central.as_slice()] {
            put_u64(out, towns.len() as u64);
            for town in towns {
                out.push(town.rank);
                put_str(out, &town.name);
                put_strs(out, &town.alt_names);
                put_u64(out, town.language_names.len() as u64);
                for (code, name) in &town.language_names {
                    put_str(out, code);
                    put_str(out, name);
                }
            }
        }
        out.push(self.tagged.unwrap_or(0));
        put_strs(out, &self.towns_inside);
        out.push(u8::from(self.is_part_of_a_town));
    }

    pub(super) fn get(input: &mut &[u8]) -> Result<Self> {
        let strings = |input: &mut &[u8]| -> Result<Vec<String>> {
            (0..get_u64(input)?).map(|_| get_string(input)).collect()
        };
        let towns = |input: &mut &[u8]| -> Result<Vec<LinkedTown>> {
            (0..get_u64(input)?)
                .map(|_| {
                    Ok(LinkedTown {
                        rank: get_u8(input)?,
                        name: get_string(input)?,
                        alt_names: strings(input)?,
                        language_names: (0..get_u64(input)?)
                            .map(|_| Ok((get_string(input)?, get_string(input)?)))
                            .collect::<Result<_>>()?,
                    })
                })
                .collect()
        };
        Ok(Self {
            linked: towns(input)?,
            central: towns(input)?.pop(),
            tagged: Some(get_u8(input)?).filter(|rank| *rank > 0),
            towns_inside: strings(input)?,
            is_part_of_a_town: get_u8(input)? == 1,
        })
    }

    pub(super) fn heap_bytes(&self) -> usize {
        let text = |names: &[String]| {
            std::mem::size_of_val(names) + names.iter().map(String::capacity).sum::<usize>()
        };
        let towns = self.linked.iter().chain(&self.central);
        text(&self.towns_inside)
            + towns
                .map(|town| {
                    std::mem::size_of::<LinkedTown>()
                        + town.name.capacity()
                        + text(&town.alt_names)
                        + (town.language_names.iter())
                            .map(|(code, name)| {
                                std::mem::size_of::<(String, String)>()
                                    + code.capacity()
                                    + name.capacity()
                            })
                            .sum::<usize>()
                })
                .sum::<usize>()
    }
}

pub(in crate::builder::osm) fn link_towns(
    candidates: &mut [BoundaryCandidate],
    shapes: &Shapes,
    points: &[PlacePoint],
) {
    let village = town_rank("village");
    let city_or_town = town_rank("town");
    let mut labels = HashMap::<_, Vec<usize>>::new();
    let mut items = HashMap::<_, Vec<usize>>::new();
    let mut boxes = Vec::new();
    for (index, candidate) in candidates.iter_mut().enumerate() {
        if candidate
            .admin_level()
            .is_some_and(|level| level <= COUNTRY_ADMIN_LEVEL)
        {
            continue;
        }
        let place = candidate.boundary.area_tags.place.as_deref();
        candidate.boundary.links = TownLinks {
            tagged: place
                .and_then(town_rank)
                .filter(|rank| Some(*rank) <= village),
            is_part_of_a_town: place.is_some_and(is_part_of_a_town),
            ..TownLinks::default()
        };
        if let Some(node) = candidate.label {
            labels.entry(node).or_default().push(index);
        }
        if let Some(item) = candidate.boundary.wikidata {
            items.entry(item).or_default().push(index);
        }
        let bounds = envelope_from_rect(candidate.bounds());
        boxes.push(GeomWithData::new(
            Rectangle::from_corners(bounds.lower(), bounds.upper()),
            index,
        ));
    }
    let boxes = RTree::<GeomWithData<Rectangle<[f64; 2]>, usize>>::bulk_load(boxes);
    let held: &[BoundaryCandidate] = candidates;
    let found = points
        .par_iter()
        .map(|point| {
            let covers = |index: &usize| {
                contains_for_level_assignment(shapes, &held[*index].boundary, point.point)
            };
            let mut linked = labels.get(&point.node).cloned().unwrap_or_default();
            let of_the_item = point.item.and_then(|item| items.get(&item));
            linked.extend(
                of_the_item
                    .into_iter()
                    .flatten()
                    .filter(|index| covers(index)),
            );
            linked.sort_unstable();
            linked.dedup();
            let is_inside_counted = point.rank.is_some_and(|rank| Some(rank) <= city_or_town);
            let inside = boxes
                .locate_all_at_point(point.point)
                .filter(|_| is_inside_counted)
                .map(|area| area.data)
                .filter(covers)
                .collect::<Vec<_>>();
            (point, linked, inside)
        })
        .collect::<Vec<_>>();
    let mut inside = HashMap::<usize, Vec<&PlacePoint>>::new();
    for (point, linked, around) in found {
        for area in linked {
            let links = &mut candidates[area].boundary.links;
            match point.rank {
                Some(rank) => links.linked.push(point.town(rank)),
                None => links.is_part_of_a_town = true,
            }
        }
        for area in around {
            inside.entry(area).or_default().push(point);
        }
    }
    for candidate in candidates.iter_mut() {
        let linked = &mut candidate.boundary.links.linked;
        linked.sort_unstable();
        linked.dedup();
    }
    for (area, mut towns) in inside {
        let boundary = &mut candidates[area].boundary;
        let own = search_key(&boundary.name);
        towns.sort_by_cached_key(|town| {
            let key = search_key(&town.name);
            (key != own, town.rank, key, town.node)
        });
        towns.dedup_by_key(|town| search_key(&town.name));
        let most_important = towns.iter().filter_map(|town| town.rank).min();
        let mut leading = towns.iter().filter(|town| town.rank == most_important);
        boundary.links.central = match (leading.next(), leading.next(), most_important) {
            (Some(town), None, Some(rank)) => Some(town.town(rank)),
            _ => None,
        };
        boundary.links.towns_inside = towns
            .iter()
            .take(TOWNS_INSIDE)
            .map(|town| town.name.clone())
            .collect();
    }
}
