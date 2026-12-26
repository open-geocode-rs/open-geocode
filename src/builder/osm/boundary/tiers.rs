use std::collections::{BTreeMap, HashMap};

use rayon::prelude::*;
use rstar::{RTree, primitives::GeomWithData, primitives::Rectangle};

use crate::{
    builder::osm::{
        areas::{Evidence, SampledHouse, SettlementPoint},
        containment::Shapes,
    },
    parse::lattice::dictionary_key,
    record::{
        PlaceLayer,
        chain::{TownClaim, name_chain},
    },
};

use super::{
    BoundaryCandidate, COUNTRY_ADMIN_LEVEL, Countries, CountryId, contains_for_level_assignment,
    country_codes_for, envelope_from_rect,
    levels::{CountryLevels, TownRule},
    town_rank,
};

pub(in crate::builder::osm) fn assign_tiers(
    candidates: &mut [BoundaryCandidate],
    shapes: &Shapes,
    evidence: &Evidence,
) -> BTreeMap<String, TownRule> {
    let (countries, country_ids) =
        Countries::intern(country_codes_for(candidates, candidates.par_iter(), shapes));
    let country_names = countries.lowercased();
    let first_order = first_order_subdivisions(candidates, shapes, &country_names, &country_ids);
    let groupings = areas_around(candidates, shapes, &country_ids, &first_order);
    let stray_countries = uncoded_areas_inside_countries(candidates, shapes);

    let level_below_the_country = |candidate: &BoundaryCandidate| {
        candidate
            .admin_level()
            .filter(|level| *level > COUNTRY_ADMIN_LEVEL)
    };
    let mut levels = BTreeMap::<CountryId, CountryLevels>::new();
    for (index, candidate) in candidates.iter().enumerate() {
        let Some(level) = level_below_the_country(candidate) else {
            continue;
        };
        let held = levels
            .entry(country_ids[index])
            .or_default()
            .0
            .entry(level)
            .or_default();
        let ground = candidate.boundary.area;
        held.areas += 1;
        held.first_order_ground += if first_order[index] { ground } else { 0.0 };
    }
    let regions = candidates
        .iter()
        .enumerate()
        .map(|(index, candidate)| {
            let level = level_below_the_country(candidate);
            let country = levels.get(&country_ids[index]);
            let region_level = country.and_then(CountryLevels::region);
            first_order[index] || level.is_some() && level == region_level
        })
        .collect::<Vec<_>>();
    settle(candidates, shapes, &regions, &evidence.settlements);
    for (index, candidate) in candidates.iter().enumerate() {
        if let Some(level) = level_below_the_country(candidate)
            && candidate.boundary.town_rank().is_some()
            && let Some(held) = levels
                .get_mut(&country_ids[index])
                .and_then(|country| country.0.get_mut(&level))
        {
            held.settled_ground += candidate.boundary.area;
        }
    }
    let mut rules = levels
        .iter()
        .map(|(&country, levels)| (country, TownRule::new(levels)))
        .collect::<BTreeMap<_, _>>();

    let label = |candidates: &mut [BoundaryCandidate], rules: &BTreeMap<_, TownRule>| {
        let labels = levels
            .iter()
            .map(|(country, levels)| (country, levels.labels(rules[country].town_level())))
            .collect::<BTreeMap<_, _>>();
        for (index, candidate) in candidates.iter_mut().enumerate() {
            let country = country_ids[index];
            if let Some(level) = candidate.admin_level() {
                let label = if level <= COUNTRY_ADMIN_LEVEL {
                    (!stray_countries[index]).then_some(PlaceLayer::Country)
                } else if first_order[index] {
                    Some(PlaceLayer::Region)
                } else if groupings[index] {
                    None
                } else {
                    labels[&country][&level]
                };
                let label = label.unwrap_or(PlaceLayer::Place);
                candidate.boundary.label = label;
                candidate.boundary.layer = label;
            }
            candidate.boundary.claim = claim(candidate, rules.get(&country));
        }
    };
    label(candidates, &rules);
    learn(
        candidates,
        shapes,
        &country_ids,
        &evidence.houses,
        &mut rules,
    );
    label(candidates, &rules);
    rules
        .into_iter()
        .filter_map(|(country, rule)| Some((countries.codes[usize::from(country?)].clone(), rule)))
        .collect()
}

