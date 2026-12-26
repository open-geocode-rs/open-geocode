use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, LazyLock},
};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::{
    api::{Accuracy, Common, ForwardFeature},
    builder::{
        BuildOsmOptions,
        osm::test_pbf::{TestElement, node, way, write_pbf},
    },
    http::server::AppState,
    limits::Limits,
    pack::Reader,
    record::{Layer, PlaceLayer, Record, RowIndex},
    response::{Contexts, forward_feature, reverse_collection},
    reverse::{GeocodeOptions, PackReverseGeocoder},
    runtime::build_router,
    search::{AddressGeocodeOptions, TextSearcher},
    test_support::TempDir,
    util::random::SplitMix64,
};

use super::pack_tests::build_with_test_areas;

const STEP: f64 = 0.002;
const COUNTRY_CELLS: usize = 30;
const COUNTRIES: [&str; 2] = ["ZY", "ZX"];
const AREAS_PER_COUNTRY: usize = 30;
const HOUSES: usize = 90;

type Tag = (&'static str, &'static str);

struct Drawn {
    _directory: TempDir,
    pack: Arc<Reader>,
    searcher: TextSearcher,
    reverse: PackReverseGeocoder,
}

#[derive(Default)]
struct Map {
    nodes: Vec<TestElement>,
    ways: Vec<TestElement>,
    areas: Vec<(&'static str, [usize; 4])>,
    next: i64,
}

impl Map {
    fn node(&mut self, [lon, lat]: [f64; 2], tags: &[Tag]) -> i64 {
        self.next += 1;
        self.nodes.push(node(self.next, lat, lon, tags));
        self.next
    }

    fn line(&mut self, points: &[i64], tags: &[Tag]) {
        self.next += 1;
        self.ways.push(way(self.next, points, tags));
    }

    fn area(&mut self, bounds: [usize; 4], tags: &[Tag]) {
        let [west, south, east, north] = bounds;
        let name = tags.iter().find(|(key, _)| *key == "name").expect("name").1;
        self.areas.push((name, bounds));
        let corners = [[west, south], [east, south], [east, north], [west, north]]
            .map(|[x, y]| self.node([x as f64 * STEP, y as f64 * STEP], &[]));
        let ring = [&corners[..], &corners[..1]].concat();
        self.line(&ring, tags);
    }
}

fn text(value: String) -> &'static str {
    value.leak()
}

