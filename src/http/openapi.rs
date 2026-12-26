use axum::{
    extract::State,
    http::{HeaderValue, header},
    response::{IntoResponse, Response},
};
use serde_json::{Map, Value};
use utoipa::OpenApi;

use crate::{
    api::{
        Accuracy, Address, Attribution, Common, Context, ContextArea, FeatureCollectionType,
        FeatureType, ForwardCollection, ForwardFeature, ForwardGeocoding, ForwardProperties,
        HierarchyArea, HierarchySource, LonLat, Point, PointType, ReverseCollection,
        ReverseFeature, ReverseGeocoding, ReverseProperties, Source, Version,
    },
    http::batch,
    http::server::AppState,
    limits::Limits,
    record::{AccessPoint, Brand, Contact, Layer, RoadClass},
};

pub(crate) const PROBLEM_JSON: &str = "application/problem+json";

const REQUEST_ID_HEADER: &str = "X-Request-Id";

#[derive(OpenApi)]
#[openapi(
    info(
        title = "open-geocode",
        description = "Forward, autocomplete and reverse geocoding of addresses, \
                       served from a Pack built from OpenStreetMap and OpenAddresses.\n\n\
                       Every response is a GeoJSON FeatureCollection. Forward results \
                       carry a `confidence` when the Pack is calibrated. \
                       Reverse results carry a `distance_m`.\n\n\
                       Errors are RFC 9457 problem documents (`application/problem+json`). \
                       Branch on `error_code`. `title` and `detail` are prose and may change.",
        license(name = "Apache-2.0", identifier = "Apache-2.0"),
    ),
    servers(
        (url = "http://127.0.0.1:8080",
         description = "Local server on the default address."),
    ),
    paths(
        crate::http::server::places,
        crate::http::server::places_batch,
        crate::http::server::autocomplete,
        crate::http::server::geocode,
        crate::http::server::geocode_batch,
        crate::http::server::reverse,
        crate::http::server::reverse_batch,
        crate::http::jobs::create,
        crate::http::jobs::status,
        crate::http::jobs::results,
        crate::http::jobs::cancel,
        crate::http::jobs::delete,
        crate::http::health::healthz,
        crate::http::health::readyz,
        crate::http::version::version,
        openapi_json,
    ),
    components(schemas(
        ForwardCollection,
        ReverseCollection,
        ForwardFeature,
        ReverseFeature,
        ForwardProperties,
        ReverseProperties,
        Common,
        ForwardGeocoding,
        ReverseGeocoding,
        FeatureCollectionType,
        FeatureType,
        Point,
        PointType,
        LonLat,
        Version,
        Attribution,
        Accuracy,
        Address,
        Context,
        ContextArea,
        HierarchyArea,
        HierarchySource,
        Source,
        RoadClass,
        Brand,
        Contact,
        AccessPoint,
        Problem,
        GeocodeItem,
        PlacesItem,
        ReverseItem,
        ForwardBatch,
        ForwardResult,
        ReverseBatch,
        ReverseResult,
        BatchSummary,
    )),
    tags(
        (name = "Geocoding", description = "Geocode addresses and points."),
        (name = "Jobs", description = "Geocode a whole file, streamed back as it uploads."),
        (name = "Operations", description = "Health checks, the server and Pack versions, and the OpenAPI document."),
    ),
)]
pub(crate) struct ApiDoc;

/// Error response, an RFC 9457 problem document.
#[derive(utoipa::ToSchema)]
#[schema(as = Problem, title = "Problem")]
#[expect(dead_code, reason = "the type only shapes the OpenAPI document")]
pub(crate) struct Problem {
    /// URI identifying the problem type. Currently always `about:blank`.
    #[schema(example = "about:blank")]
    pub r#type: String,
    /// Name of the HTTP status. Do not branch on it.
    #[schema(example = "Bad Request")]
    pub title: String,
    #[schema(example = 400, minimum = 400, maximum = 599)]
    pub status: u16,
    /// Human-readable explanation. Absent on `500` errors.
    #[schema(example = "q must not be empty")]
    pub detail: Option<String>,
    /// Stable error code. Branch on this.
    pub error_code: ErrorCode,
    /// ID the request is logged under. Include it in bug reports.
    #[schema(example = "01JA7Q2K3M4N5P6Q7R8S9T0V1W")]
    pub request_id: Option<String>,
    /// Rejected parameters. Present only when the error is about
    /// parameters.
    pub invalid_params: Option<Vec<InvalidParam>>,
}

