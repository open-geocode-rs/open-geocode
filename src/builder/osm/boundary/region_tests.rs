use std::ops::RangeInclusive;

use crate::test_support::TempDir;

use super::{
    super::{
        areas::pack_tests::load_fixture,
        test_pbf::{TestElement, node, relation, way},
    },
    *,
};

const HIERARCHIES: u64 = 300;
const DEEPEST_LEVEL: u8 = 11;
const COUNTRY_SIDE: f64 = 16.0;

#[derive(Clone, Debug)]
struct DrawnArea {
    id: i64,
    level: u8,
    coded: bool,
    west: f64,
    south: f64,
    side: f64,
}

impl DrawnArea {
    fn holds(&self, other: &Self) -> bool {
        self.level < other.level
            && self.west <= other.west
            && self.south <= other.south
            && self.west + self.side >= other.west + other.side
            && self.south + self.side >= other.south + other.side
    }
}

#[derive(Clone, Debug)]
struct Hierarchy {
    country: String,
    areas: Vec<DrawnArea>,
}

struct Numbers(u64);

impl Numbers {
    fn below(&mut self, limit: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) as usize % limit
    }

    fn within(&mut self, range: RangeInclusive<u8>) -> u8 {
        range.start() + self.below(usize::from(range.end() - range.start()) + 1) as u8
    }
}