fn drawn_map() -> Map {
    let mut random = SplitMix64(7);
    let mut map = Map::default();
    let admin = |level: u8, name: String| {
        vec![
            ("boundary", "administrative"),
            ("admin_level", text(level.to_string())),
            ("name", text(name)),
        ]
    };
    for (at, code) in COUNTRIES.into_iter().enumerate() {
        let west = at * COUNTRY_CELLS;
        let half = COUNTRY_CELLS / 2;
        let whole = [west, 0, west + COUNTRY_CELLS, COUNTRY_CELLS];
        let mut tags = admin(2, format!("Country {code}"));
        tags.push(("ISO3166-1:alpha2", code));
        map.area(whole, &tags);
        map.area(whole, &admin(3, format!("Grouping {code}")));
        for (part, [x, y]) in [[0, 0], [half, 0], [0, half]].into_iter().enumerate() {
            let mut tags = admin(4, format!("Region {code} {part}"));
            tags.push(("ISO3166-2", text(format!("{code}-{part}"))));
            map.area([west + x, y, west + x + half, y + half], &tags);
        }
        for area in 0..AREAS_PER_COUNTRY {
            let x = random.below(COUNTRY_CELLS - 2);
            let y = random.below(COUNTRY_CELLS - 2);
            let wide = 1 + random.below(COUNTRY_CELLS - x - 1);
            let tall = 1 + random.below(COUNTRY_CELLS - y - 1);
            let bounds = [west + x, y, west + x + wide, y + tall];
            let mut tags = admin(5 + random.below(7) as u8, format!("Area {code} {area}"));
            if random.below(4) == 0 {
                let kinds = ["city", "town", "village", "suburb"];
                tags.push(("place", kinds[random.below(kinds.len())]));
            }
            map.area(bounds, &tags);
            if random.below(6) == 0 {
                map.area(bounds, &admin(9, format!("Twin {code} {area}")));
            }
        }
        for dot in 0..6 {
            let [lon, lat] =
                [west, 0].map(|from| (from + random.below(COUNTRY_CELLS)) as f64 * STEP + 0.0007);
            let kinds = ["town", "village", "hamlet"];
            let name = text(format!("Dot {code} {dot}"));
            let kind = kinds[random.below(kinds.len())];
            map.node([lon, lat], &[("place", kind), ("name", name)]);
        }
    }
    let mut taken = BTreeSet::new();
    for house in 0..HOUSES {
        let cells = [2 * COUNTRY_CELLS * COUNTRIES.len(), 2 * COUNTRY_CELLS];
        let at = cells.map(|count| random.below(count + 1));
        if !taken.insert(at) {
            continue;
        }
        let point = at.map(|half_cells| half_cells as f64 * STEP / 2.0);
        let street = text(format!("House Road {house}"));
        map.node(point, &[("addr:housenumber", "1"), ("addr:street", street)]);
    }
    for (line, name) in LINE_NAMES.into_iter().enumerate() {
        let y = (2 * line) as f64 * STEP + 0.0009;
        let west = random.below(COUNTRY_CELLS) as f64 * STEP + 0.0003;
        let street = text(format!("{name} Lane"));
        let ends = [("2", west), ("42", west + 14.0 * STEP)].map(|(number, lon)| {
            map.node(
                [lon, y],
                &[("addr:housenumber", number), ("addr:street", street)],
            )
        });
        map.line(
            &ends,
            &[("addr:interpolation", "even"), ("addr:street", street)],
        );
    }
    for place in 0..40 {
        let at = [2 * COUNTRY_CELLS * COUNTRIES.len(), 2 * COUNTRY_CELLS]
            .map(|half_cells| random.below(half_cells + 1) as f64 * STEP / 2.0);
        let name = text(format!("Shop {place}"));
        map.node(at, &[("amenity", "cafe"), ("name", name)]);
        let [west, south] =
            [COUNTRY_CELLS * COUNTRIES.len(), COUNTRY_CELLS].map(|cells| random.below(cells));
        let ends = [0.0002, 0.0014].map(|lon| {
            let at = [west as f64 * STEP + lon, south as f64 * STEP + 0.0005];
            map.node(at, &[])
        });
        let name = text(format!("Way {place}"));
        map.line(&ends, &[("highway", "residential"), ("name", name)]);
    }
    map
}

const LINE_NAMES: [&str; 12] = [
    "Amber", "Birch", "Cedar", "Dahlia", "Elder", "Fennel", "Garnet", "Hazel", "Indigo", "Juniper",
    "Kestrel", "Laurel",
];

static DRAWN: LazyLock<Drawn> = LazyLock::new(|| {
    let directory = TempDir::new("area-agreement");
    let input = directory.join("drawn.osm.pbf");
    let map = drawn_map();
    write_pbf(&input, &[map.nodes, map.ways]);
    let pack = directory.join("pack");
    build_with_test_areas(&BuildOsmOptions {
        inputs: vec![input],
        pack: pack.clone(),
        ..BuildOsmOptions::default()
    })
    .expect("build the drawn map");
    let pack = Arc::new(Reader::open(pack).expect("Pack"));
    Drawn {
        _directory: directory,
        searcher: TextSearcher::from_pack(Arc::clone(&pack)).expect("searcher"),
        reverse: PackReverseGeocoder::from_pack(Arc::clone(&pack)).expect("reverse"),
        pack,
    }
});

