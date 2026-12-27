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
    api::{Accuracy, AreaSource, Common, ForwardFeature},
    builder::{
        BuildOsmOptions,
        addresses::{AddressFile, AddressFiles, AddressSource},
        osm::test_pbf::{TestElement, node, way, write_pbf},
    },
    http::server::AppState,
    limits::Limits,
    pack::Reader,
    record::{Layer, PlaceLayer, Record, RowIndex, chain::Covering},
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
const COUNTRIES: [&str; 2] = ["US", "FR"];
const AREAS_PER_COUNTRY: usize = 30;
const HOUSES: usize = 90;
const DOTS: usize = 6;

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
        for dot in 0..DOTS {
            let [lon, lat] =
                [west, 0].map(|from| (from + random.below(COUNTRY_CELLS)) as f64 * STEP + 0.0007);
            let kinds = ["town", "village", "hamlet"];
            let name = text(format!("Dot {code} {dot}"));
            let kind = kinds[random.below(kinds.len())];
            map.node([lon, lat], &[("place", kind), ("name", name)]);
        }
    }
    let mut stated = SplitMix64(23);
    let mut taken = BTreeSet::new();
    for house in 0..HOUSES {
        let cells = [2 * COUNTRY_CELLS * COUNTRIES.len(), 2 * COUNTRY_CELLS];
        let at = cells.map(|count| random.below(count + 1));
        if !taken.insert(at) {
            continue;
        }
        let point = at.map(|half_cells| half_cells as f64 * STEP / 2.0);
        let street = text(format!("House Road {house}"));
        let mut tags = vec![("addr:housenumber", "1"), ("addr:street", street)];
        tags.extend(stated_town(&mut stated, &map.areas, at).map(|town| ("addr:city", town)));
        map.node(point, &tags);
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

fn stated_town(
    random: &mut SplitMix64,
    areas: &[(&'static str, [usize; 4])],
    [x, y]: [usize; 2],
) -> Option<&'static str> {
    let around = areas
        .iter()
        .filter(|(_, [west, south, east, north])| {
            (2 * west..=2 * east).contains(&x) && (2 * south..=2 * north).contains(&y)
        })
        .map(|(name, _)| *name)
        .collect::<Vec<_>>();
    match random.below(4) {
        0 => None,
        1 => {
            let country = COUNTRIES[(x / (2 * COUNTRY_CELLS)).min(COUNTRIES.len() - 1)];
            Some(text(format!("Dot {country} {}", random.below(DOTS))))
        }
        _ => around.get(random.below(around.len().max(1))).copied(),
    }
}

const LINE_NAMES: [&str; 12] = [
    "Amber", "Birch", "Cedar", "Dahlia", "Elder", "Fennel", "Garnet", "Hazel", "Indigo", "Juniper",
    "Kestrel", "Laurel",
];

static DRAWN: LazyLock<Drawn> = LazyLock::new(|| Drawn::new("area-agreement", drawn_map(), None));

impl Drawn {
    fn new(name: &str, map: Map, addresses: Option<&str>) -> Self {
        let directory = TempDir::new(name);
        let input = directory.join("drawn.osm.pbf");
        write_pbf(&input, &[map.nodes, map.ways]);
        let pack = directory.join("pack");
        build_with_test_areas(&BuildOsmOptions {
            inputs: vec![input],
            pack: pack.clone(),
            addresses: addresses.map(|rows| -> Arc<dyn AddressSource> {
                let path = directory.join("addresses.csv");
                std::fs::write(&path, rows).expect("address file");
                Arc::new(AddressFiles(vec![AddressFile {
                    dataset: String::from("openaddresses:drawn"),
                    path,
                    entry: None,
                    area: None,
                    excluded: Vec::new(),
                    outlines: Vec::new(),
                    meta: None,
                }]))
            }),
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
    }
}

pub(in crate::builder) fn drawn_pack() -> &'static Reader {
    &DRAWN.pack
}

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
    nearest(point, layer).expect("a result")
}

fn nearest(point: [f64; 2], layer: Option<Layer>) -> Option<Common> {
    let response = DRAWN
        .reverse
        .reverse(GeocodeOptions {
            layer,
            ..GeocodeOptions::at(point[0], point[1])
        })
        .expect("reverse");
    let mut answer = reverse_collection(&DRAWN.pack, &response).expect("reverse answer");
    answer.list_hierarchies(&DRAWN.pack).expect("hierarchies");
    let nearest = answer.features.into_iter().next();
    nearest.map(|feature| feature.properties.common)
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
fn every_area_names_the_areas_around_it_as_a_point_of_one_town_inside_it_does() {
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
            let town = inside.tier(PlaceLayer::Locality);
            let names_one_town = town.is_some_and(|town| is_larger(&town));
            let is_in_a_town = stored.tier(PlaceLayer::Locality).is_some();
            let mut tiers = PlaceLayer::ALL.into_iter();
            stored.areas == around.collect::<Vec<_>>()
                && (town.is_none()
                    || !names_one_town && is_in_a_town
                    || tiers.all(|tier| stored.tier(tier) == inside.tier(tier).filter(is_larger)))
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

fn vendor_town(areas: &Value) -> Option<&str> {
    let of_google = || {
        let mut components = areas.as_array()?.iter();
        let is_the_town = |component: &&Value| component["types"][0] == "locality";
        components.find(is_the_town)?["longText"].as_str()
    };
    let named = |field: &str| areas.pointer(field)?.as_str();
    of_google()
        .or_else(|| named("/city"))
        .or_else(|| named("/place/name"))
        .or_else(|| named("/city/longName"))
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
    let mut asked = BTreeSet::new();
    for (layer, name) in [(Layer::Address, "address"), (Layer::Poi, "poi")] {
        for (record, [lon, lat]) in records(layer).into_iter().step_by(7) {
            let summary = DRAWN.pack.record_summary(record).expect("record");
            let id = &summary.id;
            let words = summary.name.replace(", ", " ").replace(' ', "%20");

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
            let country = expected[0]["country"]["code"].as_str().expect("a country");
            asked.insert(country.to_owned());
            let town = expected[0]["locality"]["name"].as_str();
            let town = town.or(summary.address.locality.as_deref());
            let precisely = [
                (
                    "/compat/precisely/v1/geocode",
                    json!({"addresses": [{"addressLines": [&summary.name], "country": country}]}),
                ),
                (
                    "/compat/precisely/v1/reverse-geocode",
                    json!({"locations": [{"longitude": lon, "latitude": lat}]}),
                ),
            ];
            for (uri, body) in precisely {
                let answered = answer(&router, "POST", uri, body.to_string()).await;
                let address = answered.pointer("/responses/0/results/0/address");
                let address = address.unwrap_or_else(|| panic!("{uri} finds nothing: {answered}"));
                assert_eq!(vendor_town(address), town, "{uri} {}", summary.label);
            }
            for (forward, reverse, areas) in vendors {
                let [searched, located] = [get(forward.clone()).await, get(reverse).await];
                let searched = searched.pointer(areas).expect("a searched house");
                assert_eq!(Some(searched), located.pointer(areas), "{forward}");
                assert_eq!(vendor_town(searched), town, "{forward}");
            }
        }
    }
    assert_eq!(asked, COUNTRIES.map(str::to_owned).into());
}

#[test]
fn a_point_of_the_same_areas_names_what_the_record_near_it_names() {
    let mut compared = 0;
    for (house, [lon, lat]) in records(Layer::Address) {
        let stored = DRAWN.pack.covering_record(house).expect("stored areas");
        for [east, north] in [[0.3, 0.2], [-0.3, 0.2], [0.2, -0.3], [-0.2, -0.3]] {
            let point = [lon + east * STEP, lat + north * STEP];
            let outlines = DRAWN.pack.atoms().covering(point).expect("areas");
            let read = DRAWN.pack.covering_point(point, house).expect("areas");
            for area in &outlines.areas {
                assert!(read.areas.contains(area), "{area} is lost at {point:?}");
            }
            if outlines.areas == stored.areas {
                assert_eq!(read, stored, "{house} at {point:?}");
                compared += 1;
            }
        }
    }
    assert!(compared > HOUSES, "{compared}");
}

#[test]
fn a_point_with_no_record_near_it_names_the_town_a_street_or_poi_there_names() {
    let mut compared = 0;
    for layer in [Layer::Street, Layer::Poi] {
        for (record, point) in records(layer) {
            let stored = DRAWN.pack.covering_record(record).expect("stored areas");
            let read = DRAWN.pack.atoms().covering(point).expect("areas");
            assert_eq!(read.areas, stored.areas);
            let town = read.tier(PlaceLayer::Locality);
            if town.is_some_and(|town| stored.areas.contains(&town)) {
                assert_eq!(town, stored.tier(PlaceLayer::Locality), "{record}");
                assert_eq!(read.basis, stored.basis, "{record}");
                compared += 1;
            }
        }
    }
    assert!(compared > 20, "{compared}");
}

#[test]
fn a_point_loses_no_area_the_record_near_it_filled_in_before() {
    let houses = records(Layer::Address);
    let mut random = SplitMix64(41);
    let (mut filled, mut abroad) = (0, 0);
    for _ in 0..4_000 {
        let point = [COUNTRY_CELLS * COUNTRIES.len(), COUNTRY_CELLS]
            .map(|side| (random.below(2 * side) as f64 + 0.5) * STEP / 2.0);
        let (house, _) = houses[random.below(houses.len())];
        let outlines = DRAWN.pack.atoms().covering(point).expect("areas");
        let stored = DRAWN.pack.covering_record(house).expect("stored areas");
        let read = DRAWN.pack.covering_point(point, house).expect("areas");
        let country = |covering: &Covering| covering.tier(PlaceLayer::Country);
        let is_in_the_same_country =
            country(&outlines).is_none_or(|here| country(&stored) == Some(here));
        abroad += usize::from(!is_in_the_same_country);
        if !is_in_the_same_country {
            assert_eq!(read, outlines, "{house} at {point:?}");
        }
        for tier in PlaceLayer::ALL {
            let before = outlines.tier(tier).or_else(|| {
                let of_the_record = stored.tier(tier);
                of_the_record.filter(|_| is_in_the_same_country)
            });
            assert!(
                before.is_none_or(
                    |area| read.tiers.contains(&Some(area)) || read.areas.contains(&area)
                ),
                "{tier:?} of {house} at {point:?}"
            );
            let is_filled = outlines.tier(tier).is_none() && read.tier(tier).is_some();
            filled += usize::from(is_filled);
        }
        let covers = |area| outlines.areas.contains(&area);
        assert!(
            read.tier(PlaceLayer::Locality).is_some()
                || stored.tier(PlaceLayer::Locality).is_none_or(covers)
                || !is_in_the_same_country,
            "{house} at {point:?}"
        );
    }
    assert!(filled > 100 && abroad > 100, "{filled} {abroad}");
}

#[test]
fn every_listed_area_covers_the_point_or_is_marked_as_near_it() {
    let bounds = drawn_map().areas.into_iter().collect::<BTreeMap<_, _>>();
    let mut random = SplitMix64(43);
    let (mut marked, mut outside) = (0, 0);
    for (house, near) in records(Layer::Address) {
        for _ in 0..32 {
            let point = near.map(|at| at + (random.below(90) as f64 - 44.5) / 200.0 * STEP);
            let covers = |[west, south, east, north]: [usize; 4]| {
                let [west, south, east, north] =
                    [west, south, east, north].map(|side| side as f64 * STEP);
                (west..=east).contains(&point[0]) && (south..=north).contains(&point[1])
            };
            let is_outside = !bounds.values().any(|bounds| covers(*bounds));
            let Some(found) = nearest(point, Some(Layer::Address)) else {
                continue;
            };
            let listed = found.hierarchy;
            for area in &listed {
                let is_marked = area.area.source == Some(AreaSource::Point);
                let drawn = bounds.get(area.area.name.as_str());
                assert_eq!(
                    !is_marked,
                    drawn.is_some_and(|bounds| covers(*bounds)),
                    "{} for {house} at {point:?}",
                    area.area.name
                );
                marked += usize::from(is_marked && drawn.is_some());
            }
            outside += usize::from(is_outside && !listed.is_empty());
        }
    }
    assert!(marked > 50 && outside > 5, "{marked} {outside}");
}

fn cities_that_hold_their_region() -> Map {
    let mut map = Map::default();
    let mut country =
        |west: usize, code: &'static str, areas: &[(&'static str, u8, Tag, [usize; 4])]| {
            let shifted = |[a, south, b, north]: [usize; 4]| [west + a, south, west + b, north];
            map.area(
                shifted([0, 0, 12, 12]),
                &[
                    ("boundary", "administrative"),
                    ("admin_level", "2"),
                    ("ISO3166-1:alpha2", code),
                    ("name", text(format!("Country {code}"))),
                ],
            );
            for &(name, level, tag, bounds) in areas {
                map.area(
                    shifted(bounds),
                    &[
                        ("boundary", "administrative"),
                        ("admin_level", text(level.to_string())),
                        ("name", name),
                        tag,
                    ],
                );
            }
            map.node(
                [(west as f64 + 3.4) * STEP, 3.4 * STEP],
                &[
                    ("addr:housenumber", "1"),
                    ("addr:street", text(format!("{code} Road"))),
                ],
            );
        };
    country(
        0,
        "MC",
        &[
            ("Monaco", 8, ("place", "city"), [1, 1, 9, 9]),
            ("La Rousse", 10, ("ISO3166-2", "MC-LR"), [2, 2, 5, 5]),
        ],
    );
    country(
        20,
        "VE",
        &[
            ("Caracas", 8, ("place", "city"), [1, 1, 11, 9]),
            ("Distrito Capital", 4, ("ISO3166-2", "VE-A"), [1, 1, 7, 9]),
            ("Libertador", 6, ("type", "boundary"), [1, 1, 7, 9]),
        ],
    );
    country(
        40,
        "MK",
        &[
            ("Град Скопје", 6, ("type", "boundary"), [1, 1, 9, 9]),
            ("Општина Центар", 7, ("ISO3166-2", "MK-814"), [2, 2, 5, 5]),
        ],
    );
    map
}

#[test]
fn a_city_around_a_coded_part_of_its_country_is_still_the_town() {
    let drawn = Drawn::new("cities", cities_that_hold_their_region(), None);
    let mut contexts = Contexts::new(&drawn.pack);
    let towns = (0..drawn.pack.manifest().record_count)
        .map(|record| (record, drawn.pack.record_summary(record).expect("record")))
        .filter(|(_, summary)| summary.name.contains(" Road"))
        .map(|(record, summary)| {
            let context = contexts.of(record).expect("context");
            let point = summary.point.expect("point");
            let read = drawn.pack.atoms().covering([point.lon, point.lat]);
            let stored = drawn.pack.covering_record(record).expect("stored areas");
            assert_eq!(read.expect("areas").tiers, stored.tiers, "{}", summary.name);
            let region = context.region.map(|region| region.name);
            let town = context.locality.expect("a town");
            (region.expect("a region"), town.name, town.source)
        })
        .collect::<BTreeSet<_>>();
    let expected = [
        ("La Rousse", "Monaco", AreaSource::Fallback),
        ("Distrito Capital", "Caracas", AreaSource::Fallback),
        ("Општина Центар", "Град Скопје", AreaSource::Fallback),
    ];
    let expected =
        expected.map(|(region, town, source)| (region.to_owned(), town.to_owned(), Some(source)));
    assert_eq!(towns, expected.into());
}

#[test]
fn a_town_mapped_as_a_point_changes_no_country_region_or_mapped_place() {
    for (house, point) in records(Layer::Address) {
        let stored = DRAWN.pack.covering_record(house).expect("stored areas");
        let outlines = DRAWN.pack.atoms().covering(point).expect("areas");
        for tier in PlaceLayer::ALL {
            let expected = outlines.tier(tier);
            let is_fixed = [PlaceLayer::Country, PlaceLayer::Region, PlaceLayer::Place];
            if is_fixed.contains(&tier) {
                assert_eq!(stored.tier(tier), expected, "{tier:?} of record {house}");
            }
        }
    }
}

#[test]
fn a_house_has_one_context_whether_it_is_searched_or_found_at_its_point() {
    for (house, point) in records(Layer::Address) {
        let label = DRAWN.pack.record_summary(house).expect("record").name;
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
        let (nearby, outlines) = found
            .hierarchy
            .iter()
            .partition::<Vec<_>, _>(|area| area.area.source.is_some());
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

        for area in &nearby {
            assert!(!area.tiers.is_empty(), "{cell:?}");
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
        dots += nearby.len();
    }
    assert!(unnamed > 0 && dots > 0, "{unnamed} {dots}");
}

#[test]
fn the_town_of_a_house_is_the_one_it_states_or_the_reason_says_otherwise() {
    let mut stated = 0;
    let houses = records(Layer::Address);
    for (house, _) in &houses {
        let common = {
            let name = DRAWN.pack.record_summary(*house).expect("record").name;
            found(&name).properties.common
        };
        let Some(town) = common.context.locality else {
            continue;
        };
        let source = town.source.expect("a town says where it comes from");
        assert_ne!(source, AreaSource::Point, "{}", common.label);
        if source == AreaSource::Address {
            assert_eq!(common.address.locality.as_deref(), Some(town.name.as_str()));
            stated += 1;
        }
    }
    assert!(stated > houses.len() / 8, "{stated}");
}

#[test]
fn a_bulk_address_file_only_widens_how_far_a_town_point_reaches() {
    let mut random = SplitMix64(31);
    let mut rows = String::from("LON,LAT,NUMBER,STREET,CITY,POSTCODE\n");
    let areas = drawn_map().areas;
    for row in 0..600 {
        let (area, [west, south, east, north]) = areas[random.below(areas.len())];
        let country = COUNTRIES[west / COUNTRY_CELLS];
        let town = if random.coin() {
            area.to_owned()
        } else {
            format!("Dot {country} {}", random.below(DOTS))
        };
        let [x, y] = [
            west + random.below(east - west),
            south + random.below(north - south),
        ]
        .map(|cell| (cell as f64 + 0.4) * STEP);
        rows.push_str(&format!("{x},{y},{row},Bulk Road,{town},\n"));
    }
    let with_a_file = Drawn::new("area-agreement-bulk", drawn_map(), Some(&rows));
    let towns = |drawn: &Drawn| {
        let pack = &drawn.pack;
        let mut contexts = Contexts::new(pack);
        (0..pack.manifest().record_count)
            .map(|record| (pack.record_summary(record).expect("record").id, record))
            .filter(|(id, _)| id.starts_with("osm:"))
            .map(|(id, record)| (id, contexts.of(record).expect("context").locality))
            .map(|(id, town)| (id, town.map(|town| (town.id, town.name, town.source))))
            .collect::<BTreeMap<_, _>>()
    };
    let imported = with_a_file.pack.manifest().record_count - DRAWN.pack.manifest().record_count;
    assert!(imported > 500, "{imported}");
    let before = towns(&DRAWN);
    let changed = towns(&with_a_file)
        .into_iter()
        .filter(|(id, town)| before.get(id) != Some(town))
        .collect::<BTreeMap<_, _>>();
    assert!(!changed.is_empty());
    for (id, town) in changed {
        let (_, name, source) = town.expect("a town");
        assert!(
            name.starts_with("Dot "),
            "{id} shows {name} from {source:?}"
        );
    }
}