fn claim(candidate: &BoundaryCandidate, rule: Option<&TownRule>) -> Option<TownClaim> {
    let boundary = &candidate.boundary;
    let level = boundary.admin_level;
    if boundary.label == PlaceLayer::Country {
        return None;
    }
    let is_at = |town: Option<u8>| town.is_some() && town == level;
    if rule.is_some_and(|rule| is_at(rule.address_level)) {
        return Some(TownClaim::AddressLevel);
    }
    boundary.town_rank().map(TownClaim::Settlement).or_else(|| {
        rule.is_some_and(|rule| is_at(rule.usual_level))
            .then_some(TownClaim::UsualLevel)
    })
}

fn settle(
    candidates: &mut [BoundaryCandidate],
    shapes: &Shapes,
    regions: &[bool],
    points: &[SettlementPoint],
) {
    let hamlet = town_rank("hamlet");
    let mut labels = HashMap::<_, Vec<usize>>::new();
    let mut items = HashMap::<_, Vec<usize>>::new();
    let mut names = HashMap::<_, Vec<usize>>::new();
    for (index, candidate) in candidates.iter().enumerate() {
        if candidate
            .admin_level()
            .is_some_and(|level| level <= COUNTRY_ADMIN_LEVEL)
        {
            continue;
        }
        if let Some(node) = candidate.label {
            labels.entry(node).or_default().push(index);
        }
        if let Some(item) = candidate.boundary.wikidata {
            items.entry(item).or_default().push(index);
        }
        if let Some(name) = dictionary_key(&candidate.boundary.name) {
            names.entry(name).or_default().push(index);
        }
    }
    let held: &[BoundaryCandidate] = candidates;
    let covers =
        |index: usize, point| contains_for_level_assignment(shapes, &held[index].boundary, point);
    let smallest = |areas: Option<&Vec<usize>>, is_linked: &dyn Fn(usize) -> bool| {
        areas
            .into_iter()
            .flatten()
            .copied()
            .filter(|&index| is_linked(index))
            .min_by(|&left, &right| {
                let ground = |index: usize| held[index].boundary.area;
                ground(left)
                    .total_cmp(&ground(right))
                    .then_with(|| held[left].atom_source().cmp(&held[right].atom_source()))
            })
    };
    let links = points
        .par_iter()
        .filter_map(|place| {
            let is_around = |index| covers(index, place.point);
            let area = smallest(labels.get(&place.node), &|_| true)
                .or_else(|| {
                    let item = place.item?;
                    smallest(items.get(&item), &is_around)
                })
                .or_else(|| {
                    let is_hamlet = Some(place.rank) == hamlet;
                    smallest(names.get(&place.name), &|index| {
                        !(is_hamlet && regions[index]) && is_around(index)
                    })
                })?;
            Some((area, place.rank))
        })
        .collect::<Vec<_>>();
    for (area, rank) in links {
        let town = &mut candidates[area].boundary.town;
        *town = Some(town.map_or(rank, |held| held.min(rank)));
    }
}

fn learn(
    candidates: &[BoundaryCandidate],
    shapes: &Shapes,
    country_ids: &[CountryId],
    houses: &[SampledHouse],
    rules: &mut BTreeMap<CountryId, TownRule>,
) {
    let boxes = candidates
        .iter()
        .enumerate()
        .filter(|(_, candidate)| candidate.layer() != PlaceLayer::Country)
        .map(|(index, candidate)| {
            let bounds = envelope_from_rect(candidate.bounds());
            GeomWithData::new(
                Rectangle::from_corners(bounds.lower(), bounds.upper()),
                index,
            )
        })
        .collect();
    let boxes = RTree::<GeomWithData<Rectangle<[f64; 2]>, usize>>::bulk_load(boxes);
    let named = houses
        .par_iter()
        .filter_map(|house| {
            let mut around = boxes
                .locate_all_at_point(house.point)
                .map(|area| area.data)
                .filter(|&index| {
                    contains_for_level_assignment(shapes, &candidates[index].boundary, house.point)
                })
                .collect::<Vec<_>>();
            around.sort_unstable();
            let towns = around
                .iter()
                .map(|&index| &candidates[index])
                .filter(|area| {
                    dictionary_key(&area.boundary.name).as_deref() == Some(house.town.as_str())
                })
                .map(|area| area.chain_area().key)
                .collect::<Vec<_>>();
            if towns.is_empty() {
                return None;
            }
            let country = around
                .iter()
                .filter(|&&index| candidates[index].is_administrative())
                .min_by(|&&left, &&right| {
                    let ground = |index: usize| candidates[index].boundary.area;
                    ground(left).total_cmp(&ground(right))
                })
                .map(|&index| country_ids[index])?;
            let names_the_town = |level: Option<u8>| {
                let areas = around.iter().map(|&index| {
                    let mut area = candidates[index].chain_area();
                    if level.is_some() && area.admin_level == level {
                        area.town = Some(TownClaim::AddressLevel);
                    }
                    area
                });
                name_chain(areas)[PlaceLayer::Locality as usize]
                    .is_some_and(|town| towns.contains(&town))
            };
            let by_level = around
                .iter()
                .filter_map(|&index| candidates[index].admin_level())
                .map(|level| (level, names_the_town(Some(level))))
                .collect::<BTreeMap<_, _>>();
            Some((country, names_the_town(None), by_level))
        })
        .collect::<Vec<_>>();
    for (country, by_settlement, by_level) in named {
        if let Some(rule) = rules.get_mut(&country) {
            rule.add_house(|level| {
                let by_area = level.and_then(|level| by_level.get(&level));
                by_area.copied().unwrap_or(by_settlement)
            });
        }
    }
}

