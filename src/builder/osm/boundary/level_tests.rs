use crate::{record::context::TierSet, test_support::TempDir};

use super::{levels::admin_levels, region_tests::drawn, *};

fn layers_for_levels(levels: &[u8]) -> BTreeMap<u8, PlaceLayer> {
    layers_for_levels_in(None, levels)
}

fn layers_for_levels_in(country: Option<&str>, levels: &[u8]) -> BTreeMap<u8, PlaceLayer> {
    let levels = levels
        .iter()
        .map(|level| (*level, None, 1))
        .collect::<Vec<_>>();
    layers_for_tagged_levels_in(country, &levels)
}

fn layers_for_tagged_levels(levels: &[(u8, Option<&str>, usize)]) -> BTreeMap<u8, PlaceLayer> {
    layers_for_tagged_levels_in(None, levels)
}

fn layers_for_tagged_levels_in(
    country: Option<&str>,
    levels: &[(u8, Option<&str>, usize)],
) -> BTreeMap<u8, PlaceLayer> {
    let dir = TempDir::new("level-tiers");
    let scratch = Scratch::create(dir.join("scratch")).expect("scratch");
    let mut shapes = ShapeWriter::create(&scratch, SHAPES_LABEL).expect("shape file");
    let levels = levels
        .iter()
        .flat_map(|(level, place, count)| std::iter::repeat_n((*level, *place), *count));
    let mut candidates = levels
        .enumerate()
        .map(|(at, (level, place))| {
            let side = 10.0 / (at + 1) as f64;
            let area = drawn(at as i64 + 1, level, false, [-side, -side, 2.0 * side]);
            let mut candidate = area.candidate(&mut shapes);
            candidate.boundary.area_tags.place = place.map(str::to_string);
            candidate.boundary.inferred_country_code = country
                .map(str::to_ascii_uppercase)
                .or_else(|| (level <= COUNTRY_ADMIN_LEVEL).then(|| "AU".to_string()));
            candidate
        })
        .collect::<Vec<_>>();
    assign_tiers(&mut candidates, &shapes.finish().expect("shapes"));
    candidates
        .iter()
        .filter_map(|candidate| Some((candidate.admin_level()?, candidate.layer())))
        .collect()
}

#[test]
fn an_off_convention_level_fills_the_layer_its_country_leaves_empty() {
    let layers = layers_for_levels(&[2, 4, 6, 9]);
    assert_eq!(layers[&9], PlaceLayer::Locality, "level 9 fills locality");
    assert_eq!(layers[&4], PlaceLayer::Region, "conventional levels keep");
    assert_eq!(layers[&6], PlaceLayer::District);
}

#[test]
fn two_spare_levels_take_two_layers() {
    let layers = layers_for_levels(&[2, 4, 7, 9]);
    assert_eq!(layers[&4], PlaceLayer::Region);
    assert_eq!(layers[&7], PlaceLayer::Locality, "7 takes the first free");
    assert_eq!(layers[&9], PlaceLayer::Neighbourhood, "9 takes the next");
    assert_ne!(layers[&7], layers[&9], "two levels, two layers");
}

#[test]
fn an_off_convention_level_never_displaces_a_conventional_one() {
    let layers = layers_for_levels(&[2, 4, 8, 9, 10]);
    assert_eq!(layers[&8], PlaceLayer::Locality, "8 keeps locality");
    assert_eq!(layers[&10], PlaceLayer::Neighbourhood, "10 keeps its layer");
    assert_ne!(layers[&9], PlaceLayer::Locality, "9 cannot take locality");
}

#[test]
fn a_conventional_hierarchy_is_left_alone() {
    let layers = layers_for_levels(&[2, 4, 6, 8, 10]);
    assert_eq!(layers[&2], PlaceLayer::Country);
    assert_eq!(layers[&4], PlaceLayer::Region);
    assert_eq!(layers[&6], PlaceLayer::District);
    assert_eq!(layers[&8], PlaceLayer::Locality);
    assert_eq!(layers[&10], PlaceLayer::Neighbourhood);
}

