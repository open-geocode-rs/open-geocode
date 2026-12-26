use std::{path::Path, sync::LazyLock};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use geojson::{Geometry, GeometryValue};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::geo::point_geometry;
use crate::{
    batch,
    confidence::{FEATURES, Model},
    http::server::AppState,
    pack::fixture::PackFixture,
    record::context::{AdminContextTuple, RecordContext},
    record::{
        AddressComponents, AddressRecord, Contact, InterpolationAddressComponents,
        InterpolationRange, InterpolationRecord, LocationPrecision, ObjectType, PlaceLayer,
        PlaceRecord, PoiDetails, PoiRecord, Record, SourceProvenance, StreetRecord,
    },
    runtime::build_router,
    test_support::{TempDir, assert_committed},
};

fn assert_example(name: &str, body: &Value) {
    let mut text = serde_json::to_string_pretty(body).expect("answer serializes");
    text.push('\n');
    assert_committed(&format!("responses/{name}.json"), &text);
}

#[tokio::test]
async fn committed_openapi_is_the_served_contract() {
    let document =
        crate::http::openapi::document(&crate::limits::Limits::PATIENT).expect("spec serializes");
    assert_committed("openapi.json", &document);

    let jobs = TempDir::new("contract-openapi");
    let router = served(&CONTRACT, &jobs);
    let response = router
        .oneshot(
            Request::get("/openapi.json")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("router response");
    assert_eq!(response.status(), StatusCode::OK);
    let served = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body");
    assert_eq!(
        String::from_utf8(served.to_vec()).expect("spec is UTF-8"),
        document,
        "/openapi.json differs from the committed contract"
    );
}

#[test]
fn the_contract_survives_a_release_version_bump() {
    let document =
        crate::http::openapi::document(&crate::limits::Limits::PATIENT).expect("spec serializes");
    let value: Value = serde_json::from_str(&document).expect("spec is JSON");
    let mut values = vec![&value];
    while let Some(value) = values.pop() {
        match value {
            Value::Array(items) => values.extend(items),
            Value::Object(fields) => values.extend(fields.values()),
            Value::Number(number) if number.is_f64() => assert!(
                number.as_f64().is_some_and(|float| float.fract() != 0.0),
                "Release Please would rewrite {number} as an integer"
            ),
            _ => {}
        }
    }
    let mut restringified = serde_json::to_string_pretty(&value).expect("re-serializes");
    restringified.push('\n');
    assert_eq!(
        restringified, document,
        "the contract is not a fixed point of parse-then-serialize, so a release \
         would reformat it"
    );
}

#[test]
fn every_schema_reference_resolves() {
    let document =
        crate::http::openapi::document(&crate::limits::Limits::PATIENT).expect("spec serializes");
    let spec: Value = serde_json::from_str(&document).expect("spec is JSON");
    let defined: std::collections::BTreeSet<String> = spec["components"]["schemas"]
        .as_object()
        .expect("components.schemas")
        .keys()
        .cloned()
        .collect();

    let mut referenced = std::collections::BTreeSet::new();
    collect_refs(&spec, &mut referenced);

    let dangling: Vec<_> = referenced.difference(&defined).collect();
    assert!(dangling.is_empty(), "unresolved $ref: {dangling:?}");
    let unused: Vec<_> = defined.difference(&referenced).collect();
    assert!(unused.is_empty(), "schemas nothing points at: {unused:?}");
}

#[test]
fn the_contract_admits_no_nulls() {
    let document =
        crate::http::openapi::document(&crate::limits::Limits::PATIENT).expect("spec serializes");
    assert!(
        !document.contains("\"null\""),
        "the contract still allows a null somewhere"
    );
}

fn collect_refs(value: &Value, found: &mut std::collections::BTreeSet<String>) {
    match value {
        Value::Object(map) => {
            if let Some(Value::String(reference)) = map.get("$ref")
                && let Some(name) = reference.strip_prefix("#/components/schemas/")
            {
                found.insert(name.to_string());
            }
            for item in map.values() {
                collect_refs(item, found);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_refs(item, found);
            }
        }
        _ => {}
    }
}

#[test]
fn committed_audit_columns_are_the_batch_columns() {
    assert_committed(batch::AUDIT_COLUMNS_FILE, &batch::audit_columns_text());
}

static CONTRACT: LazyLock<TempDir> = LazyLock::new(|| {
    let dir = TempDir::new("contract");
    write_pack(&dir);
    dir
});

fn served(pack: &Path, jobs: &Path) -> Router {
    build_router(
        AppState::open(pack, jobs, crate::limits::Limits::PATIENT).expect("open pack"),
        Some(&pack.join("demo")),
        Some(&pack.join("basemap.pmtiles")),
    )
}

#[tokio::test]
async fn atom_reverse_matches_the_uncertainty_contract() {
    let jobs = TempDir::new("contract-reverse-atom");
    let router = served(crate::reverse::atom_tests::border_pack(), &jobs);
    let response = get(&router, "/reverse?lon=0.0001&lat=0.001&accuracy_m=20").await;
    assert_example("reverse-area-evidence", &response);
    assert_eq!(
        response["features"][0]["properties"]["area_evidence"]["locality"]["ambiguous"],
        true
    );
    let (status, error) = get_error(&router, "/reverse?lon=0.0001&lat=0.001&accuracy_m=-1").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["invalid_params"][0]["name"], "accuracy_m");
}

