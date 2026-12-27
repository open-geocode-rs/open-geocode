use crate::{builder::osm::areas::PlacePoint, test_support::TempDir, util::random::SplitMix64};

use super::{
    super::{
        areas::pack_tests::load_fixture,
        test_pbf::{TestElement, node, relation, way},
    },
    *,
};
use crate::record::chain::ChainTown;

const HIERARCHIES: u64 = 300;
const DEEPEST_LEVEL: u8 = 11;
const COUNTRY_SIDE: f64 = 16.0;

#[derive(Clone, Debug)]
pub(super) struct DrawnArea {
    id: i64,
    level: u8,
    coded: bool,
    west: f64,
    south: f64,
    side: f64,
}

impl DrawnArea {
    pub(super) fn candidate(&self, shapes: &mut ShapeWriter) -> BoundaryCandidate {
        let bounds = Rect::new(
            (self.west, self.south),
            (self.west + self.side, self.south + self.side),
        );
        let geometry = MultiPolygon::new(vec![bounds.to_polygon()]);
        let mut block = Vec::new();
        encode_shape(&geometry, &mut block).expect("encode outline");
        let center = representative_point(&geometry).expect("center");
        BoundaryCandidate {
            source_object_type: ObjectType::Relation,
            source_object_id: self.id,
            label: None,
            boundary: BuiltBoundary {
                layer: provisional_admin_layer(self.level).expect("layer"),
                label: PlaceLayer::Place,
                links: TownLinks::default(),
                designation: None,
                admin_level: Some(self.level),
                place_type: None,
                name: format!("area {}", self.id),
                alt_names: Vec::new(),
                language_names: Vec::new(),
                prominence: Prominence::default(),
                wikidata: None,
                subdivision_code: self.coded.then(|| format!("ZY-{}", self.id)),
                inferred_country_code: Some("ZY".to_string()),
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
    areas: Vec<DrawnArea>,
}

impl Hierarchy {
    fn generate(seed: u64) -> Self {
        let mut random = SplitMix64(seed);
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
                let present = at == 0 || random.below(3) == 0;
                if outer.level == DEEPEST_LEVEL || !present {
                    continue;
                }
                areas.push(DrawnArea {
                    id: areas.len() as i64 + 1,
                    level: outer.level
                        + 1
                        + random.below(usize::from(4.min(DEEPEST_LEVEL - outer.level))) as u8,
                    coded: random.coin(),
                    west: outer.west + f64::from(corner % 2) * quarter,
                    south: outer.south + f64::from(corner / 2) * quarter,
                    side: quarter * 0.9,
                });
            }
            at += 1;
        }
        Self { areas }
    }

    fn assign(&self) -> BTreeMap<i64, BoundaryCandidate> {
        let dir = TempDir::new("region-tiers");
        let scratch = Scratch::create(dir.join("scratch")).expect("scratch");
        let mut shapes = ShapeWriter::create(&scratch, SHAPES_LABEL).expect("shape file");
        let mut candidates = self
            .areas
            .iter()
            .map(|area| area.candidate(&mut shapes))
            .collect::<Vec<_>>();
        let shapes = shapes.finish().expect("shapes");
        assign_tiers(&mut candidates, &shapes);
        candidates
            .into_iter()
            .map(|candidate| (candidate.source_object_id, candidate))
            .collect()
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
        let areas = self
            .areas
            .iter()
            .filter(|area| area.id == point.id || area.holds(point))
            .map(|area| &assigned[&area.id])
            .collect::<Vec<_>>();
        let town = areas
            .iter()
            .filter(|area| area.layer() == PlaceLayer::Locality)
            .map(|area| area.chain_area())
            .min_by(|left, right| left.size.total_cmp(&right.size))
            .map(|area| ChainTown::Area(area.key));
        let named = name_chain(areas.iter().map(|area| area.chain_area()), town);
        PlaceLayer::ALL
            .into_iter()
            .zip(named)
            .filter_map(|(tier, key)| {
                let key = key?;
                let area = self
                    .areas
                    .iter()
                    .find(|area| assigned[&area.id].chain_area().key == key)?;
                Some((tier, area.clone()))
            })
            .collect()
    }
}

fn tiers(assigned: &BTreeMap<i64, BoundaryCandidate>) -> BTreeMap<i64, PlaceLayer> {
    assigned
        .iter()
        .map(|(&id, candidate)| (id, candidate.boundary.label))
        .collect()
}

fn every_hierarchy(check: impl Fn(&Hierarchy) + Sync) {
    (0..HIERARCHIES)
        .into_par_iter()
        .for_each(|seed| check(&Hierarchy::generate(seed)));
}

#[test]
fn an_outermost_iso_subdivision_is_the_region_in_every_hierarchy() {
    every_hierarchy(|hierarchy| {
        let assigned = hierarchy.assign();
        for area in hierarchy.outermost_coded() {
            assert_eq!(
                assigned[&area.id].boundary.label,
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
    every_hierarchy(|hierarchy| {
        let assigned = hierarchy.assign();
        for region in hierarchy.outermost_coded() {
            for point in hierarchy.areas.iter().filter(|area| region.holds(area)) {
                let named = hierarchy.named_areas(&assigned, point);
                assert!(
                    named.iter().all(|(tier, area)| match tier {
                        PlaceLayer::Country => area.holds(region),
                        PlaceLayer::Region => area.id == region.id,
                        PlaceLayer::Locality if area.id == region.id || area.holds(region) => true,
                        _ => region.holds(area),
                    }),
                    "{named:?} around {point:?} in {hierarchy:?}"
                );
            }
        }
    });
}

#[test]
fn a_higher_tier_contains_every_lower_tier_in_every_hierarchy() {
    every_hierarchy(|hierarchy| {
        let assigned = hierarchy.assign();
        for point in &hierarchy.areas {
            let named = hierarchy.named_areas(&assigned, point);
            assert!(
                named.windows(2).all(|pair| {
                    let [(outer_tier, outer), (inner_tier, inner)] = pair else {
                        return false;
                    };
                    let is_region_and_town = (outer.id == inner.id || inner.holds(outer))
                        && [*outer_tier, *inner_tier] == [PlaceLayer::Region, PlaceLayer::Locality];
                    is_region_and_town || outer.holds(inner)
                }),
                "{named:?} around {point:?} in {hierarchy:?}"
            );
        }
    });
}

#[test]
fn a_level_holds_one_label_apart_from_regions_and_their_groupings() {
    every_hierarchy(|hierarchy| {
        let assigned = hierarchy.assign();
        let mut labels = BTreeMap::<u8, BTreeSet<PlaceLayer>>::new();
        for area in &hierarchy.areas {
            labels
                .entry(area.level)
                .or_default()
                .insert(assigned[&area.id].boundary.label);
        }
        for labels in labels.values() {
            let own = labels
                .iter()
                .filter(|label| !matches!(label, PlaceLayer::Region | PlaceLayer::Place));
            assert!(own.count() <= 1, "{labels:?} in {hierarchy:?}");
        }
    });
}

#[test]
fn a_code_moves_only_the_region_it_names_and_the_groupings_around_it() {
    every_hierarchy(|hierarchy| {
        let mut by_level = hierarchy.clone();
        for area in &mut by_level.areas {
            area.coded = false;
        }
        let by_level = by_level.assign();
        let outermost = hierarchy.outermost_coded();
        let assigned = hierarchy.assign();
        for area in &hierarchy.areas {
            let tier = assigned[&area.id].layer();
            if tier == by_level[&area.id].layer() {
                continue;
            }
            let explained = match tier {
                PlaceLayer::Region => outermost.iter().any(|region| region.id == area.id),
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
    every_hierarchy(|hierarchy| {
        let regions = hierarchy.outermost_coded();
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
            assert_eq!(assigned[&1_000_000].boundary.label, PlaceLayer::Place);
            for region in &regions {
                assert_eq!(
                    assigned[&region.id].boundary.label,
                    PlaceLayer::Region,
                    "{region:?} under a grouping at {level} in {hierarchy:?}"
                );
            }
        }
    });
}

pub(super) fn drawn(id: i64, level: u8, coded: bool, [west, south, side]: [f64; 3]) -> DrawnArea {
    DrawnArea {
        id,
        level,
        coded,
        west,
        south,
        side,
    }
}

fn drawn_tiers(areas: Vec<DrawnArea>) -> Vec<PlaceLayer> {
    let hierarchy = Hierarchy { areas };
    tiers(&hierarchy.assign()).into_values().collect()
}

#[test]
fn a_small_area_over_the_middle_of_a_region_is_no_grouping() {
    use PlaceLayer::*;

    let middle = [
        drawn(1, 2, false, [0.0, 0.0, 16.0]),
        drawn(2, 6, false, [3.0, 3.0, 2.0]),
        drawn(3, 4, true, [0.0, 0.0, 8.0]),
        drawn(4, 8, false, [1.0, 1.0, 1.0]),
    ];
    assert_eq!(
        drawn_tiers(middle.to_vec()),
        [Country, District, Region, Locality]
    );
}

#[test]
fn official_regions_keep_region_inside_a_regional_group() {
    use PlaceLayer::*;

    let states = [
        drawn(1, 2, false, [0.0, 0.0, 16.0]),
        drawn(2, 3, false, [0.0, 0.0, 12.0]),
        drawn(3, 4, true, [0.0, 0.0, 8.0]),
        drawn(4, 8, false, [1.0, 1.0, 1.0]),
    ];
    assert_eq!(
        drawn_tiers(states.to_vec()),
        [Country, Place, Region, Locality]
    );
}

#[test]
fn a_town_that_is_a_first_order_subdivision_is_both() {
    let hierarchy = Hierarchy {
        areas: vec![
            drawn(1, 2, false, [0.0, 0.0, 16.0]),
            drawn(2, 8, true, [0.0, 0.0, 4.0]),
            drawn(3, 8, true, [8.0, 8.0, 4.0]),
        ],
    };
    let assigned = hierarchy.assign();
    let named = |at: usize| {
        let named = hierarchy.named_areas(&assigned, &hierarchy.areas[at]);
        let tiers = named.into_iter().map(|(tier, area)| (tier, area.id));
        tiers.collect::<Vec<_>>()
    };
    let (country, region) = (PlaceLayer::Country, PlaceLayer::Region);
    assert_eq!(
        named(1),
        [(country, 1), (region, 2), (PlaceLayer::Locality, 2)]
    );
    assert_eq!(
        named(2),
        [(country, 1), (region, 3), (PlaceLayer::Locality, 3)]
    );
}

#[test]
fn a_coded_region_holds_its_coded_provinces() {
    use PlaceLayer::*;

    let belgium = [
        drawn(1, 2, false, [0.0, 0.0, 16.0]),
        drawn(2, 4, true, [0.0, 0.0, 8.0]),
        drawn(3, 4, true, [9.0, 9.0, 2.0]),
        drawn(4, 6, true, [1.0, 1.0, 4.0]),
        drawn(5, 8, false, [2.0, 2.0, 1.0]),
    ];
    assert_eq!(
        drawn_tiers(belgium.to_vec()),
        [Country, Region, Region, District, Locality]
    );
}

fn links_of(
    areas: &[(DrawnArea, Option<i64>, Option<u32>)],
    points: &[PlacePoint],
) -> BTreeMap<i64, TownLinks> {
    let dir = TempDir::new("town-links");
    let scratch = Scratch::create(dir.join("scratch")).expect("scratch");
    let mut shapes = ShapeWriter::create(&scratch, SHAPES_LABEL).expect("shape file");
    let mut candidates = areas
        .iter()
        .map(|(area, label, item)| {
            let mut candidate = area.candidate(&mut shapes);
            candidate.label = *label;
            candidate.boundary.wikidata = *item;
            candidate
        })
        .collect::<Vec<_>>();
    link_towns(&mut candidates, &shapes.finish().expect("shapes"), points);
    candidates
        .into_iter()
        .map(|candidate| (candidate.source_object_id, candidate.boundary.links))
        .collect()
}

fn place_point(node: i64, rank: Option<u8>, name: &str, point: [f64; 2]) -> PlacePoint {
    PlacePoint {
        node,
        rank,
        name: name.to_string(),
        alt_names: Vec::new(),
        language_names: Vec::new(),
        item: None,
        point,
    }
}

#[test]
fn the_order_of_areas_and_points_never_changes_a_link() {
    const NAMES: [&str; 5] = ["Ashby", "ashby", "Birch", "Cedar", "Elm"];
    for seed in 0..HIERARCHIES {
        let mut random = SplitMix64(seed);
        let mut areas = (0..2 + random.below(5))
            .map(|at| {
                let level = 5 + random.below(7) as u8;
                let area = drawn(at as i64 + 2, level, false, [0.0, 0.0, 9.0 - at as f64]);
                let label = random.coin().then(|| 100 + random.below(8) as i64);
                (
                    area,
                    label,
                    random.coin().then(|| random.below(3) as u32 + 1),
                )
            })
            .collect::<Vec<_>>();
        let mut points = (0..8)
            .map(|node| {
                let rank = random.chance(0.8).then(|| 16 + random.below(4) as u8);
                let at = [0, 0].map(|_| 10.0 * random.below(100) as f64 / 100.0);
                PlacePoint {
                    item: random.coin().then(|| random.below(3) as u32 + 1),
                    ..place_point(100 + node, rank, NAMES[random.below(NAMES.len())], at)
                }
            })
            .collect::<Vec<_>>();
        let links = links_of(&areas, &points);
        random.shuffle(&mut areas);
        random.shuffle(&mut points);
        assert_eq!(links_of(&areas, &points), links, "seed {seed}");
    }
}

#[test]
fn a_label_or_a_shared_item_links_a_town_and_its_name_alone_does_not() {
    let area = || drawn(2, 8, false, [0.0, 0.0, 4.0]);
    let village = town_rank("village");
    let inside = || place_point(7, village, "area 2", [1.0, 1.0]);
    let shared = PlacePoint {
        item: Some(5),
        ..inside()
    };
    let outside = PlacePoint {
        point: [9.0, 9.0],
        ..shared.clone()
    };
    let rank = |label, item, point: &PlacePoint| {
        links_of(&[(area(), label, item)], std::slice::from_ref(point))[&2].rank()
    };
    assert_eq!(rank(Some(7), None, &inside()), village);
    assert_eq!(rank(None, Some(5), &shared), village);
    assert_eq!(rank(None, Some(5), &outside), None);
    assert_eq!(rank(None, None, &inside()), None);
    let suburb = place_point(7, None, "area 2", [1.0, 1.0]);
    let links = &links_of(&[(area(), Some(7), None)], &[suburb])[&2];
    assert_eq!((links.rank(), links.is_part_of_a_town), (None, true));
}

const FRANCE: [f64; 4] = [2.00, 48.70, 2.40, 48.90];
const POLYNESIA: [f64; 4] = [-149.70, -17.70, -149.40, -17.40];
const VERSAILLES: [f64; 2] = [2.13, 48.80];
const PAPEETE: [f64; 2] = [-149.57, -17.54];

const SETTLEMENTS: [(i64, &str, [f64; 2]); 2] = [
    (9_001, "Versailles", VERSAILLES),
    (9_002, "Papeete", PAPEETE),
];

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
    nodes.extend(SETTLEMENTS.iter().map(|&(id, name, [lon, lat])| {
        node(id, lat, lon, &[("place", "village"), ("name", name)])
    }));
    let set = load_fixture(&[nodes, ways, relations], &[point]);
    let names = set
        .candidates
        .iter()
        .map(|candidate| candidate.boundary.name.clone())
        .collect::<Vec<_>>();
    let rows = (0..names.len() as RowIndex).collect::<Vec<_>>();
    let context = set
        .into_index(&rows, &HashMap::new())
        .context_for_point(point[0], point[1]);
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
            &[[-149.62, -17.62, -149.50, -17.49]],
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