/// Stable error code.
#[derive(utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
#[expect(dead_code, reason = "the type only shapes the OpenAPI document")]
pub(crate) enum ErrorCode {
    /// `q` was empty, too long, or could not be parsed as a query.
    InvalidQuery,
    /// `lon` or `lat` was missing or outside its range, or `focus` or
    /// `bbox` named a point outside it.
    InvalidCoordinate,
    /// `limit` was above the maximum for the route.
    LimitTooLarge,
    /// A parameter was the wrong type, or named a value that does not exist
    /// — an unknown `layer`, for instance.
    MalformedParameter,
    /// A batch body was not a JSON array of objects.
    MalformedBody,
    /// No such route.
    NotFound,
    /// The route exists but does not take this method. The `Allow` header
    /// lists the ones it does.
    MethodNotAllowed,
    /// A batch held more items than the server allows.
    TooManyItems,
    /// A batch body was over its cap.
    BodyTooLarge,
    /// A batch body was not sent as `application/json`.
    UnsupportedMediaType,
    /// Something failed inside the server. The cause is in the logs under
    /// `request_id`, never in the body.
    InternalError,
    /// The server could not start the lookup soon enough, runs as many batches
    /// or jobs as it allows, or holds as many job results as it keeps. Retry
    /// after the `Retry-After` header's seconds.
    Busy,
    /// The lookup ran past the server's lookup timeout and stopped. It takes
    /// as long the next time, so a retry does not help.
    Timeout,
    /// The Pack was built before it held what the request needs, such as
    /// the id catalogue `/places?ids=` reads. Rebuild the Pack.
    PackOutdated,
}

/// A rejected parameter.
#[derive(utoipa::ToSchema)]
#[expect(dead_code, reason = "the type only shapes the OpenAPI document")]
pub(crate) struct InvalidParam {
    /// Parameter name.
    #[schema(example = "limit")]
    pub name: String,
    /// Why it was rejected.
    #[schema(example = "must be at most 50")]
    pub reason: String,
}

/// One item of a `/geocode` batch: `GET /geocode`'s parameters and an `id`.
///
/// Every field is optional here because the request's query string may give
/// it for all items. `address` must come from one or the other.
#[derive(utoipa::ToSchema)]
#[expect(dead_code, reason = "the type only shapes the OpenAPI document")]
pub(crate) struct GeocodeItem {
    /// Echoed in this item's result, to match it up.
    #[schema(example = "row-1", max_length = 128)]
    pub id: Option<String>,
    /// The address as free text. Give `q` or the address fields, not both; a
    /// field sent empty counts as given.
    #[schema(example = "10 King Street, Toronto", max_length = 256)]
    pub q: Option<String>,
    /// The street address on its own: house number and street, without the
    /// town or postcode.
    #[schema(example = "10 King Street", min_length = 1, max_length = 256)]
    pub address: Option<String>,
    /// The town or city the address is in.
    #[schema(example = "Toronto", max_length = 256)]
    pub locality: Option<String>,
    /// The state, province or region.
    #[schema(example = "Ontario", max_length = 256)]
    pub region: Option<String>,
    #[schema(example = "M5V 1A1", max_length = 256)]
    pub postcode: Option<String>,
    /// How many candidates to consider before picking the best.
    #[schema(minimum = 0, maximum = 50)]
    pub limit: Option<usize>,
    pub layer: Option<Layer>,
    /// ISO 3166-1 alpha-2 codes, comma-separated.
    #[schema(example = "CA")]
    pub country: Option<String>,
}