impl Hierarchy {
    fn generate(seed: u64, countries: &[String]) -> Self {
        let mut numbers = Numbers(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let country = countries[numbers.below(countries.len())].clone();
        let mut areas = vec![DrawnArea {
            id: 1,
            level: COUNTRY_ADMIN_LEVEL,
            coded: false,
            west: 0.0,
            south: 0.0,
            side: COUNTRY_SIDE,
        }];
        let mut at = 0;
        while at < areas.len() {
            let outer = areas[at].clone();
            let quarter = outer.side / 2.0;
            for corner in 0..4_u8 {
                let present = at == 0 || numbers.below(3) == 0;
                if outer.level == DEEPEST_LEVEL || !present {
                    continue;
                }
                areas.push(DrawnArea {
                    id: areas.len() as i64 + 1,
                    level: numbers.within(outer.level + 1..=DEEPEST_LEVEL.min(outer.level + 4)),
                    coded: numbers.below(2) == 0,
                    west: outer.west + f64::from(corner % 2) * quarter,
                    south: outer.south + f64::from(corner / 2) * quarter,
                    side: quarter * 0.9,
                });
            }
            at += 1;
        }
        Self { country, areas }
    }

    fn assign(&self) -> BTreeMap<i64, BoundaryCandidate> {
        let dir = TempDir::new("region-tiers");
        let scratch = Scratch::create(dir.join("scratch")).expect("scratch");
        let mut shapes = ShapeWriter::create(&scratch, SHAPES_LABEL).expect("shape file");
        let mut candidates = self
            .areas
            .iter()
            .map(|area| self.candidate(area, &mut shapes))
            .collect::<Vec<_>>();
        assign_layers_by_containment(&mut candidates, &shapes.finish().expect("shapes"));
        assert_eq!(candidates.len(), self.areas.len(), "{self:?}");
        candidates
            .into_iter()
            .map(|candidate| (candidate.source_object_id, candidate))
            .collect()
    }

    fn candidate(&self, area: &DrawnArea, shapes: &mut ShapeWriter) -> BoundaryCandidate {
        let bounds = Rect::new(
            (area.west, area.south),
            (area.west + area.side, area.south + area.side),
        );
        let geometry = MultiPolygon::new(vec![bounds.to_polygon()]);
        let mut block = Vec::new();
        encode_shape(&geometry, &mut block).expect("encode outline");
        let center = representative_point(&geometry).expect("center");
        let code = self.country.to_ascii_uppercase();
        BoundaryCandidate {
            source_object_type: ObjectType::Relation,
            source_object_id: area.id,
            label: None,
            boundary: BuiltBoundary {
                layer: provisional_admin_layer(area.level).expect("layer"),
                admin_level: Some(area.level),
                place_type: None,
                name: format!("area {}", area.id),
                alt_names: Vec::new(),
                language_names: Vec::new(),
                prominence: Prominence::default(),
                wikidata: None,
                place_layer: None,
                designation: None,
                subdivision_code: area.coded.then(|| format!("{code}-{}", area.id)),
                inferred_country_code: Some(code),
                area_tags: AreaTags::default(),
                plate_code: None,
                default_language: None,
                shape: shapes.write(&block).expect("shape"),
                bounds,
                extent: Extent::from_sides([0; 4]),
                area: geometry.unsigned_area(),
                representative_point: center,
                interior_point: Some(center),
                rings_closed: true,
                settled: false,
                town: None,
                point_names: Vec::new(),
            },
        }
    }

    fn outermost_coded(&self) -> Vec<&DrawnArea> {
        let coded = || self.areas.iter().filter(|area| area.coded);
        coded()
            .filter(|area| !coded().any(|outer| outer.holds(area)))
            .collect()
    }

    fn named_areas(
        &self,
        assigned: &BTreeMap<i64, BoundaryCandidate>,
        point: &DrawnArea,
    ) -> Vec<(PlaceLayer, DrawnArea)> {
        let accepted = self
            .areas
            .iter()
            .filter(|area| area.id == point.id || area.holds(point))
            .map(|area| {
                let boundary = &assigned[&area.id].boundary;
                AcceptedBoundary {
                    record_id: area.id as RowIndex,
                    layer: boundary.layer,
                    tiers: boundary_tiers(boundary),
                    name: boundary.name.clone(),
                    admin_level: boundary.admin_level,
                    inferred_country_record_id: None,
                    source_object_type: ObjectType::Relation,
                    source_object_id: area.id,
                    area: boundary.area,
                    interior_point: boundary.interior_point,
                    town: None,
                    bounds: boundary.bounds,
                }
            })
            .collect::<Vec<_>>();
        let ranked = accepted
            .iter()
            .filter(|boundary| !boundary.tiers.is_empty())
            .collect::<Vec<_>>();
        let (best, _) = best_of_each_tier(&ranked, &SourceContext::default());
        let tuple = tiered(&best);
        PlaceLayer::ALL
            .into_iter()
            .filter_map(|tier| {
                let id = tuple.get(tier)? as i64;
                let area = self.areas.iter().find(|area| area.id == id)?;
                Some((tier, area.clone()))
            })
            .collect()
    }
}

fn tiers(assigned: &BTreeMap<i64, BoundaryCandidate>) -> BTreeMap<i64, PlaceLayer> {
    assigned
        .iter()
        .map(|(&id, candidate)| (id, candidate.layer()))
        .collect()
}

fn countries_without_declared_groupings() -> Vec<String> {
    let table = admin_levels();
    let declares = |country: &str, level: u8| {
        wanted_layer(country, level) == Some(PlaceLayer::Country)
            || table.region_role(country, level) == Some(RegionRole::CountryRegion)
    };
    table
        .levels_by_country()
        .into_keys()
        .filter(|country| {
            !(COUNTRY_ADMIN_LEVEL + 1..=DEEPEST_LEVEL).any(|level| declares(country, level))
        })
        .chain(["zz".to_string()])
        .collect()
}

fn every_hierarchy(countries: &[String], check: impl Fn(&Hierarchy) + Sync) {
    (0..HIERARCHIES)
        .into_par_iter()
        .for_each(|seed| check(&Hierarchy::generate(seed, countries)));
}

fn wanted_layer(country: &str, level: u8) -> Option<PlaceLayer> {
    let boundary = admin_levels::Boundary {
        object: (ObjectType::Relation, 0),
        country: Some(country),
        admin_level: Some(level),
        designation: None,
    };
    let named = admin_levels().verdict(boundary, |_| false).flatten();
    named.or_else(|| conventional_admin_layer(level))
}

fn is_town_level(country: &str, level: u8) -> bool {
    wanted_layer(country, level) == Some(PlaceLayer::Locality)
}

fn first_order_subdivisions(hierarchy: &Hierarchy) -> Vec<&DrawnArea> {
    let town = hierarchy
        .areas
        .iter()
        .map(|area| area.level)
        .filter(|&level| is_town_level(&hierarchy.country, level))
        .min()
        .unwrap_or(u8::MAX);
    hierarchy
        .outermost_coded()
        .into_iter()
        .filter(|area| area.level < town)
        .collect()
}

#[test]
fn an_outermost_iso_subdivision_above_the_towns_is_the_region_in_every_hierarchy() {
    every_hierarchy(&countries_without_declared_groupings(), |hierarchy| {
        let assigned = hierarchy.assign();
        for area in first_order_subdivisions(hierarchy) {
            assert_eq!(
                assigned[&area.id].layer(),
                PlaceLayer::Region,
                "{area:?} in {hierarchy:?}"
            );
            let named = hierarchy.named_areas(&assigned, area);
            assert!(
                named
                    .iter()
                    .any(|(tier, held)| *tier == PlaceLayer::Region && held.id == area.id),
                "{area:?} is not its own region in {hierarchy:?}"
            );
        }
    });
}

#[test]
fn a_region_contains_every_lower_tier_and_the_country_contains_it_in_every_hierarchy() {
    every_hierarchy(&countries_without_declared_groupings(), |hierarchy| {
        let assigned = hierarchy.assign();
        for region in first_order_subdivisions(hierarchy) {
            for point in hierarchy.areas.iter().filter(|area| region.holds(area)) {
                let named = hierarchy.named_areas(&assigned, point);
                assert!(
                    named.iter().all(|(tier, area)| match tier {
                        PlaceLayer::Country => area.holds(region),
                        PlaceLayer::Region => area.id == region.id,
                        _ => region.holds(area),
                    }),
                    "{named:?} around {point:?} in {hierarchy:?}"
                );
            }
        }
    });
}

#[test]
fn a_higher_tier_contains_every_lower_tier_under_the_level_conventions() {
    every_hierarchy(&["zz".to_string()], |hierarchy| {
        let assigned = hierarchy.assign();
        for point in &hierarchy.areas {
            let named = hierarchy.named_areas(&assigned, point);
            assert!(
                named.windows(2).all(|pair| pair[0].1.holds(&pair[1].1)),
                "{named:?} around {point:?} in {hierarchy:?}"
            );
        }
    });
}

#[test]
fn a_code_moves_only_the_region_it_names_and_the_groupings_around_it() {
    every_hierarchy(&countries_without_declared_groupings(), |hierarchy| {
        let by_level = Hierarchy {
            areas: hierarchy
                .areas
                .iter()
                .map(|area| DrawnArea {
                    coded: false,
                    ..area.clone()
                })
                .collect(),
            ..hierarchy.clone()
        };
        let by_level = tiers(&by_level.assign());
        let outermost = hierarchy.outermost_coded();
        for (id, tier) in tiers(&hierarchy.assign()) {
            if tier == by_level[&id] {
                continue;
            }
            let area = hierarchy.areas.iter().find(|area| area.id == id);
            let area = area.expect("an assigned area is drawn");
            let explained = match tier {
                PlaceLayer::Region => outermost.iter().any(|region| region.id == id),
                PlaceLayer::Place => {
                    !area.coded && outermost.iter().any(|region| area.holds(region))
                }
                _ => false,
            };
            assert!(explained, "{area:?} became {tier:?} in {hierarchy:?}");
        }
    });
}

#[test]
fn a_grouping_added_around_a_region_leaves_every_region_in_place() {
    every_hierarchy(&countries_without_declared_groupings(), |hierarchy| {
        let regions = first_order_subdivisions(hierarchy);
        let Some(first) = regions.first() else {
            return;
        };
        let country = &hierarchy.areas[0];
        for level in COUNTRY_ADMIN_LEVEL + 1..first.level {
            let mut grouped = hierarchy.clone();
            grouped.areas.push(DrawnArea {
                id: 1_000_000,
                level,
                coded: false,
                side: country.side * 0.99,
                ..country.clone()
            });
            let assigned = grouped.assign();
            assert_eq!(assigned[&1_000_000].layer(), PlaceLayer::Place);
            assert!(boundary_tiers(&assigned[&1_000_000].boundary).is_empty());
            for region in &regions {
                assert_eq!(
                    assigned[&region.id].layer(),
                    PlaceLayer::Region,
                    "{region:?} under a grouping at {level} in {hierarchy:?}"
                );
            }
        }
    });
}

fn drawn(id: i64, level: u8, coded: bool, [west, south, side]: [f64; 3]) -> DrawnArea {
    DrawnArea {
        id,
        level,
        coded,
        west,
        south,
        side,
    }
}

fn drawn_tiers(country: &str, areas: Vec<DrawnArea>) -> Vec<PlaceLayer> {
    let hierarchy = Hierarchy {
        country: country.to_string(),
        areas,
    };
    tiers(&hierarchy.assign()).into_values().collect()
}

#[test]
fn a_small_area_over_the_middle_of_a_region_is_no_grouping() {
    use PlaceLayer::*;

    let middle = [
        drawn(1, 2, false, [0.0, 0.0, 16.0]),
        drawn(2, 3, false, [3.0, 3.0, 2.0]),
        drawn(3, 4, true, [0.0, 0.0, 8.0]),
        drawn(4, 8, false, [1.0, 1.0, 1.0]),
    ];
    assert_eq!(drawn_tiers("mm", middle.to_vec())[1..3], [Region, Region]);
}

#[test]
fn a_coded_town_stays_the_town() {
    use PlaceLayer::*;

    let towns = [
        drawn(1, 2, false, [0.0, 0.0, 16.0]),
        drawn(2, 8, true, [0.0, 0.0, 4.0]),
        drawn(3, 8, true, [8.0, 8.0, 4.0]),
    ];
    assert_eq!(
        drawn_tiers("zz", towns.to_vec()),
        [Country, Locality, Locality]
    );
}

#[test]
fn an_unnamed_level_is_not_taken_for_the_towns_of_a_country_without_a_town_level() {
    use PlaceLayer::*;

    let provinces = [
        drawn(1, 2, false, [0.0, 0.0, 16.0]),
        drawn(2, 3, true, [0.0, 0.0, 8.0]),
        drawn(3, 4, true, [1.0, 1.0, 4.0]),
    ];
    assert_eq!(
        drawn_tiers("gw", provinces.to_vec())[..2],
        [Country, Region]
    );
    let states = [
        drawn(1, 2, false, [0.0, 0.0, 16.0]),
        drawn(2, 4, false, [0.0, 0.0, 8.0]),
        drawn(3, 5, true, [1.0, 1.0, 4.0]),
    ];
    assert_eq!(drawn_tiers("so", states.to_vec()), [Country, Place, Region]);
}

#[test]
fn a_declared_state_stays_the_region_inside_a_coded_country_region() {
    use PlaceLayer::*;

    let belgium = [
        drawn(1, 2, false, [0.0, 0.0, 16.0]),
        drawn(2, 4, true, [0.0, 0.0, 8.0]),
        drawn(3, 4, true, [9.0, 9.0, 2.0]),
        drawn(4, 6, true, [1.0, 1.0, 4.0]),
        drawn(5, 8, false, [2.0, 2.0, 1.0]),
    ];
    assert_eq!(
        drawn_tiers("be", belgium.to_vec()),
        [Country, SubRegion, Region, Region, Locality]
    );
}

const FRANCE: [f64; 4] = [2.00, 48.70, 2.40, 48.90];
const POLYNESIA: [f64; 4] = [-149.70, -17.70, -149.40, -17.40];
const VERSAILLES: [f64; 2] = [2.13, 48.80];
const PAPEETE: [f64; 2] = [-149.57, -17.54];

type Tags = &'static [(&'static str, &'static str)];
type Drawn<'a> = (i64, &'static str, &'static str, Tags, &'a [[f64; 4]]);

