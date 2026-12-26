use std::collections::{BTreeMap, BTreeSet, HashMap};

use rayon::prelude::*;

use crate::{
    builder::osm::{containment::Shapes, place::place_layer},
    record::{PlaceLayer, context::TierSet},
};

use super::{
    BoundaryCandidate, COUNTRY_ADMIN_LEVEL, Countries, CountryId, contains_for_level_assignment,
    conventional_admin_layer, country_codes_for,
    levels::{self, RegionRole, admin_levels},
    object_key,
};

const LOCALITY_AT: usize = PlaceLayer::Locality as usize;

type Wanted = BTreeMap<u8, Option<PlaceLayer>>;

fn anchor_level(levels: &Wanted) -> Option<u8> {
    levels
        .iter()
        .find(|(_, want)| **want == Some(PlaceLayer::Locality))
        .or_else(|| {
            levels
                .iter()
                .find(|(_, want)| want.is_none_or(|layer| layer > PlaceLayer::District))
        })
        .map(|(level, _)| *level)
}

fn folded_levels(levels: &Wanted, locality_at: usize) -> BTreeSet<u8> {
    let Some(anchor) = anchor_level(levels) else {
        return BTreeSet::new();
    };
    let above = levels.range(..anchor).count();
    levels
        .range(..anchor)
        .filter(|(_, want)| want.is_none())
        .take(above.saturating_sub(locality_at))
        .map(|(level, _)| *level)
        .collect()
}

const MIN_PLACE_TAGGED_BOUNDARIES: usize = 10;
const PLACE_TAG_AGREEMENT: f64 = 0.8;

pub(in crate::builder::osm) fn assign_tiers(
    candidates: &mut [BoundaryCandidate],
    shapes: &Shapes,
) -> Vec<String> {
    let (countries, country_ids) =
        Countries::intern(country_codes_for(candidates, candidates.par_iter(), shapes));
    let country_names = countries.lowercased();
    let first_order = first_order_subdivisions(candidates, shapes, &country_names, &country_ids);
    let groupings = areas_around(candidates, shapes, &country_ids, &first_order);
    let stray_countries = uncoded_areas_inside_countries(candidates, shapes);
    let (verdicts, unmatched) = table_layers(candidates, shapes, &country_names, &country_ids);
    let wanted = wanted_layers(candidates, &verdicts, &country_ids);
    let assigned = assigned_layers(&wanted, &country_names);
    let town_level = |country: &CountryId| {
        let mut levels = wanted.get(country)?.iter();
        let (&level, _) = levels.find(|(_, want)| **want == Some(PlaceLayer::Locality))?;
        Some(level)
    };
    for (index, candidate) in candidates.iter_mut().enumerate() {
        let Some(level) = candidate.admin_level() else {
            continue;
        };
        let country = country_ids[index];
        let is_above_the_towns = || town_level(&country).is_none_or(|town| level < town);
        let layer = if stray_countries[index] || groupings[index] || verdicts[index] == Some(None) {
            PlaceLayer::Place
        } else if first_order[index] && is_above_the_towns() {
            PlaceLayer::Region
        } else {
            assigned[&(country, level)]
        };
        candidate.boundary.layer = layer;
        candidate.boundary.label = if first_order[index] {
            PlaceLayer::Region
        } else if layer == PlaceLayer::Country && level > COUNTRY_ADMIN_LEVEL {
            PlaceLayer::Place
        } else {
            layer
        };
    }
    unmatched
}

fn wanted_layers(
    candidates: &[BoundaryCandidate],
    verdicts: &[Option<levels::Verdict>],
    country_ids: &[CountryId],
) -> BTreeMap<CountryId, Wanted> {
    let tagged = tagged_level_layers(candidates, verdicts, country_ids);
    let mut wanted: BTreeMap<CountryId, Wanted> = BTreeMap::new();
    for (index, candidate) in candidates.iter().enumerate() {
        let Some(level) = candidate.boundary.admin_level else {
            continue;
        };
        if verdicts[index] == Some(None) {
            continue;
        }
        let country = country_ids[index];
        let layer = (verdicts[index].flatten())
            .or_else(|| tagged.get(&(country, level)).copied())
            .or_else(|| conventional_admin_layer(level));
        let slot = wanted
            .entry(country)
            .or_default()
            .entry(level)
            .or_insert(layer);
        if layer.is_some() && layer < *slot {
            *slot = layer;
        }
    }
    wanted
}