/// One item of a `/places` batch: `GET /places`' parameters and an `id`.
///
/// Every field is optional here because the request's query string may give
/// it for all items. `q` or `ids` must come from one or the other.
#[derive(utoipa::ToSchema)]
#[expect(dead_code, reason = "the type only shapes the OpenAPI document")]
pub(crate) struct PlacesItem {
    /// Echoed in this item's result, to match it up.
    #[schema(example = "row-1", max_length = 128)]
    pub id: Option<String>,
    /// Name of the place, with where it is when known. Give `q` or `ids`,
    /// not both; one sent empty counts as given.
    #[schema(example = "Rijksmuseum Amsterdam", max_length = 256)]
    pub q: Option<String>,
    /// Comma-separated stable ids, at most the server's batch item limit
    /// (1000 by default), checked for this item alone.
    #[schema(example = "osm:node:1383955044")]
    pub ids: Option<String>,
    /// Maximum number of results. `0`, the default, lets the server choose.
    #[schema(minimum = 0, maximum = 50)]
    pub limit: Option<usize>,
    /// ISO 3166-1 alpha-2 codes, comma-separated.
    #[schema(example = "NL")]
    pub country: Option<String>,
    /// Point to prefer results near, as `lon,lat`.
    #[schema(example = "4.88,52.36")]
    pub focus: Option<String>,
    /// `min_lon,min_lat,max_lon,max_lat`.
    #[schema(example = "4.73,52.28,5.07,52.43")]
    pub bbox: Option<String>,
}

/// One item of a `/reverse` batch: `GET /reverse`'s parameters and an `id`.
///
/// `lon` and `lat` may come from the request's query string instead, for
/// every item.
#[derive(utoipa::ToSchema)]
#[expect(dead_code, reason = "the type only shapes the OpenAPI document")]
pub(crate) struct ReverseItem {
    /// Echoed in this item's result, to match it up.
    #[schema(example = "row-1", max_length = 128)]
    pub id: Option<String>,
    #[schema(example = -79.3832, minimum = -180.0, maximum = 180.0)]
    pub lon: Option<f64>,
    #[schema(example = 43.6532, minimum = -90.0, maximum = 90.0)]
    pub lat: Option<f64>,
    pub layer: Option<Layer>,
    /// How far to look for the nearest address, street or place, in metres.
    #[schema(example = 150, minimum = 0.0, maximum = 1000.0)]
    pub radius: Option<f64>,
    /// Point uncertainty in metres used to report ambiguous areas.
    #[schema(example = 20, minimum = 0.0, maximum = 1000.0)]
    pub accuracy_m: Option<f64>,
}

/// A forward batch's answer: one result per item, in input order.
///
/// Mirrors the body `http::batch` renders, as [`Problem`] mirrors its own;
/// the contract tests hold the two together.
#[derive(utoipa::ToSchema)]
#[expect(dead_code, reason = "the type only shapes the OpenAPI document")]
pub(crate) struct ForwardBatch {
    pub results: Vec<ForwardResult>,
    pub summary: BatchSummary,
}

/// One item's result: `response` when it succeeded, `error` when it failed.
#[derive(utoipa::ToSchema)]
#[expect(dead_code, reason = "the type only shapes the OpenAPI document")]
pub(crate) struct ForwardResult {
    /// The item's `id`, when it sent one.
    pub id: Option<String>,
    /// The status `GET` would have answered this item with.
    #[schema(example = 200)]
    pub status: u16,
    /// Exactly what `GET` returns for this item.
    pub response: Option<ForwardCollection>,
    /// Exactly the Problem `GET` would return for this item.
    pub error: Option<Problem>,
}

/// A reverse batch's answer: one result per item, in input order.
#[derive(utoipa::ToSchema)]
#[expect(dead_code, reason = "the type only shapes the OpenAPI document")]
pub(crate) struct ReverseBatch {
    pub results: Vec<ReverseResult>,
    pub summary: BatchSummary,
}

/// One item's result: `response` when it succeeded, `error` when it failed.
#[derive(utoipa::ToSchema)]
#[expect(dead_code, reason = "the type only shapes the OpenAPI document")]
pub(crate) struct ReverseResult {
    /// The item's `id`, when it sent one.
    pub id: Option<String>,
    /// The status `GET` would have answered this item with.
    #[schema(example = 200)]
    pub status: u16,
    /// Exactly what `GET` returns for this item.
    pub response: Option<ReverseCollection>,
    /// Exactly the Problem `GET` would return for this item.
    pub error: Option<Problem>,
}

/// How a batch went.
#[derive(utoipa::ToSchema)]
#[expect(dead_code, reason = "the type only shapes the OpenAPI document")]
pub(crate) struct BatchSummary {
    pub total: usize,
    /// Items answered with a 200.
    pub succeeded: usize,
    /// Items answered with an error.
    pub failed: usize,
}