fn records(layer: Layer) -> Vec<(RowIndex, [f64; 2])> {
    let records = DRAWN.pack.records();
    (0..DRAWN.pack.manifest().record_count)
        .filter(|&record| records.header(record).expect("header").layer == layer)
        .map(|record| {
            let point = DRAWN.pack.record_summary(record).expect("record").point;
            let point = point.expect("point");
            (record, [point.lon, point.lat])
        })
        .collect()
}

fn found(address: &str) -> ForwardFeature {
    let hit = DRAWN
        .searcher
        .geocode_address(&AddressGeocodeOptions {
            address: address.to_string(),
            locality: None,
            region: None,
            postcode: None,
            countries: Vec::new(),
            layer: None,
            limit: 1,
        })
        .expect("geocode")
        .unwrap_or_else(|| panic!("{address} is not found"))
        .hit;
    forward_feature(&mut Contexts::new(&DRAWN.pack), hit).expect("forward answer")
}

fn located(point: [f64; 2], layer: Option<Layer>) -> Common {
    let response = DRAWN
        .reverse
        .reverse(GeocodeOptions {
            layer,
            ..GeocodeOptions::at(point[0], point[1])
        })
        .expect("reverse");
    let mut answer = reverse_collection(&DRAWN.pack, &response).expect("reverse answer");
    answer.list_hierarchies(&DRAWN.pack).expect("hierarchies");
    answer.features.swap_remove(0).properties.common
}

#[test]
fn every_address_street_and_poi_stores_the_areas_and_tiers_of_its_own_point() {
    for (layer, least) in [
        (Layer::Address, HOUSES / 2),
        (Layer::Street, 20),
        (Layer::Poi, 20),
    ] {
        let records = records(layer);
        assert!(records.len() > least, "{} {layer:?}", records.len());
        let mut dots = 0;
        for (record, point) in records {
            let stored = DRAWN.pack.covering_record(record).expect("stored areas");
            let read = DRAWN.pack.covering_point(point, record).expect("areas");
            assert_eq!(stored, read, "{layer:?} {record} at {point:?}");
            let town = stored.tier(PlaceLayer::Locality);
            dots += usize::from(town.is_some_and(|town| !stored.areas.contains(&town)));
        }
        assert!(dots > 0, "no {layer:?} names a town mapped as a point");
    }
}

#[test]
fn every_area_says_the_tier_and_the_areas_around_it_of_a_point_inside_it() {
    let areas = DRAWN.pack.atoms().areas();
    let rows = areas
        .iter()
        .map(|(&row, own)| (DRAWN.pack.record_summary(row).expect("record").name, *own))
        .collect::<BTreeMap<_, _>>();
    let mut named = 0;
    for (name, [west, south, east, north]) in drawn_map().areas {
        let own = rows[name];
        let stored = DRAWN.pack.covering_record(own.key).expect("stored areas");
        let Record::Place(layer, _) = DRAWN.pack.records().record(own.key).expect("record") else {
            panic!("{name} is no place");
        };
        let points = (2 * west + 1..2 * east)
            .flat_map(|x| (2 * south + 1..2 * north).map(move |y| [x, y]))
            .map(|half_cells| half_cells.map(|half| half as f64 * STEP / 2.0));
        let is_larger = |other: &RowIndex| areas[other].size > own.size;
        let agrees = points.into_iter().any(|point| {
            let inside = DRAWN.pack.atoms().covering(point).expect("areas");
            let around = inside.areas.iter().copied().filter(is_larger);
            let mut tiers = inside.tiers_of(own.key).peekable();
            stored.areas == around.collect::<Vec<_>>()
                && PlaceLayer::ALL
                    .into_iter()
                    .all(|tier| stored.tier(tier) == inside.tier(tier).filter(is_larger))
                && (tiers.peek().is_none()
                    || tiers.any(|tier| tier.record_layer() == layer.record_layer()))
        });
        assert!(agrees, "{name} is a {layer:?} around {stored:?}");
        named += usize::from(layer != PlaceLayer::Place);
    }
    assert!(named > AREAS_PER_COUNTRY, "{named}");
}