#[test]
fn strictly_increasing_declared_layers_keep_their_slots() {
    use PlaceLayer::*;

    assert_eq!(
        layers_for_levels_in(Some("nl"), &[2, 4, 6, 8, 9]),
        BTreeMap::from([
            (2, Country),
            (4, Region),
            (6, District),
            (8, Locality),
            (9, Neighbourhood),
        ])
    );
}

#[test]
fn a_level_whose_place_tags_agree_takes_their_layer() {
    let layers = layers_for_tagged_levels(&[
        (2, None, 1),
        (4, Some("state"), 47),
        (6, None, 300),
        (7, Some("city"), 20),
        (7, None, 100),
        (8, Some("suburb"), 10),
        (8, None, 100),
        (10, None, 100),
    ]);
    assert_eq!(layers[&4], PlaceLayer::Region);
    assert_eq!(layers[&6], PlaceLayer::District);
    assert_eq!(layers[&7], PlaceLayer::Locality, "tagged cities");
    assert_eq!(layers[&8], PlaceLayer::SubLocality, "tagged wards");
    assert_eq!(layers[&10], PlaceLayer::Neighbourhood);
    assert_ne!(layers[&8], layers[&10], "one tier each");
}

#[test]
fn scarce_or_split_place_tags_leave_a_level_to_its_number() {
    let layers = layers_for_tagged_levels(&[
        (2, None, 1),
        (4, None, 1),
        (8, Some("suburb"), 9),
        (10, Some("city"), 10),
        (10, Some("suburb"), 10),
    ]);
    assert_eq!(layers[&8], PlaceLayer::Locality, "nine tags are too few");
    assert_eq!(layers[&10], PlaceLayer::Neighbourhood, "split tags");
}

#[test]
fn every_country_in_the_table_fills_locality() {
    let mut empty = Vec::new();
    for (country, levels) in admin_levels().levels_by_country() {
        if levels.len() < 2 || !admin_levels().names_a_locality(&country) {
            continue;
        }
        let layers = layers_for_levels_in(Some(&country), &levels);
        if !layers.values().any(|layer| *layer == PlaceLayer::Locality) {
            empty.push(format!("{country} {levels:?} -> {layers:?}"));
        }
    }
    assert!(
        empty.is_empty(),
        "{} of the table's countries fill no locality:\n  {}",
        empty.len(),
        empty.join("\n  ")
    );
}

#[test]
fn every_country_fills_locality_without_a_country_boundary() {
    let mut empty = Vec::new();
    for (country, levels) in admin_levels().levels_by_country() {
        let levels = levels
            .into_iter()
            .filter(|level| *level > COUNTRY_ADMIN_LEVEL)
            .collect::<Vec<_>>();
        if levels.len() < 2 || !admin_levels().names_a_locality(&country) {
            continue;
        }
        let layers = layers_for_levels_in(Some(&country), &levels);
        if !layers.values().any(|layer| *layer == PlaceLayer::Locality) {
            empty.push(format!("{country} {levels:?} -> {layers:?}"));
        }
    }
    assert!(
        empty.is_empty(),
        "{} countries fill no locality without a country boundary:\n  {}",
        empty.len(),
        empty.join("\n  ")
    );
}

#[test]
fn a_deep_country_keeps_every_level() {
    let layers = layers_for_levels_in(Some("de"), &[2, 4, 5, 6, 7, 8, 9, 10, 11]);
    assert_eq!(layers.len(), 9, "nine levels");
    let tiers = layers.values().collect::<BTreeSet<_>>();
    assert_eq!(tiers.len(), 9, "nine tiers, nothing dropped: {layers:?}");
    assert_eq!(layers[&8], PlaceLayer::Locality, "the city stays the city");
    assert_eq!(layers[&2], PlaceLayer::Country);
    assert_eq!(layers[&4], PlaceLayer::Region);
}

#[test]
fn a_country_with_unnamed_outer_levels_keeps_its_town_the_locality() {
    use PlaceLayer::*;

    assert_eq!(
        layers_for_levels_in(Some("fr"), &[2, 3, 4, 5, 6, 7, 8, 9, 10]),
        BTreeMap::from([
            (2, Country),
            (3, Region),
            (4, Region),
            (5, SubRegion),
            (6, District),
            (7, SubDistrict),
            (8, Locality),
            (9, SubLocality),
            (10, Neighbourhood),
        ])
    );
}