#[tokio::test]
async fn nearest_reverse_reports_area_evidence_once() {
    let jobs = TempDir::new("contract-reverse-nearest-atom");
    let router = served(crate::reverse::atom_tests::border_pack(), &jobs);
    let response = get(
        &router,
        "/reverse?lon=0.0001&lat=0.001&layer=address&radius=100&limit=2&accuracy_m=20",
    )
    .await;
    let features = response["features"].as_array().expect("features");
    assert_eq!(features.len(), 2);
    let first = &features[0]["properties"];
    let second = &features[1]["properties"];
    assert_eq!(first["id"], "osm:node:1");
    assert_eq!(second["id"], "osm:node:2");
    assert_eq!(first["context"]["locality"]["name"], "East Town");
    assert_eq!(second["context"], first["context"]);
    assert_eq!(first["area_evidence"]["locality"]["source"], "atom");
    assert_eq!(first["area_evidence"]["locality"]["ambiguous"], true);
    assert_eq!(second.get("area_evidence"), None);

    let items =
        r#"[{"lon":0.0001,"lat":0.001,"layer":"address","radius":100,"limit":2,"accuracy_m":20}]"#;
    let (status, body) = send_raw(&router, "POST", "/reverse", Some(items)).await;
    assert_eq!(status, StatusCode::OK);
    let batch: Value = serde_json::from_slice(&body).expect("batch response body is JSON");
    assert_eq!(batch["results"][0]["response"], response);
}

#[tokio::test]
async fn a_circle_outside_a_town_can_reach_its_boundary() {
    let jobs = TempDir::new("contract-reverse-outside-town");
    let router = served(crate::reverse::atom_tests::border_pack(), &jobs);
    let path = "/reverse?lon=0.01&lat=-0.0201&layer=country";
    let wide = get(&router, &format!("{path}&accuracy_m=20")).await;
    let properties = &wide["features"][0]["properties"];
    assert_eq!(properties["context"]["country"]["name"], "Testland");
    assert!(properties["context"].get("locality").is_none());
    assert_eq!(
        properties["area_evidence"]["locality"],
        json!({
            "source": "atom",
            "margin_m": null,
            "ambiguous": true,
            "alternatives": [{"id": "osm:way:30", "name": "East Town"}]
        })
    );

    let narrow = get(&router, &format!("{path}&accuracy_m=5")).await;
    let properties = &narrow["features"][0]["properties"];
    assert!(properties["context"].get("locality").is_none());
    assert!(properties["area_evidence"].get("locality").is_none());
}

#[tokio::test]
async fn a_circle_can_reach_a_town_outside_the_cell_coverage() {
    let jobs = TempDir::new("contract-reverse-outside-coverage");
    let router = served(crate::reverse::atom_tests::border_pack(), &jobs);
    let response = get(&router, "/reverse?lon=0.01&lat=0.07203&accuracy_m=20").await;
    let properties = &response["features"][0]["properties"];
    assert_eq!(properties["layer"], "address");
    assert_eq!(properties["address"]["housenumber"], "50");
    assert_eq!(properties["context"]["locality"]["name"], "Seam Village");
    assert_eq!(
        properties["area_evidence"]["locality"],
        json!({
            "source": "atom",
            "margin_m": null,
            "ambiguous": true,
            "alternatives": [{"id": "osm:way:60", "name": "Seam Village"}]
        })
    );
}