async fn answer(router: &Router, method: &str, uri: &str, body: String) -> Value {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .header("x-goog-fieldmask", "*");
    let request = request.body(Body::from(body)).expect("request");
    let response = router.clone().oneshot(request).await.expect("response");
    assert_eq!(response.status(), StatusCode::OK, "{uri}");
    let body = to_bytes(response.into_body(), usize::MAX);
    serde_json::from_slice(&body.await.expect("body")).expect("JSON")
}

#[tokio::test]
async fn every_endpoint_names_the_same_areas_around_a_house_or_a_poi() {
    let jobs = TempDir::new("agreement-jobs");
    let state = AppState::open(DRAWN.pack.path(), &jobs, Limits::PATIENT).expect("open Pack");
    let router = build_router(state, None, None);
    let get = async |uri: String| answer(&router, "GET", &uri, String::new()).await;
    let same = |list: &Value, id: &str| {
        let features = list["features"].as_array().expect("features").iter();
        let same = features
            .map(|feature| &feature["properties"])
            .find(|properties| properties["id"] == id)
            .unwrap_or_else(|| panic!("{id} is missing in {list}"));
        ["context", "hierarchy"].map(|field| same[field].clone())
    };
    for (layer, name) in [(Layer::Address, "address"), (Layer::Poi, "poi")] {
        for (record, [lon, lat]) in records(layer).into_iter().step_by(7) {
            let summary = DRAWN.pack.record_summary(record).expect("record");
            let id = &summary.id;
            let words = if layer == Layer::Poi {
                &summary.name
            } else {
                &summary.label
            };
            let words = words.replace(", ", " ").replace(' ', "%20");

            let at = format!("lon={lon}&lat={lat}&layer={name}&limit=5");
            let expected = same(&get(format!("/reverse?{at}")).await, id);
            let batch = json!([{"lon": lon, "lat": lat, "layer": name, "limit": 5}]);
            let batch = answer(&router, "POST", "/reverse", batch.to_string()).await;
            let mut lists = vec![
                get(format!("/autocomplete?q={words}&hierarchy=true")).await,
                batch["results"][0]["response"].clone(),
            ];
            if layer == Layer::Poi {
                lists.push(get(format!("/places?ids={id}")).await);
                lists.push(get(format!("/places?q={words}")).await);
            } else {
                lists.push(get(format!("/geocode?address={words}")).await);
            }
            for list in lists {
                assert_eq!(same(&list, id), expected, "{}", summary.label);
            }
            if layer == Layer::Poi {
                continue;
            }

            let vendors = [
                (
                    format!("/compat/google/v4/geocode/address/{words}"),
                    format!("/compat/google/v4/geocode/location/{lat},{lon}"),
                    "/results/0/addressComponents",
                ),
                (
                    format!("/compat/here/v1/geocode?q={words}"),
                    format!("/compat/here/v1/revgeocode?at={lat},{lon}"),
                    "/items/0/address",
                ),
                (
                    format!("/compat/mapbox/search/geocode/v6/forward?q={words}"),
                    format!(
                        "/compat/mapbox/search/geocode/v6/reverse?longitude={lon}&latitude={lat}"
                    ),
                    "/features/0/properties/context",
                ),
            ];
            for (forward, reverse, areas) in vendors {
                let [searched, located] = [get(forward.clone()).await, get(reverse).await];
                let searched = searched.pointer(areas).expect("a searched house");
                assert_eq!(Some(searched), located.pointer(areas), "{forward}");
            }
        }
    }
}

#[test]
fn a_town_mapped_as_a_point_changes_no_other_tier() {
    for (house, point) in records(Layer::Address) {
        let stored = DRAWN.pack.covering_record(house).expect("stored areas");
        let outlines = DRAWN.pack.atoms().covering(point).expect("areas");
        for tier in PlaceLayer::ALL {
            let expected = outlines.tier(tier);
            if tier != PlaceLayer::Locality || expected.is_some() {
                assert_eq!(stored.tier(tier), expected, "{tier:?} of record {house}");
            }
        }
    }
}