#[test]
fn a_country_deeper_than_the_tiers_ends_on_the_innermost() {
    let levels = [2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
    let layers = layers_for_levels_in(Some("ca"), &levels);
    assert_eq!(layers.len(), levels.len(), "every level keeps a tier");
    assert_eq!(layers[&2], PlaceLayer::Country);
    assert_eq!(
        (layers[&3], layers[&4]),
        (PlaceLayer::Region, PlaceLayer::Region)
    );
    assert_eq!(layers[&8], PlaceLayer::Locality);
    let innermost = *PlaceLayer::ADMIN.last().expect("tiers");
    assert_eq!(
        (layers[&10], layers[&11]),
        (PlaceLayer::Neighbourhood, innermost)
    );
    let tiers = levels.iter().map(|level| layers[level]).collect::<Vec<_>>();
    assert!(
        tiers.windows(2).all(|pair| pair[0] <= pair[1]),
        "never back up: {tiers:?}"
    );
}

#[test]
fn every_country_keeps_its_levels_and_shares_only_reserved_tiers() {
    let mut invalid = Vec::new();
    for (country, levels) in admin_levels().levels_by_country() {
        let layers = layers_for_levels_in(Some(&country), &levels);
        if !layers.keys().copied().eq(levels.iter().copied()) {
            invalid.push(format!("{country} drops a level: {levels:?} -> {layers:?}"));
        }
        let mut occupied = TierSet::default();
        for (&level, &layer) in &layers {
            if occupied.contains(layer)
                && let Some(next) = PlaceLayer::ADMIN
                    .windows(2)
                    .find(|tiers| tiers[0] == layer)
                    .map(|tiers| tiers[1])
            {
                let reserved = levels.iter().any(|&deeper| {
                    deeper > level
                        && admin_levels().verdict(
                            levels::Boundary {
                                object: (ObjectType::Relation, 0),
                                country: Some(&country),
                                admin_level: Some(deeper),
                                designation: None,
                            },
                            |_| false,
                        ) == Some(Some(next))
                });
                if !occupied.contains(next) && !reserved {
                    invalid.push(format!(
                        "{country} level {level} shares {layer:?} with {next:?} free: {layers:?}"
                    ));
                }
            }
            occupied.insert(layer);
        }
    }
    assert!(invalid.is_empty(), "{}", invalid.join("\n"));
}

#[test]
fn an_area_the_table_leaves_out_moves_no_level_of_its_country() {
    const LEFT_OUT: i64 = 132_812;
    let layers = |with_the_area: bool| {
        let dir = TempDir::new("left-out");
        let scratch = Scratch::create(dir.join("scratch")).expect("scratch");
        let mut shapes = ShapeWriter::create(&scratch, SHAPES_LABEL).expect("shape file");
        let areas = [(1, 2), (LEFT_OUT, 3), (2, 4), (3, 6), (4, 8)];
        let mut candidates = areas
            .into_iter()
            .filter(|&(id, _)| with_the_area || id != LEFT_OUT)
            .map(|(id, level)| {
                let side = 10.0 / f64::from(level);
                let area = drawn(id, level, false, [-side, -side, 2.0 * side]);
                let mut candidate = area.candidate(&mut shapes);
                candidate.boundary.inferred_country_code = Some("US".to_string());
                candidate
            })
            .collect::<Vec<_>>();
        assign_tiers(&mut candidates, &shapes.finish().expect("shapes"));
        candidates
            .iter()
            .map(|candidate| (candidate.source_object_id, candidate.layer()))
            .collect::<BTreeMap<_, _>>()
    };
    let mut with_it = layers(true);
    assert_eq!(with_it.remove(&LEFT_OUT), Some(PlaceLayer::Place));
    assert_eq!(with_it, layers(false));
    assert_eq!(with_it[&2], PlaceLayer::Region);
}