#[tokio::test]
async fn responses_match_the_committed_examples() {
    let jobs = TempDir::new("contract-examples");
    let router = served(&CONTRACT, &jobs);

    let address = get(&router, "/geocode?q=10%20King%20Street").await;
    assert_example("geocode-text", &address);
    assert_eq!(address["type"], "FeatureCollection");
    assert_eq!(address["geocoding"]["query"], "10 King Street");
    let top = &address["features"][0];
    assert_eq!(top["geometry"]["coordinates"], json!([-79.0, 43.0]));
    let properties = &top["properties"];
    assert_eq!(properties["layer"], "address");
    assert_eq!(properties["accuracy"], "rooftop");
    assert_eq!(properties["name"], "10 King Street");
    assert_eq!(
        properties["address"],
        json!({
            "housenumber": "10",
            "street": "King Street",
            "street_parts": {"name": "King", "type": "Street"},
            "postcode": "M5V 1A1",
        })
    );
    assert_eq!(
        properties["context"],
        json!({
            "locality": {"id": "osm:relation:3", "name": "Toronto"},
            "region": {"id": "osm:relation:2", "name": "Ontario", "code": "CA-ON"},
            "country": {"id": "osm:relation:1", "name": "Canada", "code": "CA"},
        })
    );
    assert!(properties.get("score").is_none());
    let confidence = properties["confidence"].as_f64().expect("a confidence");
    assert!((0.0..=1.0).contains(&confidence), "{confidence}");
    assert!(properties.get("distance_m").is_none());

    let poi = get(&router, "/places?q=Queen%20Bakery").await;
    assert_example("places", &poi);
    let properties = &poi["features"][0]["properties"];
    assert_eq!(properties["layer"], "poi");
    assert_eq!(properties["name"], "Queen Bakery");
    assert_eq!(properties["category"], "shop:bakery");
    assert_eq!(properties["accuracy"], "centroid");
    let by_id = get(&router, "/places?ids=osm:way:999,osm:way:11,osm:relation:3").await;
    assert_example("places-ids", &by_id);
    let found = by_id["features"]
        .as_array()
        .expect("features")
        .iter()
        .map(|feature| feature["properties"]["id"].as_str().expect("id"))
        .collect::<Vec<_>>();
    assert_eq!(found, ["osm:way:11", "osm:relation:3"]);
    let (status, malformed) = get_error(&router, "/places?ids=11").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(malformed["error_code"], "malformed_parameter");
    let at_limit = ["osm:node:1"; 1000].join(",");
    get(&router, &format!("/places?ids={at_limit}")).await;
    let many = ["osm:node:1"; 1001].join(",");
    let (status, refused) = get_error(&router, &format!("/places?ids={many}")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(refused["error_code"], "limit_too_large");
    assert_eq!(refused["invalid_params"][0]["reason"], "at most 1000 ids");
    let (status, _) = get_error(&router, "/places?ids=osm:node:1&q=x").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let bakery = get(&router, "/geocode?q=Queen%20Bakery").await;
    assert!(
        bakery["features"]
            .as_array()
            .expect("features")
            .iter()
            .all(|feature| feature["properties"]["layer"] != "poi"),
        "{bakery}"
    );
    let (status, both) =
        get_error(&router, "/geocode?q=10%20King%20Street&address=10%20King").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(both["invalid_params"][0]["name"], "q");

    let estimated = get(&router, "/geocode?q=50%20Queen%20Street").await;
    assert_example("geocode-interpolation", &estimated);
    let properties = &estimated["features"][0]["properties"];
    assert_eq!(properties["layer"], "interpolation");
    assert_eq!(properties["accuracy"], "interpolated");
    assert_eq!(properties["name"], "50 Queen Street");
    assert_eq!(properties["address"]["housenumber"], "50");

    let fallback = get(&router, "/geocode?q=99%20Nowhere%20Lane%2C%20Toronto").await;
    assert_example("geocode-fallback", &fallback);
    let properties = &fallback["features"][0]["properties"];
    assert_eq!(properties["fallback"], true);
    assert_eq!(properties["layer"], "locality");
    assert_eq!(properties["name"], "Toronto");
    assert!(
        address["features"][0]["properties"]
            .get("fallback")
            .is_none()
    );

    for (name, uri) in [
        ("geocode-street", "/geocode?q=King%20Street"),
        ("geocode-locality", "/geocode?q=Toronto"),
    ] {
        assert_example(name, &get(&router, uri).await);
    }
    let near = get(
        &router,
        "/geocode?q=King%20Street&focus=-79.0,43.0&bbox=-79.01,42.99,-78.99,43.01",
    )
    .await;
    assert_example("geocode-near", &near);
    assert!(!near["features"].as_array().expect("features").is_empty());
    let far = get(&router, "/geocode?q=King%20Street&bbox=10,10,11,11").await;
    assert_eq!(far["features"], json!([]));
    let (status, crossed) = get_error(&router, "/geocode?q=king&bbox=170,-10,-170,10").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(crossed["error_code"], "invalid_coordinate");
    assert_eq!(crossed["invalid_params"][0]["name"], "bbox");

    let suggestions = get(&router, "/autocomplete?q=Quee").await;
    assert_example("autocomplete", &suggestions);
    assert!(
        !suggestions["features"]
            .as_array()
            .expect("features")
            .is_empty()
    );

    let on_address = get(&router, "/reverse?lon=-79.0&lat=43.0").await;
    assert_example("reverse-address", &on_address);
    assert_eq!(
        on_address["geocoding"]["point"],
        json!({"lon": -79.0, "lat": 43.0})
    );
    let features = on_address["features"].as_array().expect("features");
    let layers = features
        .iter()
        .map(|feature| feature["properties"]["layer"].as_str().expect("layer"))
        .collect::<Vec<_>>();
    assert_eq!(layers, ["address", "locality", "region", "country"]);
    assert_eq!(features[0]["properties"]["id"], "osm:node:10");
    assert!(features[0]["properties"].get("record_id").is_none());
    assert_eq!(
        on_address["geocoding"]["attribution"][0]["licence"],
        "ODbL 1.0"
    );
    assert_eq!(features[0]["properties"]["distance_m"], 0.0);
    assert!(features[1]["properties"].get("distance_m").is_none());
    assert!(features[0]["properties"].get("score").is_none());

    let on_range = get(&router, "/reverse?lon=-79.0102&lat=43.0005").await;
    assert_example("reverse-interpolation", &on_range);
    let properties = &on_range["features"][0]["properties"];
    assert_eq!(properties["accuracy"], "interpolated");
    assert_eq!(
        properties["address"]["housenumber"],
        properties["name"]
            .as_str()
            .expect("name")
            .split(' ')
            .next()
            .expect("number")
    );

    let street_only = get(&router, "/reverse?lon=-79.0&lat=43.0&layer=street").await;
    assert_example("reverse-layer", &street_only);
    let features = street_only["features"].as_array().expect("features");
    assert_eq!(features.len(), 1);
    assert_eq!(features[0]["properties"]["layer"], "street");

    let area_jobs = TempDir::new("contract-reverse-areas");
    let areas = served(crate::reverse::atom_tests::border_pack(), &area_jobs);
    let context_only = get(&areas, "/reverse?lon=0.002&lat=0.003").await;
    assert_example("reverse-areas", &context_only);

    let nothing = get(&router, "/reverse?lon=10.0&lat=10.0").await;
    assert_example("reverse-nothing", &nothing);
    assert_eq!(nothing["features"], json!([]));

    let structured = get(
        &router,
        "/geocode?address=10%20King%20Street&postcode=M5V%201A1",
    )
    .await;
    assert_example("geocode-address", &structured);
    assert_eq!(structured["type"], "FeatureCollection");
    assert_eq!(
        structured["features"].as_array().expect("features").len(),
        1
    );
    assert_eq!(structured["features"][0]["properties"]["layer"], "address");

    let unmatched = get(
        &router,
        "/geocode?address=10%20King%20Street&postcode=V6B%201A1",
    )
    .await;
    assert_example("geocode-nothing", &unmatched);
    assert!(
        unmatched["features"]
            .as_array()
            .expect("features")
            .is_empty()
    );

    let (status, empty_query) = get_error(&router, "/geocode?q=").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_example("error-invalid-query", &empty_query);
    assert_eq!(empty_query["error_code"], "invalid_query");
    assert_eq!(empty_query["type"], "about:blank");
    assert_eq!(empty_query["request_id"], "contract-example");
    assert!(empty_query.get("instance").is_none());

    let (status, out_of_range) = get_error(&router, "/reverse?lon=-79&lat=999").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_example("error-invalid-coordinate", &out_of_range);
    assert_eq!(out_of_range["error_code"], "invalid_coordinate");
    assert_eq!(out_of_range["invalid_params"][0]["name"], "lat");

    let (status, unknown_layer) = get_error(&router, "/geocode?q=king&layer=bogus").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_example("error-malformed-parameter", &unknown_layer);
    assert_eq!(unknown_layer["error_code"], "malformed_parameter");

    let (status, bad_country) = get_error(&router, "/geocode?q=king&country=Canada").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(bad_country["error_code"], "malformed_parameter");
    assert_eq!(bad_country["invalid_params"][0]["name"], "country");

    let elsewhere = get(&router, "/geocode?q=king&country=FR").await;
    assert_eq!(
        elsewhere["features"].as_array().expect("features").len(),
        0,
        "a country the Pack does not hold answers with no features"
    );
    for uri in [
        "/places?q=Queen%20Bakery",
        "/autocomplete?q=Queen%20Bak",
        "/autocomplete?q=10%20King",
    ] {
        let found = get(&router, &format!("{uri}&country=CA")).await;
        assert_eq!(
            found["features"].as_array().expect("features").len(),
            1,
            "{uri}"
        );
        let elsewhere = get(&router, &format!("{uri}&country=FR")).await;
        assert_eq!(elsewhere["features"], json!([]), "{uri}");
    }

    let unfiltered = get(&router, "/geocode?q=king").await;
    let mut filtered = get(&router, "/geocode?q=king&country=CA").await;
    for feature in filtered["features"].as_array_mut().expect("features") {
        let matched = feature["properties"]["match"]
            .as_object_mut()
            .expect("a match");
        assert_eq!(matched.remove("country"), Some(json!("matched")));
    }
    assert_eq!(unfiltered["features"], filtered["features"]);
}

#[derive(serde::Deserialize)]
struct RawResult {
    status: u16,
    response: Option<Box<serde_json::value::RawValue>>,
    error: Option<Box<serde_json::value::RawValue>>,
}

#[derive(serde::Deserialize)]
struct RawBatch {
    results: Vec<RawResult>,
}

#[tokio::test]
async fn batch_results_are_their_get_answers() {
    let jobs = TempDir::new("contract-batch");
    let router = served(&CONTRACT, &jobs);

    let batches = [
        (
            "/geocode",
            "country=CA",
            json!([
                {"id": "row-1", "address": "10 King Street", "postcode": "M5V 1A1"},
                {"address": "10 King Street", "postcode": "V6B 1A1"},
                {"id": "row-3", "address": "50 Queen Street", "locality": "Toronto"},
                {"address": "10 King Street", "country": "FR"},
                {"address": ""},
                {"address": "10 King Street", "layer": "bogus"},
                {"address": "10 King Street", "limit": 51},
            ]),
        ),
        (
            "/places",
            "country=CA",
            json!([
                {"id": "row-1", "ids": "osm:way:999,osm:way:11,osm:relation:3"},
                {"id": "row-2", "q": "Queen Bakery"},
                {"ids": "11"},
                {"ids": "osm:way:11", "q": "Queen Bakery"},
                {"ids": ""},
                {"q": ""},
                {"q": "Queen Bakery", "country": "FR"},
                {"q": "Queen Bakery", "limit": 51},
                {},
            ]),
        ),
        (
            "/reverse",
            "",
            json!([
                {"lon": -79.0, "lat": 43.0},
                {"lon": -79.0102, "lat": 43.0005},
                {"lon": "-79.2", "lat": "43.2"},
                {"lon": 10.0, "lat": 10.0},
                {"lon": -79, "lat": 999},
                {"lat": 43.0},
            ]),
        ),
    ];

    for (route, shared, items) in batches {
        let uri = if shared.is_empty() {
            route.to_string()
        } else {
            format!("{route}?{shared}")
        };
        let body = items.to_string();
        let (status, post) = send_raw(&router, "POST", &uri, Some(&body)).await;
        assert_eq!(status, StatusCode::OK, "POST {uri}");
        let (_, query) = send_raw(&router, "QUERY", &uri, Some(&body)).await;
        assert_eq!(post, query, "QUERY and POST {uri} answer differently");

        let batch: RawBatch = serde_json::from_slice(&post).expect("batch is JSON");
        let items = items.as_array().expect("items");
        assert_eq!(batch.results.len(), items.len());
        for (item, result) in items.iter().zip(&batch.results) {
            let get_uri = format!("{route}?{}", get_query(shared, item));
            let (status, answer) = send_raw(&router, "GET", &get_uri, None).await;
            assert_eq!(result.status, status.as_u16(), "GET {get_uri}");
            let batched = match (&result.response, &result.error) {
                (Some(response), None) if status == StatusCode::OK => response,
                (None, Some(error)) if status != StatusCode::OK => error,
                _ => panic!("{get_uri}: a result holds its answer or its error, not both"),
            };
            assert_eq!(
                batched.get(),
                std::str::from_utf8(&answer).expect("UTF-8"),
                "the batch answers GET {get_uri} differently"
            );
        }
    }

    let (_, example) = send_raw(
        &router,
        "POST",
        "/geocode?country=CA",
        Some(
            &json!([
                {"id": "row-1", "address": "10 King Street", "postcode": "M5V 1A1"},
                {"id": "row-2", "address": ""},
            ])
            .to_string(),
        ),
    )
    .await;
    let example: Value = serde_json::from_slice(&example).expect("batch is JSON");
    assert_example("batch-geocode", &example);
    batch_schemas_match_the_rendered_body(&example);
}

fn batch_schemas_match_the_rendered_body(batch: &Value) {
    let document =
        crate::http::openapi::document(&crate::limits::Limits::PATIENT).expect("spec serializes");
    let spec: Value = serde_json::from_str(&document).expect("spec is JSON");
    let documented = |schema: &str| -> std::collections::BTreeSet<String> {
        spec["components"]["schemas"][schema]["properties"]
            .as_object()
            .unwrap_or_else(|| panic!("{schema} has no properties"))
            .keys()
            .cloned()
            .collect()
    };
    let sent = |value: &Value| -> std::collections::BTreeSet<String> {
        value.as_object().expect("object").keys().cloned().collect()
    };
    assert!(sent(batch).is_subset(&documented("ForwardBatch")));
    assert!(sent(&batch["summary"]).is_subset(&documented("BatchSummary")));
    let results = batch["results"].as_array().expect("results");
    for result in results {
        let undocumented: Vec<_> = sent(result)
            .difference(&documented("ForwardResult"))
            .cloned()
            .collect();
        assert!(
            undocumented.is_empty(),
            "a batch result sends members the contract does not describe: {undocumented:?}"
        );
    }
    assert_eq!(documented("ForwardResult"), documented("ReverseResult"));
}

fn get_query(shared: &str, item: &Value) -> String {
    let own = item
        .as_object()
        .expect("item")
        .iter()
        .map(|(name, value)| {
            let text = match value {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            (name.clone(), text)
        })
        .collect::<Vec<_>>();
    let mut pairs: Vec<(String, String)> = serde_urlencoded::from_str(shared).expect("shared");
    pairs.retain(|(name, _)| !own.iter().any(|(given, _)| given == name));
    pairs.extend(own);
    serde_urlencoded::to_string(pairs).expect("query string")
}

async fn send_raw(
    router: &Router,
    method: &str,
    uri: &str,
    body: Option<&str>,
) -> (StatusCode, Vec<u8>) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("x-request-id", "contract-example");
    if body.is_some() {
        request = request.header(axum::http::header::CONTENT_TYPE, "application/json");
    }
    let response = router
        .clone()
        .oneshot(
            request
                .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
                .expect("request"),
        )
        .await
        .expect("router response");
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body");
    (status, body.to_vec())
}

async fn get_error(router: &Router, uri: &str) -> (StatusCode, Value) {
    let response = router
        .clone()
        .oneshot(
            Request::get(uri)
                .header("x-request-id", "contract-example")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("router response");
    let status = response.status();
    assert_eq!(
        response
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/problem+json"),
        "{uri} should be served as a problem document"
    );
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body");
    (
        status,
        serde_json::from_slice(&body).expect("problem is JSON"),
    )
}

async fn get(router: &Router, uri: &str) -> Value {
    let response = router
        .clone()
        .oneshot(Request::get(uri).body(Body::empty()).expect("request"))
        .await
        .expect("router response");
    assert_eq!(response.status(), StatusCode::OK, "{uri}");
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body");
    serde_json::from_slice(&body).expect("response body is JSON")
}

fn write_pack(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
    let mut writer = PackFixture::create(dir).expect("writer");
    let mut areas = Vec::new();
    let mut place = |writer: &mut PackFixture, layer, name: &str, id| {
        let area = PlaceRecord {
            alt_names: Vec::new(),
            name: name.to_string(),
            place_type: "admin_level:8".to_string(),
            geometry: point_geometry(-79.0, 43.0),
            source: SourceProvenance::osm(ObjectType::Relation, id),
            prominence: Default::default(),
            wikidata: None,
        };
        writer.add_area(layer, area, &mut areas).expect("place")
    };
    let country = place(&mut writer, PlaceLayer::Country, "Canada", 1);
    let region = place(&mut writer, PlaceLayer::Region, "Ontario", 2);
    let locality = place(&mut writer, PlaceLayer::Locality, "Toronto", 3);
    writer.set_country_codes(
        [(
            country,
            crate::country::CountryCode::parse("CA").expect("code"),
        )]
        .into_iter()
        .collect(),
    );
    writer.set_subdivision_codes([(region, "CA-ON".to_string())].into_iter().collect());
    writer.set_extents(vec![
        (
            country,
            crate::geo::Extent::from_sides([
                -1_410_027_000,
                416_765_000,
                -523_231_000,
                833_362_000,
            ]),
        ),
        (
            region,
            crate::geo::Extent::from_sides([-951_537_000, 416_765_000, -743_199_000, 568_593_000]),
        ),
        (
            locality,
            crate::geo::Extent::from_sides([-796_392_727, 435_796_082, -791_132_193, 438_554_425]),
        ),
    ]);
    writer.set_timezones(vec!["America/Toronto".to_string()], vec![(locality, 0)]);
    let context = Some(RecordContext {
        admin_context: AdminContextTuple::from_tiers([
            (PlaceLayer::Country, country),
            (PlaceLayer::Region, region),
            (PlaceLayer::Locality, locality),
        ]),
        outer_only: false,
        ..Default::default()
    });
    let king = AddressComponents {
        block_number_len: None,
        areas: Vec::new(),
        number: "10".to_string(),
        street: Some("King Street".to_string()),
        place: None,
        unit: None,
        locality: None,
        region: None,
        postcode: Some("M5V 1A1".to_string()),
        country: None,
    };
    writer
        .add(
            &AddressRecord {
                building: None,
                access: Vec::new(),
                disputed: false,
                street_postcodes: Vec::new(),
                address: king.clone(),
                geometry: point_geometry(-79.0, 43.0),
                location_precision: LocationPrecision::Point,
                source: SourceProvenance::osm(ObjectType::Node, 10),
            }
            .into(),
            context.clone(),
        )
        .expect("address");
    writer
        .add(
            &PoiRecord {
                alt_names: Vec::new(),
                name: "Queen Bakery".to_string(),
                category: "shop:bakery".to_string(),
                address: Some(AddressComponents {
                    number: "12".to_string(),
                    ..king
                }),
                geometry: point_geometry(-79.005, 43.0),
                location_precision: LocationPrecision::Centroid,
                source: SourceProvenance::osm(ObjectType::Way, 11),
                prominence: Default::default(),
                wikidata: None,
                brand: None,
                details: PoiDetails {
                    contact: Contact::stated(
                        Some("+1 416-555-0111".to_string()),
                        Some("https://queenbakery.example/".to_string()),
                        Some("hello@queenbakery.example".to_string()),
                    ),
                    opening_hours: Some("Mo-Fr 07:00-18:00; Sa 08:00-14:00".to_string()),
                    extent: Some(crate::geo::Extent::from_sides([
                        -790_051_000,
                        429_999_200,
                        -790_049_000,
                        430_000_800,
                    ])),
                    access: vec![crate::geo::Entrance {
                        at_e7: [-790_050_000, 429_999_200],
                        kind: "main".to_string(),
                    }],
                    cuisine: vec!["coffee_shop".to_string()],
                }
                .kept(),
                gers_aliases: Vec::new(),
                aliases: Vec::new(),
            }
            .into(),
            context.clone(),
        )
        .expect("poi");
    writer
        .add(
            &StreetRecord {
                language_names: Vec::new(),
                other_ways: Default::default(),
                road_class: crate::record::RoadClass::Residential,
                alt_names: Vec::new(),
                locality: None,
                name: "King Street".to_string(),
                geometry: line(-79.0, 43.0, -79.0, 43.001),
                representative_point: [-79.0, 43.0005],
                source: SourceProvenance::osm(ObjectType::Way, 12),
            }
            .into(),
            context.clone(),
        )
        .expect("street");
    writer
        .add(
            &InterpolationRecord {
                address: InterpolationAddressComponents {
                    street: Some("Queen Street".to_string()),
                    place: None,
                    locality: Some("Toronto".to_string()),
                    region: None,
                    postcode: None,
                    country: None,
                },
                interpolation: InterpolationRange {
                    kind: "even".to_string(),
                    start: 2,
                    end: 98,
                    step: 2,
                },
                anchor_node_ids: [2, 98],
                geometry: line(-79.01, 43.0, -79.01, 43.001),
                representative_point: [-79.01, 43.0005],
                source: SourceProvenance::osm(ObjectType::Way, 13),
            }
            .into(),
            context,
        )
        .expect("interpolation");
    writer.finish().expect("finish");
    let pack = crate::pack::Reader::open(dir).expect("pack");
    let mut weights = [0.0; FEATURES];
    weights[..CONTRACT_WEIGHTS.len()].copy_from_slice(&CONTRACT_WEIGHTS);
    Model::new(weights, Default::default())
        .save(&pack)
        .expect("confidence model");
}

const CONTRACT_WEIGHTS: [f64; 23] = [
    1.5, -1.0, -1.5, -0.8, -1.5, -1.0, -0.7, -2.0, -1.5, 0.8, -2.5, -0.2, 0.5, -2.0, -0.3, 1.0,
    -1.5, 0.3, -0.3, -1.0, -0.6, 1.2, -1.5,
];

fn line(from_lon: f64, from_lat: f64, to_lon: f64, to_lat: f64) -> Geometry {
    Geometry::new(GeometryValue::LineString {
        coordinates: vec![vec![from_lon, from_lat].into(), vec![to_lon, to_lat].into()],
    })
}

fn write_geneva_pack(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
    let mut writer = PackFixture::create(dir).expect("writer");
    let mut place = |layer, name: &str, alt_names: &[&str], id, context| {
        writer
            .add(
                &Record::Place(
                    layer,
                    PlaceRecord {
                        alt_names: alt_names.iter().map(|name| (*name).to_string()).collect(),
                        name: name.to_string(),
                        place_type: "admin_level:8".to_string(),
                        geometry: point_geometry(6.14, 46.2),
                        source: SourceProvenance::osm(ObjectType::Relation, id),
                        prominence: Default::default(),
                        wikidata: None,
                    },
                ),
                context,
            )
            .expect("place")
    };
    let country = place(
        PlaceLayer::Country,
        "Schweiz/Suisse/Svizzera/Svizra",
        &["Schweiz", "Suisse", "Svizzera"],
        51_701,
        None,
    );
    let locality = place(
        PlaceLayer::Locality,
        "Genève",
        &["Genf", "Ginevra"],
        1_685_488,
        Some(RecordContext {
            admin_context: AdminContextTuple::from_tiers([(PlaceLayer::Country, country)]),
            outer_only: false,
            zone: None,
            enclosing: Vec::new(),
        }),
    );
    let names = |pairs: &[(&str, &str)]| {
        pairs
            .iter()
            .map(|(code, name)| ((*code).to_string(), (*name).to_string()))
            .collect::<Vec<_>>()
    };
    writer.set_language_names(
        [
            (
                country,
                names(&[("de", "Schweiz"), ("fr", "Suisse"), ("it", "Svizzera")]),
            ),
            (
                locality,
                names(&[("de", "Genf"), ("fr", "Genève"), ("it", "Ginevra")]),
            ),
        ]
        .into_iter()
        .collect(),
    );
    writer.set_country_codes(
        [(
            country,
            crate::country::CountryCode::parse("CH").expect("code"),
        )]
        .into_iter()
        .collect(),
    );
    let context = Some(RecordContext {
        admin_context: AdminContextTuple::from_tiers([
            (PlaceLayer::Country, country),
            (PlaceLayer::Locality, locality),
        ]),
        outer_only: false,
        zone: None,
        enclosing: Vec::new(),
    });
    writer
        .add(
            &AddressRecord {
                building: None,
                access: Vec::new(),
                disputed: false,
                street_postcodes: Vec::new(),
                address: AddressComponents {
                    block_number_len: None,
                    areas: Vec::new(),
                    number: "1".to_string(),
                    street: Some("Rue du Rhône".to_string()),
                    place: None,
                    unit: None,
                    locality: None,
                    region: None,
                    postcode: Some("1204".to_string()),
                    country: None,
                },
                geometry: point_geometry(6.145, 46.203),
                location_precision: LocationPrecision::Point,
                source: SourceProvenance::osm(ObjectType::Node, 20),
            }
            .into(),
            context,
        )
        .expect("address");
    writer.finish().expect("finish");
}

#[tokio::test]
async fn a_hierarchy_is_listed_unless_refused_and_typed_text_must_ask_for_it() {
    let dir = TempDir::new("hierarchy");
    write_pack(&dir.join("pack"));
    let router = served(&dir.join("pack"), &dir.join("jobs"));
    for (uri, listed) in [
        ("/geocode?q=10%20King%20Street", true),
        ("/geocode?q=10%20King%20Street&hierarchy=false", false),
        ("/reverse?lon=-79&lat=43", true),
        ("/reverse?lon=-79&lat=43&hierarchy=false", false),
        ("/autocomplete?q=10%20King", false),
        ("/autocomplete?q=10%20King&hierarchy=true", true),
    ] {
        let answer = get(&router, uri).await;
        let properties = &answer["features"][0]["properties"];
        assert!(
            properties["context"]["locality"].is_object(),
            "{uri}: {answer}"
        );
        let hierarchy = properties["hierarchy"].as_array();
        assert_eq!(hierarchy.is_some(), listed, "{uri}: {answer}");
    }
}

#[tokio::test]
async fn lang_names_results_and_areas_in_the_languages_asked() {
    let dir = TempDir::new("geneva");
    write_geneva_pack(&dir.join("pack"));
    let router = served(&dir.join("pack"), &dir.join("jobs"));

    let local = get(&router, "/places?ids=osm:relation:1685488").await;
    let city = &local["features"][0]["properties"];
    assert_eq!(city["name"], "Genève");
    assert!(city.get("translations").is_none());

    let german = get(&router, "/places?ids=osm:relation:1685488&lang=de").await;
    let city = &german["features"][0]["properties"];
    assert_eq!(city["name"], "Genf");
    assert_eq!(city["context"]["country"]["name"], "Schweiz");
    assert!(city.get("translations").is_none());

    let both = get(&router, "/places?ids=osm:relation:1685488&lang=fr,de").await;
    assert_example("places-lang", &both);
    let city = &both["features"][0]["properties"];
    assert_eq!(city["name"], "Genève");
    assert_eq!(city["translations"], json!({"de": "Genf"}));
    assert_eq!(city["context"]["country"]["name"], "Suisse");
    assert_eq!(
        city["context"]["country"]["translations"],
        json!({"de": "Schweiz"})
    );

    let romansh = get(&router, "/places?ids=osm:relation:1685488&lang=rm,ja").await;
    let city = &romansh["features"][0]["properties"];
    assert_eq!(city["name"], "Genève");
    assert!(city.get("translations").is_none());
    assert_eq!(
        city["context"]["country"]["name"],
        "Schweiz/Suisse/Svizzera/Svizra"
    );

    let swiss = get(&router, "/places?ids=osm:relation:1685488&lang=de-CH,DE-ch").await;
    let city = &swiss["features"][0]["properties"];
    assert_eq!(city["name"], "Genf");
    assert!(city.get("translations").is_none());

    let address = get(&router, "/geocode?q=1%20Rue%20du%20Rh%C3%B4ne&lang=it,de").await;
    let context = &address["features"][0]["properties"]["context"];
    assert_eq!(context["locality"]["name"], "Ginevra");
    assert_eq!(context["locality"]["translations"], json!({"de": "Genf"}));

    let suggested = get(&router, "/autocomplete?q=1%20Rue%20du%20Rh&lang=de").await;
    assert_eq!(
        suggested["features"][0]["properties"]["context"]["locality"]["name"],
        "Genf"
    );

    let reverse = get(&router, "/reverse?lon=6.145&lat=46.203&lang=de").await;
    assert_eq!(
        reverse["features"][0]["properties"]["context"]["locality"]["name"],
        "Genf"
    );

    for uri in [
        "/geocode?q=Rue&lang=german",
        "/places?q=Rue&lang=d3",
        "/reverse?lon=6.1&lat=46.2&lang=de,x",
        "/autocomplete?q=Rue&lang=de-",
    ] {
        let (status, problem) = get_error(&router, uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
        assert_eq!(problem["invalid_params"][0]["name"], "lang", "{uri}");
    }

    let body = json!([
        {"ids": "osm:relation:1685488", "lang": "de"},
        {"ids": "osm:relation:1685488"},
        {"ids": "osm:relation:1685488", "lang": "d3"},
    ])
    .to_string();
    let (status, answer) = send_raw(&router, "QUERY", "/places", Some(&body)).await;
    assert_eq!(status, StatusCode::OK);
    let answer: Value = serde_json::from_slice(&answer).expect("batch is JSON");
    let results = &answer["results"];
    assert_eq!(
        results[0]["response"]["features"][0]["properties"]["name"],
        "Genf"
    );
    assert_eq!(
        results[1]["response"]["features"][0]["properties"]["name"],
        "Genève"
    );
    assert_eq!(results[2]["error"]["invalid_params"][0]["name"], "lang");
}