fn named_tiers(areas: &[Drawn<'_>], point: [f64; 2]) -> Vec<(PlaceLayer, String)> {
    let (mut nodes, mut ways, mut relations) = (Vec::new(), Vec::new(), Vec::new());
    for &(id, level, name, tags, outlines) in areas {
        let mut members = Vec::new();
        for &[west, south, east, north] in outlines {
            let way_id = ways.len() as i64 + 1;
            let first = way_id * 10;
            nodes.extend([
                node(first, south, west, &[]),
                node(first + 1, south, east, &[]),
                node(first + 2, north, east, &[]),
                node(first + 3, north, west, &[]),
            ]);
            ways.push(way(
                way_id,
                &[first, first + 1, first + 2, first + 3, first],
                &[],
            ));
            members.push((way_id, "outer"));
        }
        let mut tags = tags.to_vec();
        tags.extend([
            ("type", "boundary"),
            ("boundary", "administrative"),
            ("admin_level", level),
            ("name", name),
        ]);
        relations.push((id, relation(id, &members, &tags)));
    }
    relations.sort_unstable_by_key(|(id, _)| *id);
    let relations = relations
        .into_iter()
        .map(|(_, relation)| relation)
        .collect::<Vec<TestElement>>();
    let set = load_fixture(&[nodes, ways, relations], &[point]);
    let names = set
        .candidates
        .iter()
        .map(|candidate| candidate.boundary.name.clone())
        .collect::<Vec<_>>();
    let rows = (0..names.len() as RowIndex).collect::<Vec<_>>();
    let context = set.into_index(&rows, &HashMap::new()).context_for_point(
        point[0],
        point[1],
        &SourceContext::default(),
    );
    assert_eq!(
        context.enclosing.len(),
        areas
            .iter()
            .filter(
                |(.., outlines)| outlines.iter().any(|&[west, south, east, north]| {
                    (west..east).contains(&point[0]) && (south..north).contains(&point[1])
                })
            )
            .count(),
        "every area around the point stays listed"
    );
    PlaceLayer::ALL
        .into_iter()
        .filter_map(|tier| {
            let row = context.admin_context.get(tier)?;
            Some((tier, names[row as usize].clone()))
        })
        .collect()
}

#[test]
fn france_and_its_territories_name_their_iso_subdivision_as_the_region() {
    use PlaceLayer::*;

    let areas: [Drawn<'_>; 8] = [
        (
            2_202_162,
            "2",
            "France",
            &[("ISO3166-1:alpha2", "FR")],
            &[FRANCE, POLYNESIA],
        ),
        (
            1_403_916,
            "3",
            "France métropolitaine",
            &[("ISO3166-3", "FXFR")],
            &[[2.01, 48.71, 2.39, 48.89]],
        ),
        (
            3_412_620,
            "3",
            "Polynésie Française",
            &[("ISO3166-2", "FR-PF")],
            &[[-149.69, -17.69, -149.41, -17.41]],
        ),
        (
            8_649,
            "4",
            "Île-de-France",
            &[("ISO3166-2", "FR-IDF")],
            &[[2.02, 48.72, 2.30, 48.88]],
        ),
        (
            7_457,
            "6",
            "Yvelines",
            &[("ISO3166-2", "FR-78")],
            &[[2.03, 48.73, 2.22, 48.87]],
        ),
        (
            1_639_973,
            "7",
            "Arrondissement de Versailles",
            &[],
            &[[2.05, 48.75, 2.20, 48.85]],
        ),
        (
            30_295,
            "8",
            "Versailles",
            &[],
            &[[2.07, 48.78, 2.17, 48.83]],
        ),
        (
            6_063_103,
            "8",
            "Papeete",
            &[],
            &[[-149.59, -17.59, -149.53, -17.52]],
        ),
    ];
    assert_eq!(
        named_tiers(&areas, VERSAILLES),
        [
            (Country, "France".to_string()),
            (Region, "Île-de-France".to_string()),
            (District, "Yvelines".to_string()),
            (SubDistrict, "Arrondissement de Versailles".to_string()),
            (Locality, "Versailles".to_string()),
        ]
    );
    assert_eq!(
        named_tiers(&areas, PAPEETE),
        [
            (Country, "France".to_string()),
            (Region, "Polynésie Française".to_string()),
            (Locality, "Papeete".to_string()),
        ]
    );
}