/// Get the OpenAPI document
///
/// Returns the OpenAPI 3.1 document describing this server's API.
#[utoipa::path(
    get,
    path = "/openapi.json",
    tag = "Operations",
    responses(
        (status = 200, description = "The OpenAPI document.",
         content_type = "application/json"),
    ),
)]
pub(crate) async fn openapi_json(State(state): State<AppState>) -> Response {
    let mut response = state.spec().to_string().into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

pub(crate) fn document(limits: &Limits) -> serde_json::Result<String> {
    let mut value = serde_json::to_value(ApiDoc::openapi())?;
    transform(&mut value, limits);
    let mut text = serde_json::to_string_pretty(&value)?;
    text.push('\n');
    Ok(text)
}

fn transform(value: &mut Value, limits: &Limits) {
    drop_nulls(value);
    add_boundary_responses(value);
    add_lookup_refusals(value);
    add_response_headers(value);
    bound_batch_bodies(value, limits);
}

fn path_items(value: &mut Value) -> impl Iterator<Item = &mut Value> {
    value
        .get_mut("paths")
        .and_then(Value::as_object_mut)
        .into_iter()
        .flat_map(Map::values_mut)
}

fn problem_content() -> Value {
    serde_json::json!({
        PROBLEM_JSON: {
            "schema": { "$ref": "#/components/schemas/Problem" },
        },
    })
}

fn bound_batch_bodies(value: &mut Value, limits: &Limits) {
    for operations in path_items(value) {
        let Some(schema) = operations
            .pointer_mut("/post/requestBody/content/application~1json/schema")
            .and_then(Value::as_object_mut)
        else {
            continue;
        };
        schema.insert("maxItems".to_string(), limits.max_batch_items().into());
    }
}

fn add_lookup_refusals(value: &mut Value) {
    for operations in path_items(value) {
        let Some(get) = operations.get_mut("get") else {
            continue;
        };
        if !get["tags"]
            .as_array()
            .is_some_and(|tags| tags.iter().any(|tag| tag == "Geocoding"))
        {
            continue;
        }
        let Some(responses) = get.get_mut("responses").and_then(Value::as_object_mut) else {
            continue;
        };
        responses.entry("503").or_insert_with(|| {
            serde_json::json!({
                "description": concat!(
                    "The server could not start the lookup soon enough (`busy`; retry after ",
                    "the `Retry-After` header's seconds), or the lookup ran past the server's ",
                    "lookup timeout (`timeout`)."
                ),
                "content": problem_content(),
            })
        });
    }
}

fn add_boundary_responses(value: &mut Value) {
    for operations in path_items(value) {
        let Some(operations) = operations.as_object_mut() else {
            continue;
        };
        let refusal = method_not_allowed_response(operations);
        for operation in operations.values_mut() {
            let Some(responses) = operation
                .get_mut("responses")
                .and_then(Value::as_object_mut)
            else {
                continue;
            };
            responses.entry("405").or_insert_with(|| refusal.clone());
        }
    }
}

fn is_batchable(operations: &Map<String, Value>) -> bool {
    operations.contains_key("get") && operations.contains_key("post")
}

fn method_not_allowed_response(operations: &Map<String, Value>) -> Value {
    let methods = operations
        .keys()
        .map(|method| method.to_uppercase())
        .collect::<Vec<_>>();
    let (description, allow) = if is_batchable(operations) {
        (
            "Method not allowed. The route accepts `GET`, and `QUERY` or `POST` for a batch."
                .to_string(),
            batch::METHODS.to_string(),
        )
    } else {
        let listed = methods
            .iter()
            .map(|method| format!("`{method}`"))
            .collect::<Vec<_>>();
        let description = match listed.as_slice() {
            [only] => format!("Method not allowed. The route accepts {only} only."),
            _ => format!(
                "Method not allowed. The route accepts {}.",
                listed.join(" and ")
            ),
        };
        (description, methods.join(", "))
    };
    serde_json::json!({
        "description": description,
        "headers": {
            "Allow": allow_header(&allow),
        },
        "content": problem_content(),
    })
}

fn drop_nulls(value: &mut Value) {
    match value {
        Value::Object(map) => {
            if let Some(Value::Array(types)) = map.get_mut("type") {
                types.retain(|ty| ty != "null");
                if types.len() == 1 {
                    let only = types[0].clone();
                    map.insert("type".to_string(), only);
                }
            }

            if let Some(Value::Array(variants)) = map.get_mut("oneOf") {
                variants.retain(|variant| !is_null_schema(variant));
                if variants.len() == 1
                    && let Some(Value::Object(only)) = variants.pop()
                {
                    map.remove("oneOf");
                    for (key, item) in only {
                        map.entry(key).or_insert(item);
                    }
                }
            }

            for item in map.values_mut() {
                drop_nulls(item);
            }
        }
        Value::Array(items) => {
            for item in items {
                drop_nulls(item);
            }
        }
        _ => {}
    }
}

fn is_null_schema(value: &Value) -> bool {
    value
        .as_object()
        .is_some_and(|map| map.len() == 1 && map.get("type") == Some(&Value::String("null".into())))
}

fn add_response_headers(value: &mut Value) {
    for operations in path_items(value) {
        let Some(operations) = operations.as_object_mut() else {
            continue;
        };
        let batchable = is_batchable(operations);
        for operation in operations.values_mut() {
            let Some(responses) = operation
                .get_mut("responses")
                .and_then(Value::as_object_mut)
            else {
                continue;
            };
            for response in responses.values_mut() {
                let Some(response) = response.as_object_mut() else {
                    continue;
                };
                let headers = response
                    .entry("headers")
                    .or_insert_with(|| Value::Object(Map::new()));
                let Some(headers) = headers.as_object_mut() else {
                    continue;
                };
                headers.insert(REQUEST_ID_HEADER.to_string(), request_id_header());
                if batchable {
                    headers
                        .entry("Allow")
                        .or_insert_with(|| allow_header(batch::METHODS));
                    headers.insert("Accept-Query".to_string(), accept_query_header());
                }
            }
        }
    }
}

fn allow_header(methods: &str) -> Value {
    serde_json::json!({
        "description": "The methods this route accepts.",
        "schema": { "type": "string", "example": methods },
    })
}

fn accept_query_header() -> Value {
    serde_json::json!({
        "description": "The media type a QUERY body is read as.",
        "schema": { "type": "string", "example": batch::MEDIA_TYPE },
    })
}

fn request_id_header() -> Value {
    serde_json::json!({
        "description": "ID the request is logged under: the request's own \
                        `X-Request-Id` when it sent one. Include it in bug reports.",
        "schema": { "type": "string", "maxLength": 128 },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        http::{
            bounds::{MAX_QUERY_CHARS, MAX_SEARCH_LIMIT},
            problem::{ErrorCode as RuntimeErrorCode, Problem as RuntimeProblem},
        },
        search::MAX_AUTOCOMPLETE_LIMIT,
    };

    fn parameter(spec: &Value, path: &str, name: &str) -> Value {
        spec["paths"][path]["get"]["parameters"]
            .as_array()
            .expect("parameters")
            .iter()
            .find(|parameter| parameter["name"] == name)
            .unwrap_or_else(|| panic!("{path} has no {name} parameter"))
            .clone()
    }

    #[test]
    fn every_schema_ref_resolves() {
        fn refs<'a>(value: &'a Value, found: &mut Vec<&'a str>) {
            match value {
                Value::Object(map) => {
                    if let Some(Value::String(target)) = map.get("$ref") {
                        found.push(target);
                    }
                    map.values().for_each(|value| refs(value, found));
                }
                Value::Array(items) => items.iter().for_each(|value| refs(value, found)),
                _ => {}
            }
        }
        let spec: Value =
            serde_json::from_str(&document(&Limits::DEFAULT).expect("spec")).expect("JSON");
        let mut found = Vec::new();
        refs(&spec, &mut found);
        assert!(found.contains(&"#/components/schemas/Layer"));
        for target in found {
            let name = target
                .strip_prefix("#/components/schemas/")
                .unwrap_or_else(|| panic!("{target} points outside the schemas"));
            assert!(
                spec["components"]["schemas"].get(name).is_some(),
                "{target} has no schema"
            );
        }
    }

    #[test]
    fn bounds_match_the_constants() {
        let spec: Value =
            serde_json::from_str(&document(&Limits::DEFAULT).expect("spec")).expect("JSON");

        for path in ["/places", "/autocomplete"] {
            assert_eq!(
                parameter(&spec, path, "q")["schema"]["maxLength"],
                Value::from(MAX_QUERY_CHARS),
                "{path} documents the wrong maximum query length"
            );
        }
        assert_eq!(
            parameter(&spec, "/places", "limit")["schema"]["maximum"],
            Value::from(MAX_SEARCH_LIMIT),
        );
        assert_eq!(
            parameter(&spec, "/autocomplete", "limit")["schema"]["maximum"],
            Value::from(MAX_AUTOCOMPLETE_LIMIT),
        );

        let degrees = |parameter: &Value, bound: &str| {
            parameter["schema"][bound]
                .as_f64()
                .unwrap_or_else(|| panic!("{bound} is not a number"))
        };
        let lon = parameter(&spec, "/reverse", "lon");
        assert_eq!(degrees(&lon, "minimum"), -180.0);
        assert_eq!(degrees(&lon, "maximum"), 180.0);
        let lat = parameter(&spec, "/reverse", "lat");
        assert_eq!(degrees(&lat, "minimum"), -90.0);
        assert_eq!(degrees(&lat, "maximum"), 90.0);
    }

    #[test]
    fn problem_schema_matches_the_rendered_body() {
        let rendered = serde_json::to_value(
            RuntimeProblem::limit_too_large(vec![crate::http::problem::InvalidParam::new(
                "limit",
                "must be at most 50",
            )])
            .with_request_id("contract-test"),
        )
        .expect("problem serializes");
        let rendered: std::collections::BTreeSet<&str> = rendered
            .as_object()
            .expect("problem is an object")
            .keys()
            .map(String::as_str)
            .collect();

        let spec: Value =
            serde_json::from_str(&document(&Limits::DEFAULT).expect("spec")).expect("JSON");
        let documented: std::collections::BTreeSet<&str> = spec["components"]["schemas"]["Problem"]
            ["properties"]
            .as_object()
            .expect("Problem properties")
            .keys()
            .map(String::as_str)
            .collect();

        let undocumented: Vec<_> = rendered.difference(&documented).collect();
        assert!(
            undocumented.is_empty(),
            "the server sends members the contract does not describe: {undocumented:?}"
        );
        assert!(
            documented.contains("detail"),
            "the contract should still document `detail`"
        );
    }

    #[test]
    fn every_error_code_is_in_the_contract() {
        fn exhaustive_next(code: RuntimeErrorCode) -> Option<RuntimeErrorCode> {
            match code {
                RuntimeErrorCode::InvalidQuery => Some(RuntimeErrorCode::InvalidCoordinate),
                RuntimeErrorCode::InvalidCoordinate => Some(RuntimeErrorCode::LimitTooLarge),
                RuntimeErrorCode::LimitTooLarge => Some(RuntimeErrorCode::MalformedParameter),
                RuntimeErrorCode::MalformedParameter => Some(RuntimeErrorCode::MalformedBody),
                RuntimeErrorCode::MalformedBody => Some(RuntimeErrorCode::NotFound),
                RuntimeErrorCode::NotFound => Some(RuntimeErrorCode::MethodNotAllowed),
                RuntimeErrorCode::MethodNotAllowed => Some(RuntimeErrorCode::TooManyItems),
                RuntimeErrorCode::TooManyItems => Some(RuntimeErrorCode::BodyTooLarge),
                RuntimeErrorCode::BodyTooLarge => Some(RuntimeErrorCode::UnsupportedMediaType),
                RuntimeErrorCode::UnsupportedMediaType => Some(RuntimeErrorCode::InternalError),
                RuntimeErrorCode::InternalError => Some(RuntimeErrorCode::Busy),
                RuntimeErrorCode::Busy => Some(RuntimeErrorCode::Timeout),
                RuntimeErrorCode::Timeout => Some(RuntimeErrorCode::PackOutdated),
                RuntimeErrorCode::PackOutdated => None,
            }
        }
        let spec: Value =
            serde_json::from_str(&document(&Limits::DEFAULT).expect("spec")).expect("JSON");
        let documented: std::collections::BTreeSet<String> =
            spec["components"]["schemas"]["ErrorCode"]["enum"]
                .as_array()
                .expect("ErrorCode enum")
                .iter()
                .map(|value| value.as_str().expect("string").to_string())
                .collect();

        let mut codes = vec![RuntimeErrorCode::InvalidQuery];
        while let Some(code) = exhaustive_next(codes[codes.len() - 1]) {
            codes.push(code);
        }
        let sent: std::collections::BTreeSet<String> =
            codes.iter().map(|code| code.as_str().to_string()).collect();
        assert_eq!(sent, documented);
    }
}