fn assigned_layers(
    wanted: &BTreeMap<CountryId, Wanted>,
    country_names: &[Option<String>],
) -> BTreeMap<(CountryId, u8), PlaceLayer> {
    let mut assigned: BTreeMap<(CountryId, u8), PlaceLayer> = BTreeMap::new();
    for (country, all_levels) in wanted {
        let folded = folded_levels(all_levels, LOCALITY_AT);
        let levels = &all_levels
            .iter()
            .filter(|(level, _)| !folded.contains(level))
            .map(|(level, want)| (*level, *want))
            .collect::<BTreeMap<_, _>>();
        let anchor = anchor_level(levels);
        let anchor_index = anchor.and_then(|level| levels.keys().position(|at| *at == level));

        let mut next = 0usize;
        let mut held = TierSet::default();
        for (index, (&level, want)) in levels.iter().enumerate() {
            if let Some(layer) = want.filter(|&layer| held.contains(layer)) {
                let deeper = layer as usize + 1;
                let free = PlaceLayer::ADMIN.get(deeper).copied().filter(|&candidate| {
                    !held.contains(candidate)
                        && !levels
                            .values()
                            .skip(index + 1)
                            .any(|want| *want == Some(candidate))
                });
                let layer = free.unwrap_or(layer);
                assigned.insert((*country, level), layer);
                held.insert(layer);
                next = next.max(layer as usize + 1);
                continue;
            }
            let innermost = PlaceLayer::ADMIN.len() - 1;
            let cap = innermost.saturating_sub(levels.len() - index - 1);
            let at = if Some(index) == anchor_index {
                next.max(LOCALITY_AT.min(cap))
            } else {
                let at = match *want {
                    Some(layer) => PlaceLayer::ADMIN
                        .iter()
                        .position(|tier| *tier == layer)
                        .unwrap_or(next)
                        .max(next),
                    None => next,
                };
                let contested = levels
                    .values()
                    .skip(index + 1)
                    .filter_map(|want| *want)
                    .filter_map(|layer| PlaceLayer::ADMIN.iter().position(|tier| *tier == layer))
                    .filter(|wanted| *wanted <= at)
                    .count();
                let at = next.max(at - contested.min(at));
                let at = match anchor_index {
                    Some(anchor) if index < anchor => {
                        at.min(next.max(LOCALITY_AT.saturating_sub(anchor - index)))
                    }
                    _ => at,
                };
                if at > cap { cap.max(next) } else { at }
            }
            .min(innermost);
            let layer = PlaceLayer::ADMIN[at];
            assigned.insert((*country, level), layer);
            held.insert(layer);
            next = at + 1;
        }
        for &level in &folded {
            if let Some(layer) = levels
                .range(level..)
                .next()
                .and_then(|(inner, _)| assigned.get(&(*country, *inner)).copied())
            {
                assigned.insert((*country, level), layer);
            }
        }
        if let Some(name) = country.and_then(|id| country_names[usize::from(id)].as_deref()) {
            keep_state_region(name, *country, levels, &mut assigned);
        }
    }
    assigned
}

fn keep_state_region(
    country: &str,
    country_id: CountryId,
    levels: &Wanted,
    assigned: &mut BTreeMap<(CountryId, u8), PlaceLayer>,
) {
    let table = admin_levels();
    let Some((&state, _)) = levels.iter().find(|&(&level, want)| {
        *want == Some(PlaceLayer::Region)
            && table.region_role(country, level) == Some(RegionRole::State)
    }) else {
        return;
    };
    let mut displaced_group = false;
    for (&level, _) in levels.range(..state) {
        if let Some(layer) = assigned.get_mut(&(country_id, level))
            && *layer == PlaceLayer::Region
            && table.region_role(country, level) == Some(RegionRole::CountryRegion)
        {
            *layer = PlaceLayer::SubRegion;
            displaced_group = true;
        }
    }
    if displaced_group {
        assigned.insert((country_id, state), PlaceLayer::Region);
    }
}

fn table_layers(
    candidates: &[BoundaryCandidate],
    shapes: &Shapes,
    country_names: &[Option<String>],
    country_ids: &[CountryId],
) -> (Vec<Option<Option<PlaceLayer>>>, Vec<String>) {
    let table = admin_levels();
    let present = country_names
        .iter()
        .flatten()
        .cloned()
        .collect::<BTreeSet<_>>();
    let by_object = candidates
        .iter()
        .enumerate()
        .map(|(index, candidate)| {
            (
                (candidate.source_object_type, candidate.source_object_id),
                index,
            )
        })
        .collect::<HashMap<_, _>>();
    let verdicts = candidates
        .iter()
        .zip(country_ids)
        .map(|(candidate, country)| {
            let country = country.and_then(|id| country_names[usize::from(id)].as_deref());
            let boundary = levels::Boundary {
                object: (candidate.source_object_type, candidate.source_object_id),
                country,
                admin_level: candidate.boundary.admin_level,
                designation: candidate.boundary.designation.as_deref(),
            };
            let point = candidate.representative();
            table.verdict(boundary, |object| {
                by_object.get(&object).is_some_and(|index| {
                    contains_for_level_assignment(shapes, &candidates[*index].boundary, point)
                })
            })
        })
        .collect();
    let mut unmatched = table
        .listed_areas(&present)
        .filter(|object| !by_object.contains_key(object))
        .map(object_key)
        .collect::<Vec<_>>();
    unmatched.sort_unstable();
    unmatched.dedup();
    (verdicts, unmatched)
}

fn tagged_level_layers(
    candidates: &[BoundaryCandidate],
    verdicts: &[Option<levels::Verdict>],
    countries: &[CountryId],
) -> BTreeMap<(CountryId, u8), PlaceLayer> {
    let mut votes: BTreeMap<(CountryId, u8), BTreeMap<PlaceLayer, usize>> = BTreeMap::new();
    let listed = (candidates.iter().zip(countries).zip(verdicts))
        .filter(|(_, verdict)| **verdict != Some(None))
        .map(|(listed, _)| listed);
    for (candidate, country) in listed {
        let boundary = &candidate.boundary;
        let Some(level) = boundary
            .admin_level
            .filter(|level| *level > COUNTRY_ADMIN_LEVEL)
        else {
            continue;
        };
        let tagged = boundary.area_tags.place.as_deref().and_then(place_layer);
        if let Some(layer) = tagged.filter(|layer| *layer != PlaceLayer::Place) {
            *votes
                .entry((*country, level))
                .or_default()
                .entry(layer)
                .or_default() += 1;
        }
    }
    votes
        .into_iter()
        .filter_map(|(key, layers)| {
            let total = layers.values().sum::<usize>();
            let (layer, count) = layers.into_iter().max_by_key(|(_, count)| *count)?;
            (total >= MIN_PLACE_TAGGED_BOUNDARIES
                && count as f64 >= PLACE_TAG_AGREEMENT * total as f64)
                .then_some((key, layer))
        })
        .collect()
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
                && outer
                    .admin_level()
                    .is_some_and(|level| level > COUNTRY_ADMIN_LEVEL)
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