#[test]
fn a_house_has_one_context_whether_it_is_searched_or_found_at_its_point() {
    for (house, point) in records(Layer::Address) {
        let label = DRAWN.pack.record_summary(house).expect("record").label;
        let searched = found(&label).properties.common;
        let located = located(point, Some(Layer::Address));
        assert_eq!(searched.id, located.id, "{label}");
        assert_eq!(searched.context, located.context, "{label}");
    }
}

#[test]
fn an_estimated_house_names_the_areas_at_its_own_point() {
    let mut crossings = 0;
    for name in LINE_NAMES {
        let contexts = [4, 12, 24, 38].map(|number| {
            let feature = found(&format!("{number} {name} Lane"));
            let point = [feature.lon(), feature.lat()];
            let searched = feature.properties.common;
            assert_eq!(
                searched.accuracy,
                Accuracy::Interpolated,
                "{}",
                searched.label
            );
            let located = located(point, Some(Layer::Interpolation));
            assert_eq!(searched.context, located.context, "{}", searched.label);
            searched.context
        });
        crossings += usize::from(contexts.iter().any(|context| *context != contexts[0]));
    }
    assert!(crossings > 0, "no line crosses a border");
}

#[test]
fn a_hierarchy_lists_every_drawn_area_around_a_point_once_from_the_outside_in() {
    let drawn = drawn_map().areas;
    let mut random = SplitMix64(11);
    let (mut unnamed, mut dots) = (0, 0);
    for _ in 0..200 {
        let cell = [COUNTRY_CELLS * COUNTRIES.len(), COUNTRY_CELLS].map(|side| random.below(side));
        let found = located(cell.map(|side| (side as f64 + 0.5) * STEP), None);
        let covers = |&[west, south, east, north]: &[usize; 4]| {
            (west..east).contains(&cell[0]) && (south..north).contains(&cell[1])
        };
        let expected = drawn
            .iter()
            .filter(|(_, bounds)| covers(bounds))
            .map(|(name, _)| *name)
            .collect::<BTreeSet<_>>();
        let (towns, outlines) = found
            .hierarchy
            .iter()
            .partition::<Vec<_>, _>(|area| area.source.is_some());
        let listed = outlines.iter().map(|area| area.area.name.as_str());
        assert_eq!(
            listed.clone().collect::<BTreeSet<_>>(),
            expected,
            "{cell:?}"
        );
        assert_eq!(
            outlines.len(),
            expected.len(),
            "{cell:?} lists an area twice"
        );
        let size = |name: &str| {
            let (_, [west, south, east, north]) = drawn
                .iter()
                .find(|(drawn, _)| *drawn == name)
                .expect("drawn");
            (east - west) * (north - south)
        };
        let sizes = listed.map(size).collect::<Vec<_>>();
        assert!(
            sizes.is_sorted_by(|outer, inner| outer >= inner),
            "{sizes:?}"
        );

        for town in &towns {
            assert_eq!(town.tiers, ["locality"], "{cell:?}");
        }
        let named = found.hierarchy.iter().flat_map(|area| {
            let tiers = area.tiers.iter();
            tiers.map(|tier| ((*tier).to_string(), area.area.id.clone()))
        });
        let context = serde_json::to_value(&found.context).expect("context");
        let context = context.as_object().expect("fields").iter();
        let context = context.map(|(tier, area)| {
            let id = area["id"].as_str().expect("id");
            (tier.clone(), id.to_string())
        });
        assert_eq!(
            named.collect::<BTreeSet<_>>(),
            context.collect::<BTreeSet<_>>(),
            "{cell:?}"
        );
        unnamed += usize::from(outlines.iter().any(|area| area.tiers.is_empty()));
        dots += towns.len();
    }
    assert!(unnamed > 0 && dots > 0, "{unnamed} {dots}");
}