fn uncoded_areas_inside_countries(candidates: &[BoundaryCandidate], shapes: &Shapes) -> Vec<bool> {
    let (coded, uncoded): (Vec<_>, Vec<_>) = candidates
        .iter()
        .enumerate()
        .filter(|(_, candidate)| {
            candidate
                .boundary
                .admin_level
                .is_some_and(|level| level <= COUNTRY_ADMIN_LEVEL)
        })
        .partition(|(_, candidate)| candidate.boundary.inferred_country_code.is_some());
    let mut inside = vec![false; candidates.len()];
    for (index, candidate) in uncoded {
        inside[index] = coded.iter().any(|(_, country)| {
            contains_for_level_assignment(shapes, &country.boundary, candidate.representative())
        });
    }
    inside
}

fn first_order_subdivisions(
    candidates: &[BoundaryCandidate],
    shapes: &Shapes,
    country_names: &[Option<String>],
    country_ids: &[CountryId],
) -> Vec<bool> {
    let mut coded = BTreeMap::<u16, Vec<usize>>::new();
    for (index, country) in country_ids.iter().enumerate() {
        let candidate = &candidates[index];
        if let Some(country) = country
            && candidate
                .admin_level()
                .is_some_and(|level| level > COUNTRY_ADMIN_LEVEL)
            && let Some(name) = country_names[usize::from(*country)].as_deref()
            && candidate
                .subdivision_code()
                .and_then(|code| code.split_once('-'))
                .is_some_and(|(prefix, _)| prefix.eq_ignore_ascii_case(name))
        {
            coded.entry(*country).or_default().push(index);
        }
    }
    let mut first_order = vec![false; candidates.len()];
    for areas in coded.into_values() {
        for &inner in &areas {
            first_order[inner] = !areas
                .iter()
                .any(|&outer| lies_around(&candidates[outer], &candidates[inner], shapes));
        }
    }
    first_order
}

fn areas_around(
    candidates: &[BoundaryCandidate],
    shapes: &Shapes,
    country_ids: &[CountryId],
    inner: &[bool],
) -> Vec<bool> {
    let mut by_country = BTreeMap::<CountryId, Vec<&BoundaryCandidate>>::new();
    for ((candidate, &country), _) in candidates
        .iter()
        .zip(country_ids)
        .zip(inner)
        .filter(|(_, inner)| **inner)
    {
        by_country.entry(country).or_default().push(candidate);
    }
    candidates
        .par_iter()
        .zip(country_ids)
        .zip(inner)
        .map(|((outer, country), is_inner)| {
            !is_inner
                && by_country
                    .get(country)
                    .into_iter()
                    .flatten()
                    .any(|inner| lies_around(outer, inner, shapes))
        })
        .collect()
}

fn lies_around(outer: &BoundaryCandidate, inner: &BoundaryCandidate, shapes: &Shapes) -> bool {
    let larger = (inner.boundary.area)
        .total_cmp(&outer.boundary.area)
        .then_with(|| outer.admin_level().cmp(&inner.admin_level()))
        .is_lt();
    larger && contains_for_level_assignment(shapes, &outer.boundary, inner.representative())
}
