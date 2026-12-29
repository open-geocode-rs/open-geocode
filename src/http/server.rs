use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use crate::error::Result;
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Query, Request, State, rejection::QueryRejection},
    handler::Handler,
    middleware,
    response::{IntoResponse, Response},
    routing::{MethodFilter, MethodRouter, on},
};
use rayon::{ThreadPool, ThreadPoolBuilder};
use serde::Deserialize;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::{
    api::{self, ForwardCollection, ReverseCollection},
    categories,
    http::{
        admission::{Class, Lookups},
        batch::{self, Lookup},
        bounds, health, house,
        jobs::{self, JobStore},
        method, openapi,
        param::Param,
        problem::{InvalidParam, Problem},
        request_id::ErrorLog,
        version,
    },
    ids::{self, Catalogue, RecordId},
    limits::Limits,
    pack::{Reader, record_store::ReadMemo},
    record::Layer,
    resources::Resources,
    reverse::{GeocodeOptions, PackReverseGeocoder},
    search::{
        AddressGeocodeOptions, BIAS_RADIUS_M, BoundingBox, DEFAULT_SEARCH_LIMIT, LastWord,
        PoiNames, ReadAs, TextAutocompleteOptions, TextSearchHit, TextSearchOptions, TextSearcher,
        TypedPlaces, autocomplete_tokens, category_typo, effective_autocomplete_limit,
        effective_limit, explained, name_starts_as, street_name, suggest, typed_highlights,
    },
    util::geo::haversine_m,
    util::{fold::search_key, hilbert::hilbert_key},
};

#[derive(Clone)]
pub(crate) struct AppState {
    pack: Arc<Reader>,
    searcher: Arc<TextSearcher>,
    places: Arc<TextSearcher>,
    catalogue: Option<Arc<Catalogue>>,
    reverse_geocoder: Arc<PackReverseGeocoder>,
    ready: Arc<AtomicBool>,
    stopping: CancellationToken,
    error_log: ErrorLog,
    batch_pool: Arc<ThreadPool>,
    batch_slots: Arc<Semaphore>,
    here_upload_slot: Arc<Semaphore>,
    jobs: Arc<JobStore>,
    limits: Limits,
    lookups: Arc<Lookups>,
    spec: Arc<str>,
    hook_hosts: Arc<[String]>,
    public_url: Option<Arc<str>>,
    callers: Arc<Callers>,
}

const REMEMBERED_CALLERS: usize = 4_096;

type Callers = ReadMemo<(u64, u64), Arc<crate::search::Caller>>;

impl AppState {
    pub(crate) fn open(path: &Path, jobs: &Path, limits: Limits) -> Result<Self> {
        let pack = Arc::new(Reader::open(path)?);
        let resources = Resources::probe();
        pack.container()
            .advise_random_reads(resources.available_memory_bytes);
        crate::categories::load();
        crate::parse::lattice::postcode::Table::global();
        let searcher = TextSearcher::from_pack(Arc::clone(&pack))?;
        let reverse_geocoder = PackReverseGeocoder::from_pack(Arc::clone(&pack))?;
        let catalogue = Catalogue::open(pack.container())?;
        let batch_pool = ThreadPoolBuilder::new()
            .num_threads(resources.usable_cpus)
            .thread_name(|index| format!("batch-{index}"))
            .start_handler(|_| crate::resources::lower_this_thread())
            .build()
            .map_err(std::io::Error::other)?;
        let lookups = Lookups::new(
            resources.usable_cpus,
            limits.queue_caps,
            limits.lookup_timeout(),
        )?;
        Ok(Self {
            pack,
            places: Arc::new(searcher.places()),
            catalogue,
            searcher: Arc::new(searcher),
            reverse_geocoder: Arc::new(reverse_geocoder),
            ready: Arc::new(AtomicBool::new(true)),
            stopping: CancellationToken::new(),
            error_log: ErrorLog::default(),
            batch_pool: Arc::new(batch_pool),
            batch_slots: Arc::new(Semaphore::new(resources.usable_cpus)),
            here_upload_slot: Arc::new(Semaphore::new(1)),
            jobs: Arc::new(JobStore::open(jobs.to_path_buf(), limits.job_retention())?),
            lookups: Arc::new(lookups),
            spec: openapi::document(&limits)?.into(),
            limits,
            hook_hosts: Arc::from([]),
            public_url: None,
            callers: Arc::new(Callers::holding(REMEMBERED_CALLERS)),
        })
    }

    pub(crate) fn with_hook_hosts(mut self, hosts: Vec<String>) -> Self {
        self.hook_hosts = hosts
            .into_iter()
            .map(|host| host.trim().to_ascii_lowercase())
            .filter(|host| !host.is_empty())
            .collect();
        self
    }

    pub(crate) fn with_public_url(mut self, url: Option<String>) -> Self {
        self.public_url = url.map(|url| url.trim_end_matches('/').into());
        self
    }

    pub(crate) fn origin(&self, headers: &axum::http::HeaderMap) -> String {
        if let Some(url) = &self.public_url {
            url.to_string()
        } else {
            let host = headers
                .get(axum::http::header::HOST)
                .and_then(|host| host.to_str().ok())
                .unwrap_or("localhost");
            format!("http://{host}")
        }
    }

    pub(crate) fn may_call(&self, host: &str, port: Option<u16>) -> bool {
        let host = host.to_ascii_lowercase();
        let with_port = port.map(|port| format!("{host}:{port}"));
        self.hook_hosts
            .iter()
            .any(|allowed| *allowed == host || Some(allowed) == with_port.as_ref())
    }

    pub(crate) fn stopping(&self) -> &CancellationToken {
        &self.stopping
    }

    pub(crate) fn jobs(&self) -> &JobStore {
        &self.jobs
    }

    pub(crate) fn limits(&self) -> &Limits {
        &self.limits
    }

    pub(crate) fn spec(&self) -> &str {
        &self.spec
    }

    pub(crate) fn batch_pool(&self) -> &ThreadPool {
        &self.batch_pool
    }

    pub(crate) fn batch_slots(&self) -> &Arc<Semaphore> {
        &self.batch_slots
    }

    pub(crate) fn here_upload_slot(&self) -> &Arc<Semaphore> {
        &self.here_upload_slot
    }

    pub(crate) fn error_log(&self) -> &ErrorLog {
        &self.error_log
    }

    pub(crate) fn searcher(&self) -> &TextSearcher {
        &self.searcher
    }

    pub(crate) fn pack(&self) -> &Reader {
        &self.pack
    }

    pub(crate) fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct PlacesParams {
    q: Param,
    ids: Param,
    #[serde(default)]
    limit: usize,
    country: Param,
    focus: Param,
    bbox: Param,
    lang: Param,
    hierarchy: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct AutocompleteParams {
    q: Param,
    #[serde(default)]
    limit: usize,
    country: Param,
    layer: Param,
    focus: Param,
    bbox: Param,
    lang: Param,
    hierarchy: Option<bool>,
}

fn parse_layer(layer: &Param) -> Result<Option<Layer>, Problem> {
    let Some(value) = layer.value().map(str::trim) else {
        return Ok(None);
    };
    Layer::parse(value).map(Some).ok_or_else(|| {
        let valid = Layer::ALL
            .iter()
            .map(|layer| layer.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        Problem::malformed_parameter(format!("unknown layer {value:?}. Valid layers: {valid}"))
            .with_invalid_params(vec![InvalidParam::new("layer", "unknown layer")])
    })
}

fn parse_countries(country: &Param) -> Result<Vec<String>, Problem> {
    let Some(value) = country.value().map(str::trim) else {
        return Ok(Vec::new());
    };
    let mut codes = Vec::new();
    for part in value
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
    {
        let code = part.to_ascii_uppercase();
        if code.len() != 2 || !code.bytes().all(|byte| byte.is_ascii_alphabetic()) {
            return Err(Problem::malformed_parameter(format!(
                "country {part:?} is not an ISO 3166-1 alpha-2 code, such as CA or NZ"
            ))
            .with_invalid_params(vec![InvalidParam::new("country", "not a country code")]));
        }
        if !codes.contains(&code) {
            codes.push(code);
        }
    }
    Ok(codes)
}

#[derive(Debug, Deserialize)]
pub(crate) struct GeocodeParams {
    q: Param,
    focus: Param,
    bbox: Param,
    address: Param,
    locality: Param,
    region: Param,
    postcode: Param,
    #[serde(default)]
    limit: usize,
    layer: Param,
    country: Param,
    lang: Param,
    hierarchy: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ReverseParams {
    lon: f64,
    lat: f64,
    layer: Param,
    #[serde(default)]
    limit: usize,
    radius: Option<f64>,
    accuracy_m: Option<f64>,
    lang: Param,
    hierarchy: Option<bool>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ReverseRequest {
    options: GeocodeOptions,
    accuracy_m: Option<f64>,
    limit: usize,
}

fn parse_lang(lang: &Param) -> Result<api::Languages, Problem> {
    let Some(value) = lang.value() else {
        return Ok(api::Languages::default());
    };
    api::Languages::parse(value).map_err(|error| match error {
        api::LanguagesError::NotACode(code) => Problem::malformed_parameter(format!(
            "lang {code:?} is not a language code, such as de or zh-Hant"
        ))
        .with_invalid_params(vec![InvalidParam::new("lang", "not a language code")]),
        api::LanguagesError::TooMany(count) => Problem::malformed_parameter(format!(
            "lang asks for {count} languages, and the most is {}",
            api::MAX_LANGUAGES
        ))
        .with_invalid_params(vec![InvalidParam::new(
            "lang",
            format!("at most {} languages", api::MAX_LANGUAGES),
        )]),
    })
}

#[derive(Debug, Clone)]
pub(crate) struct Named<R> {
    pub(crate) request: R,
    languages: api::Languages,
    lists_hierarchy: bool,
}

pub(crate) fn native_router(state: &AppState) -> Router<AppState> {
    let max_body = state.limits().max_batch_body_bytes();
    Router::new()
        .route("/places", batchable(places, places_batch, max_body))
        .route("/autocomplete", get_only(autocomplete))
        .route("/geocode", batchable(geocode, geocode_batch, max_body))
        .route("/reverse", batchable(reverse, reverse_batch, max_body))
        .route("/jobs", only(MethodFilter::POST, "POST", jobs::create))
        .route(
            "/jobs/{id}",
            on(MethodFilter::GET, jobs::status)
                .on(MethodFilter::DELETE, jobs::delete)
                .on(MethodFilter::HEAD, || async {
                    Problem::method_not_allowed("DELETE, GET")
                })
                .fallback(|| async { Problem::method_not_allowed("DELETE, GET") }),
        )
        .route(
            "/jobs/{id}/results",
            only(MethodFilter::GET, "GET", jobs::results),
        )
        .route(
            "/jobs/{id}/cancel",
            only(MethodFilter::POST, "POST", jobs::cancel),
        )
        .route("/openapi.json", get_only(openapi::openapi_json))
        .route("/healthz", get_only(health::healthz))
        .route("/readyz", get_only(health::readyz))
        .route("/version", get_only(version::version))
}

fn get_only<H, T>(handler: H) -> MethodRouter<AppState>
where
    H: Handler<T, AppState>,
    T: 'static,
{
    on(MethodFilter::GET, handler).on(MethodFilter::HEAD, method::method_not_allowed)
}

fn batchable<H, T, B, U>(single: H, batch: B, max_body: usize) -> MethodRouter<AppState>
where
    H: Handler<T, AppState>,
    B: Handler<U, AppState>,
    T: 'static,
    U: 'static,
{
    let query = batch.clone();
    on(MethodFilter::GET, single)
        .on(MethodFilter::POST, batch)
        .on(MethodFilter::HEAD, batch_method_not_allowed)
        .fallback(
            move |State(state): State<AppState>, request: Request| async move {
                if request.method().as_str() == "QUERY" {
                    query.call(request, state).await
                } else {
                    batch_method_not_allowed().await.into_response()
                }
            },
        )
        .layer(DefaultBodyLimit::max(max_body))
        .layer(middleware::map_response(batch::advertise))
}

fn only<H, T>(filter: MethodFilter, allow: &'static str, handler: H) -> MethodRouter<AppState>
where
    H: Handler<T, AppState>,
    T: 'static,
{
    let refuse = move || async move { Problem::method_not_allowed(allow) };
    on(filter, handler)
        .on(MethodFilter::HEAD, refuse)
        .fallback(refuse)
}

async fn batch_method_not_allowed() -> Problem {
    Problem::method_not_allowed(batch::METHODS)
}

#[cfg(test)]
async fn blocking<T, F>(work: F) -> Result<T, Problem>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    tokio::task::spawn_blocking(work)
        .await?
        .map_err(Problem::from)
}

fn malformed_parameters(_: QueryRejection) -> Problem {
    Problem::unparsable_parameters()
}

/// Search places
///
/// Finds places (POIs) by name, such as a museum, a station or a shop, and
/// the words of where they are, in `q`. Results are listed best first. A
/// query that names a town, a region or a country answers that area first.
/// Addresses and streets are `/geocode`'s.
///
/// Or finds places and areas by their stable ids in `ids`, such as
/// `osm:node:1383955044` from a shared link, a saved place or a map tile.
/// Results come in the order asked; an id no record has is left out.
#[utoipa::path(
    get,
    path = "/places",
    tag = "Geocoding",
    params(
        ("q" = Option<String>, Query,
         description = "Name of the place, with where it is when known. Give `q` \
                        or `ids`, not both; one sent empty counts as given.",
         example = "Rijksmuseum Amsterdam",
         max_length = 256),
        ("ids" = Option<String>, Query,
         description = "Comma-separated stable ids of places, areas or streets, at \
                        most the server's batch item limit (1000 by default), such \
                        as `osm:node:1383955044,osm:way:4`. A street answers to \
                        the id of any of its ways; when a place and a street \
                        share an id, the place answers.",
         example = "osm:node:1383955044"),
        ("limit" = Option<usize>, Query,
         description = "Maximum number of results. `0`, the default, lets the \
                        server choose.",
         minimum = 0, maximum = 50),
        ("country" = Option<String>, Query,
         description = "Return only results in these countries, as comma-separated \
                        ISO 3166-1 alpha-2 codes. A code that is not two letters \
                        returns `400`. A code the Pack does not cover returns no \
                        results.",
         example = "NL"),
        ("focus" = Option<String>, Query,
         description = "Point to prefer results near, as `lon,lat`. Breaks ties \
                        between equally good matches only.",
         example = "4.88,52.36"),
        ("bbox" = Option<String>, Query,
         description = "Return only results inside this box, as \
                        `min_lon,min_lat,max_lon,max_lat`. The box cannot cross \
                        the antimeridian.",
         example = "4.73,52.28,5.07,52.43"),
        ("lang" = Option<String>, Query,
         description = "Languages to name results and their areas in, as \
                        comma-separated language codes. The first names each \
                        result and area, falling back to its local name; each \
                        other one goes into `translations` where a name in it \
                        exists. Repeats count once. A malformed code, or more \
                        than 20 distinct codes, returns `400`.",
         example = "fr,de"),
        ("hierarchy" = Option<bool>, Query,
         description = "Whether each result lists every area that covers it in \
                        `hierarchy`. `true` by default.",
         example = false),
    ),
    responses(
        (status = 200, description = "Matching places, best first.",
         body = ForwardCollection),
        (status = 400, description = "Neither `q` nor `ids` is given, or both \
                                      are, `q` is empty or too long, `limit` is \
                                      too large, `focus` or `bbox` is out of \
                                      range, `ids` names no id, an id is \
                                      malformed or there are more than the \
                                      server's batch item limit, or a parameter \
                                      is malformed.",
         body = openapi::Problem, content_type = openapi::PROBLEM_JSON),
        (status = 500, description = "Internal server error.",
         body = openapi::Problem, content_type = openapi::PROBLEM_JSON),
        (status = 501, description = "`ids` was given to a Pack built before it had \
                                      an id catalogue. Rebuild the Pack.",
         body = openapi::Problem, content_type = openapi::PROBLEM_JSON),
    ),
)]
pub(crate) async fn places(
    State(state): State<AppState>,
    params: Result<Query<PlacesParams>, QueryRejection>,
) -> Result<Json<ForwardCollection>, Problem> {
    let Query(params) = params.map_err(malformed_parameters)?;
    let request = (PLACES.prepare)(&state, params)?;
    let worker = state.clone();
    let collection = state
        .lookups
        .run(Class::Standard, move || (PLACES.answer)(&worker, request))
        .await?;
    Ok(Json(collection))
}

/// Find a batch of places
///
/// The body is a JSON array of items, at most the server's item limit (1000
/// by default). Each takes the parameters `GET /places` takes, `q` or `ids`,
/// plus an optional `id` echoed in its result. The request's own
/// query-string parameters apply to every item, and an item's own fields
/// override them: `?country=NL` scopes every item to the Netherlands.
/// `QUERY` takes the same body and answers the same: `POST` is for clients
/// that cannot send `QUERY`.
///
/// Each result's `response` is exactly what `GET` returns for its item, and
/// its `error` the Problem `GET` would return. Results are in input order,
/// one per item, and a bad item never fails the batch. An item's `ids` is
/// held to the same limit as `GET`'s, the server's item limit, on its own.
#[utoipa::path(
    post,
    path = "/places",
    tag = "Geocoding",
    params(
        ("q" = Option<String>, Query,
         description = "Name of the place. Applies to every item; an item's own \
                        field overrides it.",
         max_length = 256),
        ("ids" = Option<String>, Query,
         description = "Comma-separated stable ids. Applies to every item; an \
                        item's own field overrides it."),
        ("limit" = Option<usize>, Query,
         description = "Maximum number of results. Applies to every item; an \
                        item's own field overrides it.",
         minimum = 0, maximum = 50),
        ("country" = Option<String>, Query,
         description = "Comma-separated ISO 3166-1 alpha-2 codes. Applies to every \
                        item; an item's own field overrides it.",
         example = "NL"),
        ("focus" = Option<String>, Query,
         description = "Point to prefer results near, as `lon,lat`. Applies to \
                        every item; an item's own field overrides it."),
        ("bbox" = Option<String>, Query,
         description = "Return only results inside this box, as \
                        `min_lon,min_lat,max_lon,max_lat`. Applies to every item; \
                        an item's own field overrides it."),
    ),
    request_body(content = Vec<openapi::PlacesItem>, content_type = "application/json"),
    responses(
        (status = 200, description = "One result per item, in input order.",
         body = openapi::ForwardBatch),
        (status = 400, description = "The body is not a JSON array of objects, or the \
                                      query string did not parse.",
         body = openapi::Problem, content_type = openapi::PROBLEM_JSON),
        (status = 413, description = "More items than the server's limit, or a body over its cap.",
         body = openapi::Problem, content_type = openapi::PROBLEM_JSON),
        (status = 415, description = "The body was not sent as `application/json`.",
         body = openapi::Problem, content_type = openapi::PROBLEM_JSON),
        (status = 500, description = "The batch failed inside the server.",
         body = openapi::Problem, content_type = openapi::PROBLEM_JSON),
        (status = 503, description = "Every slot batches and jobs share is taken. Retry after the \
                                      `Retry-After` header's seconds.",
         body = openapi::Problem, content_type = openapi::PROBLEM_JSON),
    ),
)]
pub(crate) async fn places_batch(State(state): State<AppState>, request: Request) -> Response {
    batch::run(state, PLACES, request).await
}

pub(crate) const PLACES: Lookup<PlacesParams, Named<PlacesRequest>, ForwardCollection, String> =
    Lookup {
        route: "/places",
        prepare: |state, params| {
            Ok(Named {
                languages: parse_lang(&params.lang)?,
                lists_hierarchy: params.hierarchy.unwrap_or(true),
                request: places_request(state, params)?,
            })
        },
        place: |named| places_place(&named.request),
        answer: |state, named| {
            let mut collection = places_answer(state, named.request)?;
            if named.lists_hierarchy {
                collection.list_hierarchies(&state.pack)?;
            }
            api::localize_forward_with_streets(
                &state.pack,
                state.searcher.spatial(),
                &mut collection,
                &named.languages,
            )?;
            Ok(collection)
        },
    };

#[derive(Clone)]
pub(crate) enum PlacesRequest {
    Text(TextSearchOptions),
    Ids {
        catalogue: Arc<Catalogue>,
        ids: Vec<RecordId<'static>>,
    },
}

fn places_request(state: &AppState, params: PlacesParams) -> Result<PlacesRequest, Problem> {
    let q = match (params.q, params.ids) {
        (Param::Missing, Param::Missing) => {
            return Err(Problem::invalid_query("give q, or ids"));
        }
        (Param::Empty, Param::Missing) => return Err(bounds::empty_query()),
        (Param::Value(q), Param::Missing) => q,
        (Param::Missing, Param::Empty) => return Err(no_ids()),
        (Param::Missing, Param::Value(ids)) => {
            let ids = place_ids(&ids, state.limits.max_batch_items())?;
            let Some(catalogue) = state.catalogue.clone() else {
                return Err(Problem::pack_outdated(
                    "this Pack has no id catalogue: rebuild it to look places up by id",
                ));
            };
            return Ok(PlacesRequest::Ids { catalogue, ids });
        }
        (Param::Empty | Param::Value(_), Param::Empty | Param::Value(_)) => {
            return Err(Problem::malformed_parameter("give q or ids, not both")
                .with_invalid_params(vec![InvalidParam::new("ids", "given with q")]));
        }
    };
    text_request(TextParams {
        q,
        limit: params.limit,
        country: params.country,
        focus: params.focus,
        bbox: params.bbox,
    })
    .map(PlacesRequest::Text)
}

fn places_place(request: &PlacesRequest) -> String {
    match request {
        PlacesRequest::Text(options) => options.query.to_lowercase(),
        PlacesRequest::Ids { .. } => String::new(),
    }
}

fn places_answer(state: &AppState, request: PlacesRequest) -> Result<ForwardCollection> {
    let (catalogue, ids) = match request {
        PlacesRequest::Text(options) => {
            let mut named = Vec::new();
            let key = search_key(&options.query).unwrap_or_default();
            let subject = key
                .split_once(" in ")
                .map_or(key.as_str(), |(subject, _)| subject);
            let food = categories::presets_for_word("food");
            let words = subject.split_whitespace().collect::<Vec<_>>();
            let lookup = state.places.request();
            let typed_places =
                state
                    .searcher
                    .typed_places(&options.query, &options.countries, &lookup)?;
            let limit = crate::search::effective_limit(options.limit);
            if let Some((mut hits, bare)) = state.places.place_only(&options, false, &lookup)?
                && (!bare || hits.len() >= limit)
            {
                hits.truncate(limit);
                let focus = options.focus;
                let mut collection = api::forward_collection(&state.pack, options.query, hits)?;
                api::distinct_place_labels(&mut collection);
                api::measure_from(&mut collection, focus);
                return Ok(collection);
            }
            let mut found = state
                .places
                .search_within(&options, &lookup.for_a_lookup())?;
            typed_places.place(&mut found)?;
            for hit in found {
                let asks_for_food = hit.record.category.as_deref().is_some_and(|category| {
                    categories::holds(&food, category)
                        && (hit.record.cuisine.iter().any(|cuisine| {
                            search_key(cuisine).is_some_and(|key| words.contains(&key.as_str()))
                        }) || (words.contains(&"food")
                            && search_key(&hit.record.name).is_some_and(|name| {
                                name.split_whitespace().any(|word| {
                                    word.len() >= 4 && word != "food" && words.contains(&word)
                                })
                            })))
                });
                if hit.record.layer != Layer::Poi.as_str()
                    || asks_for_food
                    || state.places.matches_poi_name(&hit, &key, &lookup)?
                    || hit
                        .record
                        .address
                        .street
                        .as_deref()
                        .is_some_and(|street| crate::search::road::same_road(street, &key))
                {
                    named.push(hit);
                }
            }
            let as_typed = TextAutocompleteOptions {
                query: options.query.clone(),
                limit: options.limit,
                layer: None,
                countries: options.countries.clone(),
                focus: options.focus,
                bbox: options.bbox,
            };
            let limit = crate::search::effective_limit(options.limit);
            let typed = search_key(&options.query);
            let named_as_typed = named
                .first()
                .is_some_and(|hit| search_key(&hit.record.name) == typed);
            let mut hits = if named_as_typed {
                named
            } else {
                let said_here = || {
                    let caller = match as_typed.focus {
                        Some([lon, lat]) => caller_at(state, lon, lat)?,
                        None => Arc::default(),
                    };
                    Ok(kind_said_here(
                        state,
                        &as_typed.query,
                        &api::Languages::default(),
                        &caller,
                    ))
                };
                nearest_of_category(
                    state,
                    &as_typed,
                    limit,
                    named,
                    true,
                    said_here,
                    &typed_places,
                )?
                .0
            };
            typed_places.place(&mut hits)?;
            hits.truncate(limit);
            for hit in &mut hits {
                hit.highlights = Default::default();
            }
            let focus = options.focus;
            let mut collection = api::forward_collection(&state.pack, options.query, hits)?;
            api::distinct_place_labels(&mut collection);
            api::measure_from(&mut collection, focus);
            return Ok(collection);
        }
        PlacesRequest::Ids { catalogue, ids } => (catalogue, ids),
    };
    let records = state.pack.records();
    let mut hits = Vec::new();
    for id in &ids {
        for row in catalogue.find_id(records, id)? {
            hits.push(TextSearchHit::of_record(
                row.index(),
                state.pack.record_summary(row.index())?,
            ));
        }
    }
    api::forward_collection(&state.pack, ids.join(","), hits)
}

fn no_ids() -> Problem {
    Problem::malformed_parameter("ids names no id")
        .with_invalid_params(vec![InvalidParam::new("ids", "empty")])
}

fn place_ids(ids: &str, max: usize) -> Result<Vec<RecordId<'static>>, Problem> {
    let ids = ids
        .split(',')
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .take(max.saturating_add(1))
        .collect::<Vec<_>>();
    if ids.is_empty() {
        return Err(no_ids());
    }
    if ids.len() > max {
        return Err(Problem::limit_too_large(vec![InvalidParam::new(
            "ids",
            format!("at most {max} ids"),
        )]));
    }
    let parsed = ids
        .into_iter()
        .map(|id| {
            let parsed = ids::parse(id).map_err(|_| {
                Problem::malformed_parameter(format!(
                    "{id:?} is no record id, such as osm:node:123"
                ))
                .with_invalid_params(vec![InvalidParam::new("ids", "not a record id")])
            })?;
            Ok(parsed.map(RecordId::canonical))
        })
        .collect::<Result<Vec<_>, Problem>>()?;
    Ok(parsed.into_iter().flatten().collect())
}

struct TextParams {
    q: String,
    limit: usize,
    country: Param,
    focus: Param,
    bbox: Param,
}

fn text_request(params: TextParams) -> Result<TextSearchOptions, Problem> {
    let TextParams {
        q,
        limit,
        country,
        focus,
        bbox,
    } = params;
    let query = bounds::validate_query(&q)?;
    bounds::validate_search_limit(limit)?;
    Ok(TextSearchOptions {
        query,
        limit,
        layer: None,
        countries: parse_countries(&country)?,
        focus: bounds::parse_focus(&focus)?,
        bbox: bounds::parse_bbox(&bbox)?,
    })
}

/// Autocomplete addresses and places
///
/// Suggests addresses and places for partial text, as a user types, in one
/// list. A query that starts with a house number suggests addresses first; a
/// place whose name starts as the query does comes before the addresses. An
/// empty or very short `q` returns no results.
///
/// When nothing starts as typed, the words are matched in any order, as the
/// area a result is in (`starbucks ballard`) and as the words an
/// abbreviation stands for (`pike pl mkt`, `2101 n 34`).
///
/// When nothing is found that way either, one wrong, missing or extra first
/// letter of a word is forgiven (`wportlaan` for `sportlaan`), and then an
/// address of several words is answered with the place it states, marked
/// `fallback`, as `/geocode` does.
#[utoipa::path(
    get,
    path = "/autocomplete",
    tag = "Geocoding",
    params(
        ("q" = Option<String>, Query,
         description = "Text typed so far.",
         example = "10 King St",
         max_length = 256),
        ("limit" = Option<usize>, Query,
         description = "Maximum number of results. `0`, the default, lets the \
                        server choose.",
         minimum = 0, maximum = 20),
        ("layer" = Option<Layer>, Query,
         description = "Return only results of this layer: `poi` suggests places \
                        alone, any other layer addresses alone. An unknown layer \
                        returns `400`."),
        ("country" = Option<String>, Query,
         description = "Return only results in these countries, as comma-separated \
                        ISO 3166-1 alpha-2 codes. A code that is not two letters \
                        returns `400`. A code the Pack does not cover returns no \
                        results.",
         example = "NZ,AU"),
        ("focus" = Option<String>, Query,
         description = "Point to prefer results near, as `lon,lat`. Breaks ties \
                        between equally good matches only.",
         example = "-79.38,43.65"),
        ("bbox" = Option<String>, Query,
         description = "Return only results inside this box, as \
                        `min_lon,min_lat,max_lon,max_lat`. The box cannot cross \
                        the antimeridian.",
         example = "-79.64,43.58,-79.12,43.86"),
        ("lang" = Option<String>, Query,
         description = "Languages to name results and their areas in, as \
                        comma-separated language codes. The first names each \
                        result and area, falling back to its local name; each \
                        other one goes into `translations` where a name in it \
                        exists. Repeats count once. A malformed code, or more \
                        than 20 distinct codes, returns `400`.",
         example = "fr,de"),
        ("hierarchy" = Option<bool>, Query,
         description = "Whether each result lists every area that covers it in \
                        `hierarchy`. `false` by default.",
         example = true),
    ),
    responses(
        (status = 200, description = "Suggested results, best first.",
         body = ForwardCollection),
        (status = 400, description = "`q` is too long, `limit` is too large, \
                                      `focus` or `bbox` is out of range, or a \
                                      parameter is malformed.",
         body = openapi::Problem, content_type = openapi::PROBLEM_JSON),
        (status = 500, description = "Internal server error.",
         body = openapi::Problem, content_type = openapi::PROBLEM_JSON),
    ),
)]
pub(crate) async fn autocomplete(
    State(state): State<AppState>,
    params: Result<Query<AutocompleteParams>, QueryRejection>,
) -> Result<Json<ForwardCollection>, Problem> {
    let mut collection = autocomplete_lookup(state, params).await?;
    api::place_labels(&mut collection);
    Ok(Json(collection))
}

pub(crate) async fn autocomplete_lookup(
    state: AppState,
    params: Result<Query<AutocompleteParams>, QueryRejection>,
) -> Result<ForwardCollection, Problem> {
    let Query(params) = params.map_err(malformed_parameters)?;
    let request = (AUTOCOMPLETE.prepare)(&state, params)?;
    let worker = state.clone();
    state
        .lookups
        .run(Class::Interactive, move || {
            (AUTOCOMPLETE.answer)(&worker, request)
        })
        .await
}

pub(crate) type AutocompleteRequest = Named<(TextAutocompleteOptions, Option<Layer>)>;

pub(crate) const AUTOCOMPLETE: batch::Lookup<
    AutocompleteParams,
    AutocompleteRequest,
    ForwardCollection,
    String,
> = batch::Lookup {
    route: "/autocomplete",
    prepare: |_, params| autocomplete_request(&params),
    place: |request| request.request.0.query.to_lowercase(),
    answer: |state, named| autocomplete_answer(state, &named),
};

fn autocomplete_request(params: &AutocompleteParams) -> Result<AutocompleteRequest, Problem> {
    let query = params
        .q
        .value()
        .map(bounds::validate_query_length)
        .transpose()?
        .unwrap_or_default();
    bounds::validate_autocomplete_limit(params.limit)?;
    let languages = parse_lang(&params.lang)?;
    let layer = parse_layer(&params.layer)?;
    let countries = parse_countries(&params.country)?;
    let focus = bounds::parse_focus(&params.focus)?;
    let bbox = bounds::parse_bbox(&params.bbox)?;

    Ok(Named {
        request: (
            TextAutocompleteOptions {
                query,
                limit: params.limit,
                layer: layer.map(|layer| layer.as_str().to_string()),
                countries,
                focus,
                bbox,
            },
            layer,
        ),
        languages,
        lists_hierarchy: params.hierarchy.unwrap_or(false),
    })
}

fn autocomplete_answer(state: &AppState, named: &AutocompleteRequest) -> Result<ForwardCollection> {
    let (options, layer) = &named.request;
    let request = state.searcher.request();
    let mut collection = suggestions(state, options.clone(), named, &request)?;
    if !collection.features.is_empty() {
        return Ok(collection);
    }
    for query in state.searcher.respelled(&state.places, &options.query)? {
        let respelled = TextAutocompleteOptions {
            query,
            ..options.clone()
        };
        let found = suggestions(state, respelled, named, &request)?;
        if !found.features.is_empty() {
            collection.features = found.features;
            return Ok(collection);
        }
    }
    if layer.is_none() && autocomplete_tokens(&options.query).len() > 1 {
        let whole = TextSearchOptions {
            limit: effective_autocomplete_limit(options.limit),
            ..options.clone()
        };
        let mut hits = state.searcher.search_within(&whole, &request)?;
        for hit in &mut hits {
            hit.matched = Default::default();
            hit.highlights = typed_highlights(&whole.query, &hit.record.label);
        }
        collection = api::forward_collection(&state.pack, whole.query, hits)?;
        finish_suggestions(state, &mut collection, options.focus, named)?;
    }
    Ok(collection)
}

fn finish_suggestions(
    state: &AppState,
    collection: &mut ForwardCollection,
    focus: Option<[f64; 2]>,
    named: &AutocompleteRequest,
) -> Result<()> {
    if named.lists_hierarchy {
        collection.list_hierarchies(&state.pack)?;
    }
    api::measure_from(collection, focus);
    api::localize_forward_with_streets(
        &state.pack,
        state.searcher.spatial(),
        collection,
        &named.languages,
    )
}

fn suggestions(
    state: &AppState,
    mut options: TextAutocompleteOptions,
    named: &AutocompleteRequest,
    request: &crate::search::Request,
) -> Result<ForwardCollection> {
    let languages = &named.languages;
    let layer = named.request.1;
    let focus = options.focus;
    let asked = effective_autocomplete_limit(options.limit);
    options.limit = asked.max(DEFAULT_SEARCH_LIMIT);
    let caller = || match focus {
        Some([lon, lat]) => caller_at(state, lon, lat),
        None => Ok(Arc::default()),
    };
    let placed = match layer {
        None => state.searcher.place_only(&options, true, request)?,
        Some(_) => None,
    };
    let typed = state
        .searcher
        .typed_places(&options.query, &options.countries, request)?;
    let mut collection = if let Some((hits, false)) = placed {
        let mut found = api::forward_collection(&state.pack, options.query.clone(), hits)?;
        found.features.truncate(asked);
        found
    } else {
        loop {
            let limit = effective_autocomplete_limit(options.limit);
            let mut read_as = ReadAs::Name;
            let mut hits = match layer {
                Some(Layer::Poi) => {
                    let options = TextAutocompleteOptions {
                        layer: None,
                        ..options.clone()
                    };
                    let hits = state.places.autocomplete_candidates(&options, &typed)?;
                    prefer_poi_names(state, &options, limit, hits, request)?.0
                }
                Some(Layer::Postcode) => {
                    let hits = state.searcher.postcode_reading(&options)?;
                    if hits.is_empty() {
                        state.searcher.autocomplete_candidates(&options, &typed)?
                    } else {
                        hits
                    }
                }
                Some(_) => {
                    let hits = state.searcher.autocomplete_candidates(&options, &typed)?;
                    crate::search::rank_places(
                        &state.searcher,
                        &options,
                        hits,
                        &*caller()?,
                        false,
                        request,
                    )?
                }
                None => {
                    let mut placed = state.searcher.postcode_reading(&options)?;
                    let postcode = !placed.is_empty();
                    if !postcode {
                        placed = state.searcher.place_in_area(&options, request)?;
                    }
                    let mut named = suggest(&state.searcher, &state.places, &options, &typed)?;
                    if named.is_empty() {
                        named = state.searcher.short_named(&options, request)?;
                        named.extend(state.places.short_named(&options, request)?);
                    }
                    let addressed = named
                        .first()
                        .is_some_and(|hit| hit.features.number == Some(true));
                    let ranked = if addressed {
                        named
                    } else {
                        let said_here = || {
                            Ok(kind_said_here(
                                state,
                                &options.query,
                                languages,
                                &*caller()?,
                            ))
                        };
                        let (mut named, kind) = nearest_of_category(
                            state,
                            &options,
                            limit,
                            named,
                            placed.is_empty(),
                            said_here,
                            &typed,
                        )?;
                        let kind = if kind > 0 && said_here()? { kind } else { 0 };
                        if kind > 0 {
                            read_as = ReadAs::Kind;
                        }
                        let rest = named.split_off(kind);
                        let ranked = crate::search::rank_places(
                            &state.searcher,
                            &options,
                            rest,
                            &*caller()?,
                            !placed.is_empty(),
                            request,
                        )?;
                        for hit in ranked {
                            if !named.iter().any(|kept| kept.record_id == hit.record_id) {
                                named.push(hit);
                            }
                        }
                        named
                    };
                    let fame = |hit: &TextSearchHit| -> Result<u8> {
                        Ok(state
                            .pack
                            .records()
                            .prominence(hit.record_id)?
                            .map_or(0, |prominence| prominence.importance))
                    };
                    let mut placed_fame = 0u8;
                    for hit in &placed {
                        placed_fame = placed_fame.max(fame(hit)?);
                    }
                    let mut hits = Vec::new();
                    let mut rest = ranked.into_iter().peekable();
                    while let Some(hit) = rest.peek() {
                        let above = u16::from(placed_fame) + u16::from(crate::search::FAME_GROUP);
                        if placed.is_empty() || postcode || u16::from(fame(hit)?) < above {
                            break;
                        }
                        hits.extend(rest.next());
                    }
                    for hit in placed.into_iter().chain(rest) {
                        if !hits.iter().any(|kept| kept.record_id == hit.record_id) {
                            hits.push(hit);
                        }
                    }
                    hits
                }
            };
            typed.place(&mut hits)?;
            let mut hits = places_before_their_access_points(hits);
            state
                .searcher
                .seat_typed_street(&options, &typed, read_as, &mut hits, asked)?;
            state
                .searcher
                .follow_stated(&options, &mut hits, limit, request)?;
            typed.finish(&mut hits)?;
            let mut found = api::forward_collection(&state.pack, options.query.clone(), hits)?;
            let held = found.features.len();
            api::fold_same_places(&mut found.features);
            house::one_per_house(&mut found.features);
            let Some(more) = house::ask_again(
                asked,
                limit,
                held,
                found.features.len(),
                crate::search::MAX_AUTOCOMPLETE_LIMIT,
            ) else {
                found.features.truncate(asked);
                break found;
            };
            options.limit = more;
        }
    };
    finish_suggestions(state, &mut collection, focus, named)?;
    if languages.is_empty() {
        api::localize_to_query(&state.pack, &mut collection, &options.query);
    }
    Ok(collection)
}

const ACCESS_POINT_M: f64 = 500.0;

fn places_before_their_access_points(mut hits: Vec<TextSearchHit>) -> Vec<TextSearchHit> {
    let is_access = |hit: &TextSearchHit| {
        hit.record
            .category
            .as_deref()
            .is_some_and(categories::is_access_point)
    };
    let extends = |long: &str, short: &str| {
        long.strip_prefix(short)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
    };
    let names = hits
        .iter()
        .map(|hit| search_key(&hit.record.name))
        .collect::<Vec<_>>();
    let mut order = (0..hits.len()).collect::<Vec<_>>();
    for at in 0..hits.len() {
        if !is_access(&hits[at]) {
            continue;
        }
        let served = (at + 1..hits.len()).find(|&other| {
            !is_access(&hits[other])
                && hits[other].record.layer != Layer::Address.as_str()
                && names[at]
                    .as_deref()
                    .zip(names[other].as_deref())
                    .is_some_and(|(access, place)| extends(access, place))
                && hits[at]
                    .record
                    .point
                    .zip(hits[other].record.point)
                    .is_some_and(|(a, b)| haversine_m(a.lon, a.lat, b.lon, b.lat) <= ACCESS_POINT_M)
        });
        if let Some(served) = served {
            let from = order.iter().position(|&held| held == served);
            let to = order.iter().position(|&held| held == at);
            if let (Some(from), Some(to)) = (from, to)
                && from > to
            {
                let moved = order.remove(from);
                order.insert(to, moved);
            }
        }
    }
    let mut slots = hits.drain(..).map(Some).collect::<Vec<_>>();
    order
        .into_iter()
        .filter_map(|at| slots[at].take())
        .collect()
}

fn caller_at(state: &AppState, lon: f64, lat: f64) -> Result<Arc<crate::search::Caller>> {
    let place = (lon.to_bits(), lat.to_bits());
    state
        .callers
        .get_or(place, || find_caller(state, lon, lat).map(Arc::new))
}

fn find_caller(state: &AppState, lon: f64, lat: f64) -> Result<crate::search::Caller> {
    let mut caller = crate::search::Caller::default();
    for layer in [None, Some(Layer::Neighbourhood), Some(Layer::Locality)] {
        let Some(found) = state
            .reverse_geocoder
            .reverse(GeocodeOptions {
                layer,
                ..GeocodeOptions::at(lon, lat)
            })?
            .result
        else {
            continue;
        };
        let mut ids = found.primary_record_id.into_iter().collect::<Vec<_>>();
        if let Some(context) = found
            .primary_record_id
            .map(|id| state.pack.boundary_context(id))
            .transpose()?
            .flatten()
        {
            ids.extend(
                context
                    .admin_context
                    .entries()
                    .iter()
                    .map(|entry| entry.record_id),
            );
        }
        ids.extend(found.evidence.context_record_ids);
        for id in ids {
            if caller.country.is_none() {
                caller.country = state.pack.country_code(id);
            }
            if !caller.areas.contains(&id) {
                caller.areas.push(id);
            }
        }
    }
    Ok(caller)
}

#[derive(Debug, Deserialize)]
pub(crate) struct CategoryParams {
    #[serde(default)]
    limit: usize,
    country: Param,
    focus: Param,
    radius: Option<f64>,
    bbox: Param,
    lang: Param,
}

pub(crate) async fn of_categories(
    State(state): State<AppState>,
    categories: Vec<&'static str>,
    params: Result<Query<CategoryParams>, QueryRejection>,
) -> Result<Json<ForwardCollection>, Problem> {
    let Query(params) = params.map_err(malformed_parameters)?;
    bounds::validate_search_limit(params.limit)?;
    let limit = effective_limit(params.limit);
    let languages = parse_lang(&params.lang)?;
    let countries = parse_countries(&params.country)?;
    let focus = bounds::parse_focus(&params.focus)?;
    let bbox = bounds::parse_bbox(&params.bbox)?;
    if params
        .radius
        .is_some_and(|radius| !radius.is_finite() || radius <= 0.0)
    {
        return Err(
            Problem::malformed_parameter("radius must be a number of metres above 0")
                .with_invalid_params(vec![InvalidParam::new("radius", "not above 0")]),
        );
    }
    let around = focus.map(|point| (point, params.radius.unwrap_or(BIAS_RADIUS_M)));

    let worker = state.clone();
    let collection = state
        .lookups
        .run(Class::Standard, move || {
            let hits = pois_of_categories(
                &worker,
                &categories,
                around,
                limit,
                &countries,
                bbox,
                &worker.places.request(),
            )?;
            let mut collection = api::forward_collection(&worker.pack, String::new(), hits)?;
            api::measure_from(&mut collection, focus);
            api::localize_forward_with_streets(
                &worker.pack,
                worker.searcher.spatial(),
                &mut collection,
                &languages,
            )?;
            Ok(collection)
        })
        .await?;

    Ok(Json(collection))
}

const MIN_KIND_CHARS: usize = 3;

fn long_enough_for_a_kind(query: &str) -> bool {
    autocomplete_tokens(query).concat().chars().count() >= MIN_KIND_CHARS
}

fn kind_said_here(
    state: &AppState,
    query: &str,
    languages: &api::Languages,
    caller: &crate::search::Caller,
) -> bool {
    let local = caller
        .areas
        .iter()
        .flat_map(|&area| state.pack.default_languages(area))
        .collect::<Vec<_>>();
    if local.is_empty() {
        return true;
    }
    let spoken = std::iter::once("en")
        .chain(languages.codes().iter().map(String::as_str))
        .chain(local)
        .collect::<Vec<_>>();
    categories::said_in(query, &spoken)
}

fn nearest_of_category(
    state: &AppState,
    options: &TextAutocompleteOptions,
    limit: usize,
    named: Vec<TextSearchHit>,
    typos: bool,
    said_here: impl FnOnce() -> Result<bool>,
    typed_places: &TypedPlaces<'_>,
) -> Result<(Vec<TextSearchHit>, usize)> {
    let (named, exact_poi) =
        prefer_poi_names(state, options, limit, named, typed_places.request())?;
    let exact = categories::of_request(&options.query);
    let may_lead = long_enough_for_a_kind(&options.query)
        || exact.as_ref().is_some_and(|request| request.whole) && said_here()?;
    if !may_lead {
        return Ok((named, 0));
    }
    let tokens = autocomplete_tokens(&options.query);
    let said = named.iter().filter(|hit| says_name(&options.query, hit));
    let (request, through_typo) = match exact {
        Some(request) => (request, false),
        None if !typos || explained(&options.query, said, LastWord::MayBeBegun) => {
            return Ok((named, 0));
        }
        None => match categories::of_request_with(&options.query, category_typo) {
            Some(request) => (
                categories::Request {
                    whole: false,
                    ..request
                },
                true,
            ),
            None => return Ok((named, 0)),
        },
    };
    if exact_poi && !request.whole {
        return Ok((named, 0));
    }
    let typed = search_key(&options.query);
    let near = |hit: &TextSearchHit| {
        options.focus.is_some_and(|[lon, lat]| {
            hit.record
                .point
                .is_some_and(|point| haversine_m(lon, lat, point.lon, point.lat) <= BIAS_RADIUS_M)
        })
    };
    let named_near = named
        .first()
        .is_some_and(|hit| near(hit) && search_key(&hit.record.name) == typed)
        || (!request.whole
            && named
                .iter()
                .any(|hit| near(hit) && name_starts_as(&hit.record.name, &tokens, false)));
    if named_near && !request.whole {
        return Ok((named, 0));
    }
    let focus = match &request.place {
        None => options.focus,
        Some(words) => place_named(state, options, words, through_typo, typed_places)?,
    };
    let (Some(focus), categories) = (focus, request.categories) else {
        return Ok((named, 0));
    };
    let of_kinds = |kinds: &[&'static str]| {
        pois_of_categories(
            state,
            kinds,
            Some((focus, BIAS_RADIUS_M)),
            limit,
            &options.countries,
            options.bbox,
            typed_places.request(),
        )
    };
    let narrow = categories::named_by(&request.kind);
    let mut hits = if narrow.is_empty() || narrow.len() == categories.len() {
        of_kinds(&categories)?
    } else {
        let mut hits = of_kinds(&narrow)?;
        for hit in of_kinds(&categories)? {
            if hits.len() < limit && !hits.iter().any(|kept| kept.record_id == hit.record_id) {
                hits.push(hit);
            }
        }
        hits
    };
    if hits.is_empty() {
        return Ok((named, 0));
    }
    for hit in &mut hits {
        hit.highlights = typed_highlights(&options.query, &hit.record.label);
    }
    let kind = if request.whole { hits.len() } else { 0 };
    for hit in named {
        if !hits.iter().any(|kept| kept.record_id == hit.record_id) {
            hits.push(hit);
        }
    }
    Ok((hits, kind))
}

fn name_or_street(hit: &TextSearchHit) -> &str {
    match Layer::parse(&hit.record.layer) {
        Some(Layer::Address | Layer::Interpolation) => street_name(&hit.record),
        _ => &hit.record.name,
    }
}

fn says_name(typed: &str, hit: &TextSearchHit) -> bool {
    search_key(typed)
        .zip(search_key(name_or_street(hit)))
        .is_some_and(|(typed, name)| {
            typed != name && format!(" {typed} ").contains(&format!(" {name} "))
        })
}

fn leads_typed(hit: &TextSearchHit, typed: &str) -> bool {
    search_key(typed)
        .zip(search_key(name_or_street(hit)))
        .is_some_and(|(typed, name)| {
            typed
                .strip_prefix(name.as_str())
                .is_some_and(|rest| rest.starts_with(' '))
        })
}

fn prefer_poi_names(
    state: &AppState,
    options: &TextAutocompleteOptions,
    limit: usize,
    mut hits: Vec<TextSearchHit>,
    request: &crate::search::Request,
) -> Result<(Vec<TextSearchHit>, bool)> {
    let Some(key) = search_key(&options.query) else {
        return Ok((hits, false));
    };
    let first_whole = hits
        .first()
        .is_some_and(|hit| search_key(&hit.record.name).as_ref() == Some(&key));
    for (index, hit) in hits.iter().enumerate() {
        if hit.record.layer == Layer::Poi.as_str()
            && state
                .pack
                .records()
                .names(hit.record_id)?
                .iter()
                .any(|name| search_key(name).as_ref() == Some(&key))
        {
            if index != 0 && !first_whole {
                let hit = hits.remove(index);
                hits.insert(0, hit);
            }
            return Ok((hits, true));
        }
    }
    if first_whole {
        return Ok((hits, false));
    }
    let number = options
        .query
        .split_whitespace()
        .next()
        .filter(|word| word.bytes().all(|byte| byte.is_ascii_digit()));
    if number.is_some_and(|number| {
        hits.iter().any(|hit| {
            hit.record.address.housenumber.as_deref() == Some(number)
                && hit.record.address.street.is_some()
        })
    }) {
        return Ok((hits, false));
    }
    let led = hits.first().is_some_and(|hit| {
        hit.record.layer != Layer::Poi.as_str() && leads_typed(hit, &options.query)
    });
    let names = if led || explained(&options.query, &hits, LastWord::Whole) {
        PoiNames::Whole
    } else {
        PoiNames::Started
    };
    let mut qualified = state.places.qualified_pois(options, names, request)?;
    if qualified.is_empty() || led && !qualified.iter().any(|hit| leads_typed(hit, &options.query))
    {
        return Ok((hits, false));
    }
    hits.retain(|hit| {
        !qualified
            .iter()
            .any(|match_| match_.record_id == hit.record_id)
    });
    qualified.extend(hits);
    qualified.truncate(limit);
    Ok((qualified, true))
}

fn pois_of_categories(
    state: &AppState,
    categories: &[&str],
    focus: Option<([f64; 2], f64)>,
    limit: usize,
    countries: &[String],
    bbox: Option<BoundingBox>,
    request: &crate::search::Request,
) -> Result<Vec<TextSearchHit>> {
    let count = state.places.category_count(categories)?;
    if count == 0 {
        return Ok(Vec::new());
    }
    let walked = match focus {
        Some((point, radius_m)) if countries.is_empty() => state.reverse_geocoder.nearest_pois(
            point,
            radius_m,
            limit,
            count,
            |lon, lat| bbox.is_none_or(|bbox| bbox.contains(lon, lat)),
            |category| categories::holds(categories, category),
        )?,
        _ => None,
    };
    match walked {
        Some(nearest) => nearest
            .into_iter()
            .map(|record_id| {
                Ok(TextSearchHit::of_record(
                    record_id,
                    state.pack.record_summary(record_id)?,
                ))
            })
            .collect(),
        None => state
            .places
            .of_categories(categories, focus, limit, countries, bbox, request),
    }
}

fn place_named(
    state: &AppState,
    options: &TextAutocompleteOptions,
    words: &str,
    towns_only: bool,
    typed: &TypedPlaces<'_>,
) -> Result<Option<[f64; 2]>> {
    let towns = state
        .searcher
        .place_point(words, options.focus, false, typed)?;
    if let Some(point) = towns.near.or(towns.known_abroad) {
        return Ok(Some(point));
    }
    if towns_only {
        return Ok(None);
    }
    let pois = state
        .places
        .place_point(words, options.focus, true, typed)?;
    Ok(pois.near.or(towns.known).or(pois.known))
}

/// Geocode an address
///
/// Geocodes an address to coordinates, given as free text in `q` or as
/// separate fields. Answers are addresses, streets, postcodes and areas,
/// never places: those are `/places`'.
///
/// With `q`, returns the matches best first, as many as `limit`. Matches
/// inside every place the query states come before any outside.
/// Preserve the returned order even when a later result matches more words.
///
/// With the fields, returns the best match or no result. `address` is
/// matched on its own, then checked against `locality`, `region` and
/// `postcode`.
///
/// - A house number missing from the data is interpolated between its
///   neighbours (`accuracy: interpolated`), or answered with its street
///   (`accuracy: street`).
/// - A street matches `postcode` only when postcode data confirms it.
/// - A different house is never returned: `10/1367` matches as written or
///   as 1367, never as house 10.
/// - `geocoding.query` is the form of the address that matched, which can
///   differ from `address`.
#[utoipa::path(
    get,
    path = "/geocode",
    tag = "Geocoding",
    params(
        ("q" = Option<String>, Query,
         description = "The address as free text, such as a full address. Give \
                        `q` or the address fields, not both; a field sent empty \
                        counts as given.",
         example = "10 King Street, Toronto", max_length = 256),
        ("focus" = Option<String>, Query,
         description = "Point to prefer results near, as `lon,lat`. \
                        Breaks ties between equally good matches only.",
         example = "-79.38,43.65"),
        ("bbox" = Option<String>, Query,
         description = "Return only results inside this box, as \
                        `min_lon,min_lat,max_lon,max_lat`. The box cannot cross \
                        the antimeridian.",
         example = "-79.64,43.58,-79.12,43.86"),
        ("address" = Option<String>, Query,
         description = "House number and street, without town or postcode.",
         example = "10 King Street", max_length = 256),
        ("locality" = Option<String>, Query,
         description = "City or town.",
         example = "Toronto", max_length = 256),
        ("region" = Option<String>, Query,
         description = "State, province or region.",
         example = "Ontario", max_length = 256),
        ("postcode" = Option<String>, Query,
         description = "Postal code.", example = "M5V 1A1", max_length = 256),
        ("limit" = Option<usize>, Query,
         description = "With `q`, the most results to return; with the fields, the \
                        candidates to consider, of which at most one is returned. \
                        `0`, the default, lets the server choose.",
         minimum = 0, maximum = 50),
        ("layer" = Option<Layer>, Query,
         description = "Consider only candidates of this layer. An unknown layer \
                        returns `400`."),
        ("country" = Option<String>, Query,
         description = "Return only results in these countries, as comma-separated \
                        ISO 3166-1 alpha-2 codes. A code that is not two letters \
                        returns `400`. A code the Pack does not cover returns no \
                        results.",
         example = "NZ,AU"),
        ("lang" = Option<String>, Query,
         description = "Languages to name results and their areas in, as \
                        comma-separated language codes. The first names each \
                        result and area, falling back to its local name; each \
                        other one goes into `translations` where a name in it \
                        exists. Repeats count once. A malformed code, or more \
                        than 20 distinct codes, returns `400`.",
         example = "fr,de"),
        ("hierarchy" = Option<bool>, Query,
         description = "Whether each result lists every area that covers it in \
                        `hierarchy`. `true` by default.",
         example = false),
    ),
    responses(
        (status = 200,
         description = "The matches best first, or no features when nothing matches.",
         body = ForwardCollection),
        (status = 400, description = "Neither `q` nor `address` is given, `q` and \
                                      an address field are both given, `q` or \
                                      `address` is empty, a field is too long, \
                                      `limit` is too large, or a parameter is \
                                      malformed.",
         body = openapi::Problem, content_type = openapi::PROBLEM_JSON),
        (status = 500, description = "Internal server error.",
         body = openapi::Problem, content_type = openapi::PROBLEM_JSON),
    ),
)]
pub(crate) async fn geocode(
    State(state): State<AppState>,
    params: Result<Query<GeocodeParams>, QueryRejection>,
) -> Result<Json<ForwardCollection>, Problem> {
    let Query(params) = params.map_err(malformed_parameters)?;
    let request = (GEOCODE.prepare)(&state, params)?;
    let worker = state.clone();
    let collection = state
        .lookups
        .run(Class::Standard, move || (GEOCODE.answer)(&worker, request))
        .await?;
    Ok(Json(collection))
}

/// Geocode a batch of addresses
///
/// The body is a JSON array of items, at most the server's item limit (1000
/// by default). Each takes the parameters `GET /geocode` takes, plus an
/// optional `id` echoed in its result. The request's own query-string
/// parameters apply to every item, and an item's own fields override them:
/// `?country=CA` scopes every item to Canada.
/// `QUERY` takes the same body and answers the same: `POST` is for clients
/// that cannot send `QUERY`.
///
/// Each result's `response` is exactly what `GET` returns for its item, and
/// its `error` the Problem `GET` would return. Results are in input order,
/// one per item, and a bad item never fails the batch.
#[utoipa::path(
    post,
    path = "/geocode",
    tag = "Geocoding",
    params(
        ("q" = Option<String>, Query,
         description = "The address as free text. Applies to every item; an item's \
                        own field overrides it.",
         max_length = 256),
        ("address" = Option<String>, Query,
         description = "House number and street, without town or postcode. Applies \
                        to every item; an item's own field overrides it.",
         max_length = 256),
        ("locality" = Option<String>, Query,
         description = "City or town. Applies to every item; an item's own field \
                        overrides it.",
         max_length = 256),
        ("region" = Option<String>, Query,
         description = "State, province or region. Applies to every item; an \
                        item's own field overrides it.",
         max_length = 256),
        ("postcode" = Option<String>, Query,
         description = "Postal code. Applies to every item; an item's own field \
                        overrides it.",
         max_length = 256),
        ("limit" = Option<usize>, Query,
         description = "Number of candidates to consider. Applies to every item; \
                        an item's own field overrides it.",
         minimum = 0, maximum = 50),
        ("layer" = Option<Layer>, Query,
         description = "Consider only candidates of this layer. Applies to every \
                        item; an item's own field overrides it."),
        ("country" = Option<String>, Query,
         description = "Comma-separated ISO 3166-1 alpha-2 codes. Applies to every \
                        item; an item's own field overrides it.",
         example = "CA"),
    ),
    request_body(content = Vec<openapi::GeocodeItem>, content_type = "application/json"),
    responses(
        (status = 200, description = "One result per item, in input order.",
         body = openapi::ForwardBatch),
        (status = 400, description = "The body is not a JSON array of objects, or the \
                                      query string did not parse.",
         body = openapi::Problem, content_type = openapi::PROBLEM_JSON),
        (status = 413, description = "More items than the server's limit, or a body over its cap.",
         body = openapi::Problem, content_type = openapi::PROBLEM_JSON),
        (status = 415, description = "The body was not sent as `application/json`.",
         body = openapi::Problem, content_type = openapi::PROBLEM_JSON),
        (status = 500, description = "The batch failed inside the server.",
         body = openapi::Problem, content_type = openapi::PROBLEM_JSON),
        (status = 503, description = "Every slot batches and jobs share is taken. Retry after the \
                                      `Retry-After` header's seconds.",
         body = openapi::Problem, content_type = openapi::PROBLEM_JSON),
    ),
)]
pub(crate) async fn geocode_batch(State(state): State<AppState>, request: Request) -> Response {
    batch::run(state, GEOCODE, request).await
}

pub(crate) const GEOCODE: Lookup<
    GeocodeParams,
    Named<GeocodeRequest>,
    ForwardCollection,
    [String; 3],
> = Lookup {
    route: "/geocode",
    prepare: |state, params| {
        Ok(Named {
            languages: parse_lang(&params.lang)?,
            lists_hierarchy: params.hierarchy.unwrap_or(true),
            request: geocode_request(state, params)?,
        })
    },
    place: |named| geocode_place(&named.request),
    answer: |state, named| {
        let mut collection = geocode_answer(state, named.request)?;
        if named.lists_hierarchy {
            collection.list_hierarchies(&state.pack)?;
        }
        api::localize_forward_with_streets(
            &state.pack,
            state.searcher.spatial(),
            &mut collection,
            &named.languages,
        )?;
        Ok(collection)
    },
};

#[derive(Debug, Clone)]
pub(crate) enum GeocodeRequest {
    Text(TextSearchOptions),
    Fields {
        options: AddressGeocodeOptions,
        focus: Option<[f64; 2]>,
        bbox: Option<crate::search::BoundingBox>,
    },
}

fn geocode_request(_: &AppState, params: GeocodeParams) -> Result<GeocodeRequest, Problem> {
    let fields = [
        &params.address,
        &params.locality,
        &params.region,
        &params.postcode,
    ]
    .into_iter()
    .any(Param::is_sent);
    let q = match (&params.q, fields) {
        (Param::Empty | Param::Value(_), true) => {
            return Err(Problem::malformed_parameter(
                "give the address as q or as address, locality, region and postcode, not both",
            )
            .with_invalid_params(vec![InvalidParam::new("q", "given with address fields")]));
        }
        (Param::Empty, false) => return Err(bounds::empty_query()),
        (Param::Value(q), false) => q.clone(),
        (Param::Missing, _) => {
            return Ok(GeocodeRequest::Fields {
                options: geocode_fields(&params)?,
                focus: bounds::parse_focus(&params.focus)?,
                bbox: bounds::parse_bbox(&params.bbox)?,
            });
        }
    };
    let mut options = text_request(TextParams {
        q,
        limit: params.limit,
        country: params.country,
        focus: params.focus,
        bbox: params.bbox,
    })?;
    options.layer = parse_layer(&params.layer)?.map(|layer| layer.as_str().to_string());
    Ok(GeocodeRequest::Text(options))
}

fn geocode_fields(params: &GeocodeParams) -> Result<AddressGeocodeOptions, Problem> {
    let address = params
        .address
        .value()
        .and_then(|address| bounds::validate_query(address).ok())
        .ok_or_else(|| Problem::invalid_query("give q, or address with its other fields"))?;
    let locality = context_field(&params.locality)?;
    let region = context_field(&params.region)?;
    let postcode = context_field(&params.postcode)?;
    bounds::validate_search_limit(params.limit)?;
    let layer = parse_layer(&params.layer)?;
    Ok(AddressGeocodeOptions {
        address,
        locality,
        region,
        postcode,
        limit: params.limit,
        layer: layer.map(|layer| layer.as_str().to_string()),
        countries: parse_countries(&params.country)?,
    })
}

fn context_field(field: &Param) -> Result<Option<String>, Problem> {
    field.value().map(bounds::validate_query_length).transpose()
}

fn geocode_place(request: &GeocodeRequest) -> [String; 3] {
    let field = |value: &Option<String>| value.as_deref().unwrap_or_default().to_lowercase();
    match request {
        GeocodeRequest::Fields { options, .. } => [
            field(&options.postcode).replace(' ', ""),
            field(&options.region),
            field(&options.locality),
        ],
        GeocodeRequest::Text(options) => {
            [String::new(), String::new(), options.query.to_lowercase()]
        }
    }
}

fn geocode_answer(state: &AppState, request: GeocodeRequest) -> Result<ForwardCollection> {
    let (query, hits, focus) = match request {
        GeocodeRequest::Text(options) => {
            let hits = state.searcher.search(&options)?;
            (options.query, hits, options.focus)
        }
        GeocodeRequest::Fields {
            options,
            focus,
            bbox,
        } => {
            match state
                .searcher
                .geocode_address_scoped(&options, focus, bbox)?
            {
                Some(found) => (found.query, vec![found.hit], focus),
                None => (options.address, Vec::new(), focus),
            }
        }
    };
    let mut collection = api::forward_collection(&state.pack, query, hits)?;
    api::distinct_place_labels(&mut collection);
    api::measure_from(&mut collection, focus);
    Ok(collection)
}

/// Reverse geocode a point
///
/// Returns the nearest address or street to a point, followed by the areas
/// that contain the point, most precise first. Only the first result carries
/// `distance_m`. With `layer`, returns only the nearest result of that layer.
#[utoipa::path(
    get,
    path = "/reverse",
    tag = "Geocoding",
    params(
        ("lon" = f64, Query, description = "Longitude in degrees.",
         example = -79.3832, minimum = -180.0, maximum = 180.0),
        ("lat" = f64, Query, description = "Latitude in degrees.",
         example = 43.6532, minimum = -90.0, maximum = 90.0),
        ("layer" = Option<Layer>, Query,
         description = "Return only the nearest result of this layer, or for an area \
                        layer the area of that layer the point lies in, and no other \
                        area. An unknown layer returns `400`."),
        ("limit" = Option<usize>, Query,
         description = "How many results of `layer` to return, nearest first, up to \
                        50. Default and 0 mean 1. Above 1 it needs `layer`. A point \
                        lies in one area of each layer, so an area layer returns at \
                        most one.",
         minimum = 0, maximum = 50),
        ("radius" = Option<f64>, Query,
         description = "How far to look for the nearest address, street or place, in \
                        metres, up to 1000. Default 30. Areas hold the point, so it \
                        does not bound them.",
         example = 150, minimum = 0.0, maximum = 1000.0),
        ("accuracy_m" = Option<f64>, Query,
         description = "Point uncertainty in metres. A circle crossing an area boundary marks that level ambiguous and includes the adjacent names.",
         example = 20, minimum = 0.0, maximum = 1000.0),
        ("lang" = Option<String>, Query,
         description = "Languages to name results and their areas in, as \
                        comma-separated language codes. The first names each \
                        result and area, falling back to its local name; each \
                        other one goes into `translations` where a name in it \
                        exists. Repeats count once. A malformed code, or more \
                        than 20 distinct codes, returns `400`.",
         example = "fr,de"),
        ("hierarchy" = Option<bool>, Query,
         description = "Whether each result lists every area that covers it in \
                        `hierarchy`. `true` by default.",
         example = false),
    ),
    responses(
        (status = 200, description = "Results at the point, most precise first. \
                                      `features` is empty when nothing is near.",
         body = ReverseCollection),
        (status = 400, description = "`lon` or `lat` is missing or out of range, \
                                      `layer` is unknown, `limit` is out of range or \
                                      above 1 with no `layer`, or `radius` is out of \
                                      range.",
         body = openapi::Problem, content_type = openapi::PROBLEM_JSON),
        (status = 500, description = "Internal server error.",
         body = openapi::Problem, content_type = openapi::PROBLEM_JSON),
    ),
)]
pub(crate) async fn reverse(
    State(state): State<AppState>,
    params: Result<Query<ReverseParams>, QueryRejection>,
) -> Result<Json<ReverseCollection>, Problem> {
    let Query(params) = params.map_err(malformed_parameters)?;
    let request = (REVERSE.prepare)(&state, params)?;
    let worker = state.clone();
    let collection = state
        .lookups
        .run(Class::Interactive, move || {
            (REVERSE.answer)(&worker, request)
        })
        .await?;
    Ok(Json(collection))
}

/// Reverse geocode a batch of points
///
/// The body is a JSON array of items, at most the server's item limit (1000
/// by default). Each takes the parameters `GET /reverse` takes, plus an
/// optional `id` echoed in its result.
/// `QUERY` takes the same body and answers the same: `POST` is for clients
/// that cannot send `QUERY`.
///
/// Each result's `response` is exactly what `GET` returns for its item, and
/// its `error` the Problem `GET` would return. Results are in input order,
/// one per item, and a bad item never fails the batch.
#[utoipa::path(
    post,
    path = "/reverse",
    tag = "Geocoding",
    params(
        ("lon" = Option<f64>, Query,
         description = "Longitude in degrees. Applies to every item; an item's own \
                        field overrides it.",
         minimum = -180.0, maximum = 180.0),
        ("lat" = Option<f64>, Query,
         description = "Latitude in degrees. Applies to every item; an item's own \
                        field overrides it.",
         minimum = -90.0, maximum = 90.0),
        ("layer" = Option<Layer>, Query,
         description = "Return only results of this layer. Applies to every item; an \
                        item's own field overrides it."),
        ("accuracy_m" = Option<f64>, Query,
         description = "Point uncertainty in metres. Applies to every item; an item's own field overrides it.",
         minimum = 0.0, maximum = 1000.0),
    ),
    request_body(content = Vec<openapi::ReverseItem>, content_type = "application/json"),
    responses(
        (status = 200, description = "One result per item, in input order.",
         body = openapi::ReverseBatch),
        (status = 400, description = "The body is not a JSON array of objects, or the \
                                      query string did not parse.",
         body = openapi::Problem, content_type = openapi::PROBLEM_JSON),
        (status = 413, description = "More items than the server's limit, or a body over its cap.",
         body = openapi::Problem, content_type = openapi::PROBLEM_JSON),
        (status = 415, description = "The body was not sent as `application/json`.",
         body = openapi::Problem, content_type = openapi::PROBLEM_JSON),
        (status = 500, description = "The batch failed inside the server.",
         body = openapi::Problem, content_type = openapi::PROBLEM_JSON),
        (status = 503, description = "Every slot batches and jobs share is taken. Retry after the \
                                      `Retry-After` header's seconds.",
         body = openapi::Problem, content_type = openapi::PROBLEM_JSON),
    ),
)]
pub(crate) async fn reverse_batch(State(state): State<AppState>, request: Request) -> Response {
    batch::run(state, REVERSE, request).await
}

pub(crate) const REVERSE: Lookup<ReverseParams, Named<ReverseRequest>, ReverseCollection, u64> =
    Lookup {
        route: "/reverse",
        prepare: |state, params| {
            Ok(Named {
                languages: parse_lang(&params.lang)?,
                lists_hierarchy: params.hierarchy.unwrap_or(true),
                request: reverse_request(state, params)?,
            })
        },
        place: |named| reverse_place(&named.request.options),
        answer: |state, named| {
            let mut collection = reverse_answer(state, named.request)?;
            if named.lists_hierarchy {
                collection.list_hierarchies(&state.pack)?;
            }
            api::localize_reverse_with_streets(
                &state.pack,
                state.searcher.spatial(),
                &mut collection,
                &named.languages,
            )?;
            Ok(collection)
        },
    };

fn reverse_request(_: &AppState, params: ReverseParams) -> Result<ReverseRequest, Problem> {
    let ReverseParams {
        lon,
        lat,
        layer,
        limit,
        radius,
        accuracy_m,
        lang: _,
        hierarchy: _,
    } = params;
    bounds::validate_coords(lon, lat)?;
    let radius_m = radius.unwrap_or(crate::reverse::DEFAULT_RADIUS_M);
    if !(radius_m > 0.0 && radius_m <= crate::reverse::MAX_RADIUS_M) {
        let reason = format!(
            "must be a number of metres above 0 and at most {}",
            crate::reverse::MAX_RADIUS_M
        );
        return Err(Problem::malformed_parameter(format!("radius {reason}"))
            .with_invalid_params(vec![InvalidParam::new("radius", &reason)]));
    }
    if accuracy_m.is_some_and(|accuracy| !(0.0..=crate::reverse::MAX_RADIUS_M).contains(&accuracy))
    {
        let reason = "must be a number of metres from 0 to 1000";
        return Err(Problem::malformed_parameter(format!("accuracy_m {reason}"))
            .with_invalid_params(vec![InvalidParam::new("accuracy_m", reason)]));
    }
    let layer = parse_layer(&layer)?;
    let limit = limit.max(1);
    bounds::validate_search_limit(limit)?;
    if limit > 1 && layer.is_none() {
        let reason = "above 1 needs a layer, since without one the answer is the point's areas";
        return Err(Problem::malformed_parameter(format!("limit {reason}"))
            .with_invalid_params(vec![InvalidParam::new("limit", reason)]));
    }
    Ok(ReverseRequest {
        options: GeocodeOptions {
            lon,
            lat,
            layer,
            radius_m,
        },
        accuracy_m,
        limit,
    })
}

fn reverse_place(options: &GeocodeOptions) -> u64 {
    hilbert_key(
        (options.lon * 1e7).round() as i32,
        (options.lat * 1e7).round() as i32,
    )
}

fn reverse_answer(state: &AppState, request: ReverseRequest) -> Result<ReverseCollection> {
    let ReverseRequest {
        options,
        accuracy_m,
        limit,
    } = request;
    let Some(layer) = options.layer.filter(|_| limit > 1) else {
        let response = state
            .reverse_geocoder
            .reverse_with_accuracy(options, accuracy_m)?;
        return api::reverse_collection(&state.pack, &response);
    };
    let nearest = state
        .reverse_geocoder
        .reverse_nearest_with_accuracy(options, layer, limit, accuracy_m)?;
    nearest_collection(state, options, &nearest)
}

pub(crate) async fn reverse_addresses_where(
    state: &AppState,
    query: Result<Query<ReverseParams>, QueryRejection>,
    accept: impl Fn(&AppState, crate::pack::RowIndex) -> Result<bool> + Send + 'static,
) -> Result<ReverseCollection, Problem> {
    let Query(query) = query.map_err(malformed_parameters)?;
    let request = reverse_request(state, query)?;
    let worker = state.clone();
    state
        .lookups
        .run(Class::Interactive, move || {
            let nearest = worker.reverse_geocoder.reverse_addresses_where(
                request.options,
                request.accuracy_m,
                request.limit,
                |id| accept(&worker, id),
            )?;
            nearest_collection(&worker, request.options, &nearest)
        })
        .await
}

fn nearest_collection(
    state: &AppState,
    options: GeocodeOptions,
    nearest: &[crate::reverse::GeocodeResponse],
) -> Result<ReverseCollection> {
    let mut collection = api::reverse_collection(
        &state.pack,
        &crate::reverse::GeocodeResponse {
            lon: options.lon,
            lat: options.lat,
            result: None,
        },
    )?;
    for response in nearest {
        collection
            .features
            .extend(api::reverse_collection(&state.pack, response)?.features);
    }
    for feature in collection.features.iter_mut().skip(1) {
        feature.properties.area_evidence.clear();
    }
    collection.geocoding.attribution = api::attribution(
        &state.pack,
        collection
            .features
            .iter()
            .map(|feature| &feature.properties.common),
    );
    Ok(collection)
}

#[cfg(test)]
pub(crate) mod router_tests {
    use std::collections::BTreeMap;
    use std::path::Path;

    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode, header};
    use tower::ServiceExt;

    use std::num::{NonZeroU64, NonZeroUsize};
    use std::sync::LazyLock;
    use std::time::Duration;

    use tokio::task;

    use super::*;
    use crate::error::Error;
    use crate::geo::point_geometry;
    use crate::http::request_id;
    use crate::http::test_records::{address, house, place, poi};
    use crate::http::test_reply::{Reply, get_ok, send};
    use crate::pack::fixture::PackFixture;
    use crate::stop;

    #[test]
    fn a_kind_word_of_one_or_two_letters_does_not_lead() {
        assert!(!long_enough_for_a_kind("ut"));
        assert!(!long_enough_for_a_kind(" z "));
        assert!(long_enough_for_a_kind("zoo"));
        assert!(long_enough_for_a_kind("a b c"));
    }
    use crate::record::{
        AddressComponents, AddressRecord, LocationPrecision, ObjectType, SourceProvenance,
    };
    use crate::runtime::{build_router, run};
    use crate::test_support::TempDir;
    use std::net::SocketAddr;
    use tokio::net::TcpListener;
    use tower_http::compression::CompressionLayer;

    pub(crate) static KING: LazyLock<TempDir> = LazyLock::new(|| shared("router-king", write_pack));
    static FEATURES: LazyLock<TempDir> =
        LazyLock::new(|| shared("router-features", write_features_pack));

    fn shared(name: &str, write: fn(&Path)) -> TempDir {
        let dir = TempDir::new(name);
        write(&dir);
        dir
    }

    fn open(pack: &Path, jobs: &Path, limits: Limits) -> AppState {
        AppState::open(pack, jobs, limits).expect("open the pack")
    }

    fn king_state(jobs: &Path, limits: Limits) -> AppState {
        open(&KING, jobs, limits)
    }

    fn features_state(jobs: &Path) -> AppState {
        open(&FEATURES, jobs, Limits::PATIENT)
    }

    fn features_router(name: &str) -> (TempDir, Router) {
        let jobs = TempDir::new(name);
        let router = build_router(features_state(&jobs), None, None);
        (jobs, router)
    }

    fn king_router(name: &str) -> (TempDir, Router) {
        let jobs = TempDir::new(name);
        let router = build_router(king_state(&jobs, Limits::PATIENT), None, None);
        (jobs, router)
    }

    #[derive(Default)]
    struct Areas {
        country_codes:
            std::collections::HashMap<crate::pack::RowIndex, crate::country::CountryCode>,
        subdivision_codes: std::collections::HashMap<crate::pack::RowIndex, String>,
        language_names:
            std::collections::HashMap<crate::pack::RowIndex, crate::pack::LanguageNames>,
        context_names: std::collections::HashMap<crate::pack::RowIndex, Vec<String>>,
        default_languages: std::collections::HashMap<crate::pack::RowIndex, String>,
    }

    impl Areas {
        fn replace_writer_maps(&self, writer: &mut PackFixture) {
            writer.set_country_codes(self.country_codes.clone());
            writer.set_subdivision_codes(self.subdivision_codes.clone());
            writer.set_language_names(self.language_names.clone());
            writer.set_context_names(self.context_names.clone());
            writer.set_default_languages(self.default_languages.clone());
        }
    }

    fn write_features_pack(dir: &Path) {
        let mut writer = PackFixture::create(dir).expect("writer");
        let mut areas = Areas::default();
        write_poi_cafes(&mut writer);
        let town = write_shaped(&mut writer);
        let zones = write_zoned(&mut writer);
        write_entered(&mut writer);
        write_stated_names(&mut writer, &mut areas);
        let canada = write_canada(&mut writer, &mut areas);
        write_lined(&mut writer, &canada);
        write_matched(&mut writer, &canada);
        write_named_pois(&mut writer);
        writer
            .add(
                &poi(1701, "Kistler House", "building:house", [-79.0, 53.0]).into(),
                None,
            )
            .expect("house");
        write_reverse_houses(&mut writer);
        write_reverse_streets(&mut writer);
        writer.set_extents(vec![(
            town,
            crate::geo::Extent::from_sides([-796_000_000, 454_000_000, -794_000_000, 456_000_000]),
        )]);
        writer.set_timezones(
            vec![
                "America/Toronto".to_string(),
                "America/Winnipeg".to_string(),
                "America/Detroit".to_string(),
            ],
            zones,
        );
        writer.finish().expect("finish");
    }

    fn write_pack(dir: &Path) {
        let _ = std::fs::remove_dir_all(dir);
        let mut writer = PackFixture::create(dir).expect("writer");
        for (object_id, number, street, postcode, lon) in [
            (1, "10", "King Street", Some("M5V 1A1"), -79.0),
            (2, "20", "Queen Street", None, -79.1),
        ] {
            writer
                .add(
                    &AddressRecord {
                        building: None,
                        access: Vec::new(),
                        disputed: false,
                        street_postcodes: Vec::new(),
                        address: AddressComponents {
                            locality: Some("Toronto".to_string()),
                            postcode: postcode.map(str::to_string),
                            ..address(number, street)
                        },
                        geometry: point_geometry(lon, 43.0),
                        location_precision: LocationPrecision::Point,
                        source: SourceProvenance {
                            dataset: "osm".to_string(),
                            object_type: ObjectType::Node,
                            object_id,
                            tags: Some(BTreeMap::new()),
                        },
                    }
                    .into(),
                    None,
                )
                .expect("write address");
        }
        writer.finish().expect("finish");
    }

    pub(crate) fn state_for(pack_dir: &Path, ready: bool) -> AppState {
        state_with(pack_dir, ready, Limits::PATIENT)
    }

    fn state_with(pack_dir: &Path, ready: bool, limits: Limits) -> AppState {
        let state = AppState::open(pack_dir, &pack_dir.with_extension("jobs"), limits)
            .expect("open shared pack");
        state.ready.store(ready, Ordering::Release);
        state
    }

    fn limits_with(change: impl FnOnce(&mut Limits)) -> Limits {
        let mut limits = Limits::PATIENT;
        change(&mut limits);
        limits
    }

    fn request(method: &str, uri: &str) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .body(Body::empty())
            .unwrap()
    }

    fn write_named_pois(writer: &mut PackFixture) {
        use crate::record::{PoiRecord, Prominence};
        for (id, name, alias, category, street, town, lon, importance) in [
            (
                701,
                "Harbor Tower",
                "Harbor Lookout",
                "tourism:attraction",
                "Bridge Street",
                "Fairview",
                -79.0,
                10,
            ),
            (
                702,
                "Garden Tower",
                "",
                "man_made:tower",
                "Park Street",
                "Fairview",
                -79.2,
                250,
            ),
            (
                703,
                "Juniper Coffee",
                "",
                "amenity:cafe",
                "Bridge Street",
                "Fairview",
                -79.0,
                10,
            ),
            (
                704,
                "Juniper Coffee",
                "",
                "amenity:cafe",
                "Park Street",
                "Lakeside",
                -79.2,
                250,
            ),
        ] {
            writer
                .add(
                    &PoiRecord {
                        alt_names: (!alias.is_empty())
                            .then(|| alias.to_string())
                            .into_iter()
                            .collect(),
                        address: Some(AddressComponents {
                            locality: Some(town.to_string()),
                            ..address("10", street)
                        }),
                        prominence: Prominence {
                            importance,
                            ..Default::default()
                        },
                        ..poi(id, name, category, [lon, 55.0])
                    }
                    .into(),
                    None,
                )
                .expect("POI");
        }
    }

    #[tokio::test]
    async fn named_pois_keep_their_rank_in_mixed_search() {
        let (_dir, router) = features_router("named-poi-order");
        for route in ["autocomplete", "places"] {
            for (query, id) in [
                ("Harbor Tower", "osm:node:701"),
                ("Harbor Lookout", "osm:node:701"),
                ("Juniper Coffee", "osm:node:704"),
                ("Juniper Coffee, Fairview", "osm:node:703"),
                ("Juniper Coffee, Bridge St", "osm:node:703"),
                ("Juniper Coffee Bridge St", "osm:node:703"),
                ("Juniper Coffee, Bridge St, Fairview", "osm:node:703"),
            ] {
                let params = serde_urlencoded::to_string([
                    ("q", query),
                    ("focus", "-79.2,55"),
                    ("limit", "5"),
                ])
                .expect("query");
                let answer = get_ok(&router, &format!("/{route}?{params}")).await;
                assert_eq!(
                    answer["features"][0]["properties"]["id"], id,
                    "{route}: {query}",
                );
            }
        }
    }

    #[tokio::test]
    async fn health_endpoints_reflect_readiness() {
        let jobs = TempDir::new("health");
        let missing = TempDir::new("health-missing");
        let demo = missing.join("demo");
        let no_basemap = missing.join("basemap.pmtiles");

        let router = build_router(
            king_state(&jobs, Limits::PATIENT),
            Some(&demo),
            Some(&no_basemap),
        );
        assert_eq!(
            send(&router, request("GET", "/healthz")).await.status,
            StatusCode::OK
        );
        assert_eq!(
            send(&router, request("GET", "/readyz")).await.status,
            StatusCode::OK
        );

        let not_ready = king_state(&jobs, Limits::PATIENT);
        not_ready.ready.store(false, Ordering::Release);
        let not_ready = build_router(not_ready, Some(&demo), Some(&no_basemap));
        assert_eq!(
            send(&not_ready, request("GET", "/readyz")).await.status,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn version_names_the_build_and_the_pack() {
        let jobs = TempDir::new("version");
        let reader = Reader::open(&*KING).expect("pack");
        let manifest = reader.manifest();
        let router = build_router(king_state(&jobs, Limits::PATIENT), None, None);

        let reply = send(&router, request("GET", "/version")).await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(reply.content_type(), "application/json");
        assert_eq!(
            reply.json(),
            serde_json::json!({
                "version": env!("CARGO_PKG_VERSION"),
                "pack": {
                    "id": format!("{:016x}", reader.container().fingerprint()),
                    "schema_version": manifest.schema_version,
                    "built_by": manifest.crate_version,
                    "built_at_unix": manifest.built_at_unix,
                },
            })
        );
        let body = String::from_utf8_lossy(&reply.body);
        for path in [&**KING, reader.path()] {
            let path = path.to_string_lossy();
            assert!(!body.contains(path.as_ref()), "{path} in {body}");
        }

        assert_eq!(
            send(&router, request("HEAD", "/version")).await.status,
            StatusCode::METHOD_NOT_ALLOWED
        );
    }

    #[tokio::test]
    async fn reverse_looks_as_far_as_its_radius() {
        let (_jobs, router) = king_router("reverse-radius");
        let at = "/reverse?lon=-79.0&lat=43.0006";
        let answer = get_ok(&router, at).await;
        assert_eq!(answer["features"], serde_json::json!([]), "{}", answer);

        let reply = send(&router, request("GET", &format!("{at}&radius=100"))).await;
        let house = &reply.json()["features"][0]["properties"];
        assert_eq!(house["name"], "10 King Street", "{}", reply.json());
        let distance = house["distance_m"].as_f64().expect("distance");
        assert!((66.0..68.0).contains(&distance), "{distance}");

        for radius in ["0", "-5", "1001", "NaN"] {
            let reply = send(&router, request("GET", &format!("{at}&radius={radius}"))).await;
            assert_eq!(reply.status, StatusCode::BAD_REQUEST, "radius {radius}");
            assert_eq!(reply.json()["invalid_params"][0]["name"], "radius");
        }
    }

    #[tokio::test]
    async fn basemap_is_served_raw_with_range_support() {
        let jobs = TempDir::new("basemap");
        let missing = TempDir::new("basemap-missing");
        let demo = missing.join("demo");
        let files = TempDir::new("basemap-file");
        let basemap = files.join("basemap.pmtiles");
        std::fs::write(&basemap, vec![0u8; 600_000]).expect("write basemap");

        let router = build_router(
            king_state(&jobs, Limits::PATIENT),
            Some(&demo),
            Some(&basemap),
        );

        let mut req = request("GET", "/basemap.pmtiles");
        req.headers_mut().insert(
            header::RANGE,
            header::HeaderValue::from_static("bytes=0-511999"),
        );
        let reply = send(&router, req).await;
        assert_eq!(reply.status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(reply.body.len(), 512_000);

        let reply = send(&router, request("GET", "/basemap.pmtiles")).await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(reply.body.len(), 600_000);

        let reply = send(&router, request("HEAD", "/basemap.pmtiles")).await;
        assert_eq!(reply.status, StatusCode::OK);
    }

    fn failing_router(log: &ErrorLog) -> Router {
        Router::new()
            .route(
                "/error",
                axum::routing::get(|| async {
                    blocking(|| -> Result<()> {
                        Err(Error::Inconsistent(
                            "section offset past end of file".into(),
                        ))
                    })
                    .await
                }),
            )
            .route(
                "/panic",
                axum::routing::get(|| async {
                    blocking(|| -> Result<()> { panic!("label {} out of range", 7) }).await
                }),
            )
            .layer(middleware::from_fn_with_state(
                log.clone(),
                request_id::propagate,
            ))
    }

    fn log_lines(log: &ErrorLog) -> Vec<serde_json::Value> {
        log.lines()
            .iter()
            .map(|line| serde_json::from_str(line).expect("log line is JSON"))
            .collect()
    }

    #[tokio::test]
    async fn internal_error_is_a_bare_500_with_its_cause_logged() {
        let log = ErrorLog::capture();
        let mut tagged = request("GET", "/error?q=12%20Private%20Lane");
        tagged
            .headers_mut()
            .insert("cf-ray", header::HeaderValue::from_static("ray-500"));
        let reply = send(&failing_router(&log), tagged).await;

        assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(reply.content_type(), "application/problem+json");
        assert_eq!(reply.header("x-request-id"), Some("ray-500"));
        let body = reply.json();
        assert_eq!(body["error_code"], "internal_error");
        assert_eq!(body["request_id"], "ray-500");
        assert!(body.get("detail").is_none());
        assert!(!body.to_string().contains("section offset"));

        let lines = log_lines(&log);
        assert_eq!(lines.len(), 1);
        let line = &lines[0];
        assert_eq!(line["level"], "error");
        assert_eq!(line["request_id"], "ray-500");
        assert_eq!(line["route"], "/error");
        assert_eq!(line["status"], 500);
        assert!(line["latency_ms"].is_u64());
        assert_eq!(
            line["cause"],
            "Pack is inconsistent: section offset past end of file"
        );
        assert!(!log.lines()[0].contains("Private"));
    }

    #[tokio::test]
    async fn panic_in_blocking_work_is_logged_with_its_message() {
        let log = ErrorLog::capture();
        let reply = send(&failing_router(&log), request("GET", "/panic")).await;

        assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!reply.json().to_string().contains("out of range"));
        let lines = log_lines(&log);
        assert_eq!(lines.len(), 1);
        assert_eq!(
            lines[0]["cause"],
            "blocking task panicked: label 7 out of range"
        );
        assert_eq!(
            lines[0]["request_id"].as_str(),
            reply.header("x-request-id")
        );
    }

    #[tokio::test]
    async fn user_errors_are_not_logged() {
        let jobs = TempDir::new("user-errors");
        let missing = TempDir::new("user-errors-missing");
        let demo = missing.join("demo");
        let no_basemap = missing.join("basemap.pmtiles");
        let log = ErrorLog::capture();
        let mut state = king_state(&jobs, Limits::PATIENT);
        state.error_log = log.clone();
        let router = build_router(state, Some(&demo), Some(&no_basemap));

        for (method, uri, status, error_code) in [
            (
                "GET",
                "/geocode?q=",
                StatusCode::BAD_REQUEST,
                "invalid_query",
            ),
            (
                "GET",
                "/geocode?q=king&limit=abc",
                StatusCode::BAD_REQUEST,
                "malformed_parameter",
            ),
            (
                "GET",
                "/geocode?q=king&limit=999999",
                StatusCode::BAD_REQUEST,
                "limit_too_large",
            ),
            (
                "GET",
                "/autocomplete?q=kin&layer=bogus",
                StatusCode::BAD_REQUEST,
                "malformed_parameter",
            ),
            (
                "GET",
                "/reverse?lon=999&lat=0",
                StatusCode::BAD_REQUEST,
                "invalid_coordinate",
            ),
            ("GET", "/does-not-exist", StatusCode::NOT_FOUND, "not_found"),
            (
                "POST",
                "/autocomplete",
                StatusCode::METHOD_NOT_ALLOWED,
                "method_not_allowed",
            ),
            (
                "PUT",
                "/places",
                StatusCode::METHOD_NOT_ALLOWED,
                "method_not_allowed",
            ),
            (
                "POST",
                "/places",
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "unsupported_media_type",
            ),
            (
                "POST",
                "/geocode",
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "unsupported_media_type",
            ),
            ("GET", "/geocode?q=King%20Street", StatusCode::OK, ""),
        ] {
            let reply = send(&router, request(method, uri)).await;
            assert_eq!(reply.status, status, "{method} {uri}");
            assert!(reply.header("x-request-id").is_some(), "{method} {uri}");
            if status != StatusCode::OK {
                assert_eq!(reply.content_type(), "application/problem+json");
                assert_eq!(reply.json()["error_code"], error_code, "{method} {uri}");
                assert_eq!(
                    reply.json()["request_id"].as_str(),
                    reply.header("x-request-id")
                );
            }
        }
        assert!(log.lines().is_empty());
    }

    fn batch_request(method: &str, uri: &str, body: impl Into<String>) -> Request<Body> {
        typed_request(method, uri, "application/json", body)
    }

    fn upload(uri: &str, content_type: &str, body: &str) -> Request<Body> {
        typed_request("POST", uri, content_type, body)
    }

    fn typed_request(
        method: &str,
        uri: &str,
        content_type: &str,
        body: impl Into<String>,
    ) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header(header::CONTENT_TYPE, content_type)
            .body(Body::from(body.into()))
            .unwrap()
    }

    fn feature_ids(answer: &serde_json::Value) -> Vec<String> {
        answer["features"]
            .as_array()
            .expect("features")
            .iter()
            .map(|feature| {
                feature["properties"]["id"]
                    .as_str()
                    .expect("id")
                    .to_string()
            })
            .collect()
    }

    fn result_statuses(body: &serde_json::Value) -> Vec<u64> {
        body["results"]
            .as_array()
            .expect("results")
            .iter()
            .map(|result| result["status"].as_u64().expect("status"))
            .collect()
    }

    async fn batch_results(
        router: &Router,
        method: &str,
        route: &str,
        body: &str,
    ) -> serde_json::Value {
        let reply = send(router, batch_request(method, route, body)).await;
        assert_eq!(reply.status, StatusCode::OK, "{method} {route}");
        reply.json()["results"].clone()
    }

    async fn job_lines(router: &Router, uri: &str, rows: &str) -> Vec<serde_json::Value> {
        let reply = send(router, upload(uri, "application/jsonl", rows)).await;
        assert_eq!(reply.status, StatusCode::CREATED);
        let mut lines = std::str::from_utf8(&reply.body)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>();
        lines.sort_by_key(|line| line["row"].as_u64());
        lines
    }

    async fn job_csv(router: &Router, uri: &str, rows: &str) -> Vec<BTreeMap<String, String>> {
        let reply = send(router, upload(uri, "text/csv", rows)).await;
        assert_eq!(reply.status, StatusCode::CREATED);
        csv_rows(&reply.body)
    }

    fn csv_rows(body: &[u8]) -> Vec<BTreeMap<String, String>> {
        let mut reader = csv::Reader::from_reader(body);
        let headers = reader.headers().expect("headers").clone();
        reader
            .records()
            .map(|record| {
                let record = record.expect("record");
                headers
                    .iter()
                    .zip(record.iter())
                    .map(|(name, value)| (name.to_string(), value.to_string()))
                    .collect()
            })
            .collect()
    }

    fn write_poi_cafes(writer: &mut PackFixture) {
        use crate::record::{Contact, PoiDetails, PoiRecord};
        let cafe = |id: i64, name: &str, lon: f64, details| PoiRecord {
            details,
            ..poi(id, name, "amenity:cafe", [lon, 44.0])
        };
        let stated = PoiDetails::stated(
            Contact::stated(
                Some("+1 (416) 555-0111".to_string()),
                Some("HTTP://Harbour.example/Cafe".to_string()),
                None,
            ),
            Some("Mo-Fr 07:00-18:00; Sa off".to_string()),
        );
        for record in [
            cafe(101, "Saffron Cafe", -79.0, stated),
            cafe(102, "Bramble Cafe", -79.1, None),
        ] {
            writer.add(&record.into(), None).expect("write poi");
        }
    }

    #[tokio::test]
    async fn a_poi_carries_its_contact_and_hours_on_every_route() {
        let (_dir, router) = features_router("poi-details");
        let contact = serde_json::json!({
            "phone": "+1 (416) 555-0111",
            "website": "HTTP://Harbour.example/Cafe",
        });
        let hours = serde_json::json!("Mo-Fr 07:00-18:00; Sa off");
        let details = |answer: &serde_json::Value| {
            let properties = &answer["features"][0]["properties"];
            (
                properties["id"].clone(),
                properties.get("contact").cloned(),
                properties.get("opening_hours").cloned(),
            )
        };
        let stating = (
            serde_json::json!("osm:node:101"),
            Some(contact),
            Some(hours),
        );
        let bare = (serde_json::json!("osm:node:102"), None, None);

        for (uri, expected) in [
            ("/places?q=Saffron%20Cafe", &stating),
            ("/places?ids=osm:node:101", &stating),
            ("/autocomplete?q=Saffron", &stating),
            ("/reverse?lon=-79.0&lat=44.0&layer=poi", &stating),
            ("/places?q=Bramble%20Cafe", &bare),
            ("/places?ids=osm:node:102", &bare),
            ("/autocomplete?q=Bramble", &bare),
            ("/reverse?lon=-79.1&lat=44.0&layer=poi", &bare),
        ] {
            let answer = get_ok(&router, uri).await;
            assert_eq!(&details(&answer), expected, "{uri}");
        }

        for (route, body) in [
            (
                "/places",
                r#"[{"q": "Saffron Cafe"}, {"ids": "osm:node:101"}, {"ids": "osm:node:102"}]"#,
            ),
            (
                "/reverse",
                r#"[{"lon": -79.0, "lat": 44.0, "layer": "poi"},
                    {"lon": -79.0, "lat": 44.0, "layer": "poi"},
                    {"lon": -79.1, "lat": 44.0, "layer": "poi"}]"#,
            ),
        ] {
            for method in ["POST", "QUERY"] {
                let results = batch_results(&router, method, route, body).await;
                for (item, expected) in [&stating, &stating, &bare].into_iter().enumerate() {
                    assert_eq!(
                        &details(&results[item]["response"]),
                        expected,
                        "{method} {route} item {item}"
                    );
                }
            }
        }

        let rows = "{\"lon\": -79.0, \"lat\": 44.0, \"layer\": \"poi\"}\n\
                    {\"lon\": -79.1, \"lat\": 44.0, \"layer\": \"poi\"}\n";
        let lines = job_lines(&router, "/jobs?endpoint=reverse", rows).await;
        assert_eq!(lines.len(), 2);
        assert_eq!(details(&lines[0]["response"]), stating);
        assert_eq!(details(&lines[1]["response"]), bare);
    }

    fn write_shaped(writer: &mut PackFixture) -> crate::pack::RowIndex {
        use crate::record::{PlaceLayer, PoiDetails, PoiRecord, StreetRecord};
        let poi = |id: i64, object_type, name: &str, lon: f64, details| PoiRecord {
            details,
            source: SourceProvenance::osm(object_type, id),
            ..poi(id, name, "amenity:cafe", [lon, 45.0])
        };
        let records: [crate::record::Record; 5] = [
            crate::record::Record::Place(
                PlaceLayer::Locality,
                place(207, "Seaview", "town", [-79.5, 45.5]),
            ),
            StreetRecord {
                language_names: Vec::new(),
                other_ways: Default::default(),
                road_class: crate::record::RoadClass::Residential,
                alt_names: Vec::new(),
                locality: None,
                name: "Quay Street".to_string(),
                geometry: geojson::Geometry::new(geojson::GeometryValue::LineString {
                    coordinates: vec![
                        vec![-79.2, 45.1].into(),
                        vec![-79.19, 45.12].into(),
                        vec![-79.21, 45.11].into(),
                    ],
                }),
                representative_point: [-79.2, 45.11],
                source: SourceProvenance::osm(ObjectType::Way, 230),
            }
            .into(),
            poi(
                240,
                ObjectType::Way,
                "Foundry Hall",
                -79.0,
                PoiDetails {
                    extent: Some(crate::geo::Extent::from_sides([
                        -790_002_000,
                        449_999_000,
                        -789_998_500,
                        450_001_250,
                    ])),
                    ..PoiDetails::default()
                }
                .kept(),
            )
            .into(),
            poi(202, ObjectType::Node, "Copper Cafe", -79.1, None).into(),
            house(
                201,
                [-79.3, 45.3],
                AddressComponents {
                    locality: Some("Millbrook".to_string()),
                    postcode: Some("M5V 1A1".to_string()),
                    ..address("10", "Wharf Street")
                },
            )
            .into(),
        ];
        let ids = records
            .iter()
            .map(|record| writer.add(record, None).expect("write"))
            .collect::<Vec<_>>();
        ids[0]
    }

    #[tokio::test]
    async fn autocomplete_names_the_best_known_namesakes_each_by_where_it_lies() {
        use crate::country::CountryCode;
        use crate::record::{PlaceLayer, PlaceRecord, Prominence, Record};

        let dir = TempDir::new("autocomplete-namesakes");
        let pack = dir.join("pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        let place = |layer, name: &str, id, [lon, lat]: [f64; 2], importance, wikidata| {
            Record::Place(
                layer,
                PlaceRecord {
                    alt_names: Vec::new(),
                    name: name.to_string(),
                    place_type: "city".to_string(),
                    geometry: point_geometry(lon, lat),
                    source: SourceProvenance::osm(ObjectType::Node, id),
                    prominence: Prominence {
                        importance,
                        linked: importance > 0,
                        languages: 0,
                    },
                    wikidata,
                },
            )
        };
        let mut codes = std::collections::HashMap::new();
        let mut subdivisions = std::collections::HashMap::new();
        let mut country = |writer: &mut PackFixture, name, id, code: &str, at| {
            let record = writer
                .add(&place(PlaceLayer::Country, name, id, at, 0, None), None)
                .expect("country");
            codes.insert(record, CountryCode::parse(code).expect("code"));
            record
        };
        let us = country(&mut writer, "United States", 1, "US", [-98.0, 39.0]);
        let ca = country(&mut writer, "Canada", 2, "CA", [-100.0, 56.0]);
        let gb = country(&mut writer, "United Kingdom", 3, "GB", [-2.0, 54.0]);
        let mut region = |writer: &mut PackFixture, name, id, code: &str, nation, at| {
            let record = writer
                .add(
                    &place(PlaceLayer::Region, name, id, at, 0, None),
                    within(&[(PlaceLayer::Country, nation)]),
                )
                .expect("region");
            subdivisions.insert(record, code.to_string());
            record
        };
        let ontario = region(&mut writer, "Ontario", 4, "CA-ON", ca, [-85.0, 50.0]);
        let kentucky = region(&mut writer, "Kentucky", 5, "US-KY", us, [-85.0, 37.5]);
        let hampshire = region(&mut writer, "New Hampshire", 6, "US-NH", us, [-71.5, 43.7]);
        let virginia = region(&mut writer, "West Virginia", 7, "US-WV", us, [-80.5, 38.6]);
        let england = region(&mut writer, "England", 8, "GB-ENG", gb, [-1.5, 52.5]);
        for (name, id, at, importance, wikidata, nation, state) in [
            ("London", 10, [-0.1277, 51.5074], 169, Some(84), gb, england),
            ("London", 11, [-81.25, 42.98], 144, Some(92561), ca, ontario),
            ("London", 12, [-81.24, 42.95], 144, Some(92561), ca, ontario),
            (
                "London",
                13,
                [-84.08, 37.13],
                118,
                Some(3_061_911),
                us,
                kentucky,
            ),
            (
                "Londonderry",
                14,
                [-71.37, 42.87],
                114,
                Some(2_304_585),
                us,
                hampshire,
            ),
            (
                "London",
                15,
                [-81.37, 38.19],
                77,
                Some(6_669_736),
                us,
                virginia,
            ),
        ] {
            writer
                .add(
                    &place(PlaceLayer::Locality, name, id, at, importance, wikidata),
                    within(&[(PlaceLayer::Country, nation), (PlaceLayer::Region, state)]),
                )
                .expect("locality");
        }
        writer.set_country_codes(codes);
        writer.set_subdivision_codes(subdivisions);
        writer.finish().expect("finish");
        let router = build_router(state_for(&pack, true), None, None);

        let found = send(&router, request("GET", "/autocomplete?q=London"))
            .await
            .json();
        let labels = found["features"]
            .as_array()
            .expect("features")
            .iter()
            .map(|feature| feature["properties"]["label"].as_str().expect("label"))
            .collect::<Vec<_>>();
        assert_eq!(
            labels,
            [
                "London, United Kingdom",
                "London, ON, Canada",
                "London, KY, United States",
                "Londonderry, NH, United States",
                "London, WV, United States",
            ]
        );
    }

    fn write_towns_among_namesakes(writer: &mut PackFixture) -> [&'static str; 8] {
        use crate::record::{PlaceLayer, Record};

        let towns = [
            ("Limbricht", "hoek"),
            ("Mill", "erstraat"),
            ("Ørsta", "vegen"),
            ("Québec", "oise"),
            ("Калуга", "ская"),
            ("Αθήνα", "ς"),
            ("Đông Hà", "nh"),
            ("Springfield", "ville"),
        ];
        let mut ids = 1..;
        let mut add = |record: Record| writer.add(&record, None).expect("record");
        for (east, (town, ending)) in towns.into_iter().enumerate() {
            let at = [east as f64 * 10.0, 20.0 + east as f64];
            for id in ids.by_ref().take(12) {
                for name in [format!("{town}{ending}"), format!("{town} Halte")] {
                    let stop = poi(id, &name, "highway:bus_stop", [at[0] + 0.2, at[1]]);
                    add(Record::Poi(stop));
                }
            }
            let id = ids.next().expect("an id");
            add(Record::Place(
                PlaceLayer::Locality,
                place(id, town, "village", at),
            ));
        }
        towns.map(|(town, _)| town)
    }

    async fn suggested(router: &Router, typed: &str, limit: usize) -> serde_json::Value {
        let query = serde_urlencoded::to_string([("q", typed)]).expect("query");
        let path = format!("/autocomplete?{query}&limit={limit}");
        get_ok(router, &path).await["features"].take()
    }

    #[tokio::test]
    async fn a_town_typed_in_full_leads_what_only_begins_with_its_name_in_every_script() {
        let dir = TempDir::new("autocomplete-town-in-full");
        let pack = dir.join("pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        let towns = write_towns_among_namesakes(&mut writer);
        writer.finish().expect("finish");
        let router = build_router(state_for(&pack, true), None, None);
        for town in towns {
            for typed in [town.to_string(), town.to_lowercase(), format!("{town} ")] {
                for limit in [1, 5, 20] {
                    let found = suggested(&router, &typed, limit).await;
                    let first = &found[0]["properties"];
                    assert_eq!(first["name"], town, "{typed:?} at {limit}");
                    assert_eq!(first["layer"], "locality", "{typed:?} at {limit}");
                }
            }
        }
    }

    #[tokio::test]
    async fn one_wrong_first_letter_is_forgiven_only_when_nothing_else_is_found() {
        let dir = TempDir::new("autocomplete-first-letter");
        let pack = dir.join("pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        let towns = write_towns_among_namesakes(&mut writer);
        writer.finish().expect("finish");
        let router = build_router(state_for(&pack, true), None, None);
        for town in towns.into_iter().filter(|town| town.chars().count() > 4) {
            let rest = town.chars().skip(1).collect::<String>();
            if rest.contains(' ') {
                continue;
            }
            let mut letters = town.to_lowercase().chars().collect::<Vec<_>>();
            letters.swap(0, 1);
            let swapped = letters.into_iter().collect::<String>();
            for typed in [
                format!("z{rest}"),
                format!("x{town}"),
                rest.clone(),
                swapped,
            ] {
                let found = suggested(&router, &typed, 5).await;
                assert_eq!(found[0]["properties"]["name"], town, "{typed:?}");
            }
            let two = format!("zz{}", rest.chars().skip(1).collect::<String>());
            let found = suggested(&router, &two, 5).await;
            assert_eq!(
                found,
                serde_json::json!([]),
                "{two:?} has two wrong letters"
            );
        }
        let found = suggested(&router, "Mill", 20).await;
        let names = found.as_array().expect("features");
        assert!(
            names.iter().all(|found| found["properties"]["name"]
                .as_str()
                .is_some_and(|name| name.starts_with("Mill"))),
            "a word the Pack holds is never respelt"
        );
    }

    #[tokio::test]
    async fn a_text_no_suggestion_answers_is_searched_as_a_whole_and_answered_as_a_suggestion() {
        let dir = TempDir::new("autocomplete-whole-text");
        let (router, scenes) = router_of_scenes(&dir);
        for Scene {
            street, town, at, ..
        } in scenes
        {
            let typed = format!("{street} 4711, {town}");
            let found = suggested(&router, &typed, 5).await;
            let first = &found[0]["properties"];
            assert_eq!(first["name"], street, "{typed:?}");
            assert!(stands_at(&found[0], at), "{typed:?}");
            assert!(first.get("match").is_none(), "{typed:?}");
            let said = &first["highlights"][0];
            assert_eq!(said["start"], 0, "{typed:?}");
        }
    }

    struct Scene {
        street: &'static str,
        town: &'static str,
        longer_town: &'static str,
        called_abroad: &'static str,
        at: [f64; 2],
    }

    const LONGER_TOWN_OFF: f64 = 0.4;

    fn stands_at(found: &serde_json::Value, [lon, lat]: [f64; 2]) -> bool {
        let near = |at: usize, middle: f64| {
            let side = found["geometry"]["coordinates"][at].as_f64();
            side.is_some_and(|side| (side - middle).abs() < 0.01)
        };
        near(0, lon) && near(1, lat)
    }

    fn write_scenes(writer: &mut PackFixture) -> Vec<Scene> {
        use crate::pack::RowIndex;
        use crate::record::{PlaceLayer, PlaceRecord, Record, RoadClass, StreetRecord};

        let mut ids = 1..;
        let mut add = |record: Record, town: Option<RowIndex>| {
            let context = town.and_then(|town| within(&[(PlaceLayer::Locality, town)]));
            let row = writer.add(&record, context).expect("record");
            if let Record::Place(_, area) = &record {
                writer.name_area(row, area);
            }
            row
        };
        [
            ("Parklaan", "Groningen", "Midden-Groningen", "Gröningen"),
            ("Station Road", "Mill", "Upper Mill", "Moulin"),
            ("Rue du Moulin", "Orbe", "Orbe-sur-Lac", "Urba"),
            ("Storgata", "Ørsta", "Nedre Ørsta", "Oersta"),
            ("Садовая улица", "Калуга", "Новая Калуга", "Kaluga"),
            ("Ερμού", "Αθήνα", "Νέα Αθήνα", "Athens"),
            ("Phố Huế", "Hà Nội", "Hà Nội Mới", "Hanoi"),
        ]
        .into_iter()
        .enumerate()
        .map(|(east, (street, town, longer_town, called_abroad))| {
            let at = [east as f64 * 10.0, 20.0 + east as f64];
            let mut id = || ids.next().expect("an id");
            let road = |id, name: &str, town: &str, [lon, lat]: [f64; 2]| {
                Record::Street(StreetRecord {
                    other_ways: Default::default(),
                    language_names: Vec::new(),
                    road_class: RoadClass::Residential,
                    alt_names: Vec::new(),
                    locality: Some(town.to_string()),
                    name: name.to_string(),
                    geometry: point_geometry(lon, lat),
                    representative_point: [lon, lat],
                    source: SourceProvenance::osm(ObjectType::Way, id),
                })
            };
            for (name, off) in [(longer_town, LONGER_TOWN_OFF), (town, 0.0)] {
                let middle = [at[0] + off, at[1]];
                let mut settled = place(id(), name, "village", middle);
                if name == town {
                    settled = PlaceRecord {
                        alt_names: vec![called_abroad.to_string()],
                        ..settled
                    };
                }
                let held = add(Record::Place(PlaceLayer::Locality, settled), None);
                add(
                    road(id(), street, name, [middle[0] + 0.001, middle[1]]),
                    Some(held),
                );
                for prefix in ["Klein", "Groot"] {
                    let beside = [middle[0] + 0.002, middle[1]];
                    let farm = poi(id(), &format!("{prefix} {street}"), "place:farm", beside);
                    add(Record::Poi(farm), Some(held));
                }
                let parking = poi(
                    id(),
                    "P1",
                    "amenity:parking",
                    [middle[0], middle[1] + 0.001],
                );
                add(Record::Poi(parking), Some(held));
            }
            for step in 1..=30 {
                let stop_at = [at[0] - 0.1 - f64::from(step) * 0.01, at[1]];
                add(
                    Record::Poi(poi(id(), street, "highway:bus_stop", stop_at)),
                    None,
                );
                let longer = format!("{called_abroad}straat");
                add(
                    Record::Poi(poi(id(), &longer, "highway:bus_stop", stop_at)),
                    None,
                );
            }
            Scene {
                street,
                town,
                longer_town,
                called_abroad,
                at,
            }
        })
        .collect()
    }

    fn router_of_scenes(dir: &TempDir) -> (Router, Vec<Scene>) {
        let pack = dir.join("pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        let scenes = write_scenes(&mut writer);
        writer.finish().expect("finish");
        (build_router(state_for(&pack, true), None, None), scenes)
    }

    #[test]
    fn a_request_that_served_other_texts_answers_the_next_one_as_a_fresh_one_does() {
        let dir = TempDir::new("autocomplete-one-request");
        let pack = dir.join("pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        let scenes = write_scenes(&mut writer);
        writer.finish().expect("finish");
        let state = state_for(&pack, true);
        let answer = |query: &str, focus, request: &crate::search::Request| {
            let options = TextAutocompleteOptions {
                focus,
                ..TextAutocompleteOptions::new(query, 5)
            };
            let named = Named {
                request: (options.clone(), None),
                languages: api::Languages::default(),
                lists_hierarchy: false,
            };
            let found = suggestions(&state, options, &named, request).expect("answer");
            serde_json::to_string(&found).expect("json")
        };
        for Scene {
            street, town, at, ..
        } in scenes
        {
            let shared = state.searcher.request();
            for text in [
                format!("{street}, {town}"),
                format!("{street} {town}"),
                town.to_string(),
                format!("parking, {town}"),
                format!("parkng, {town}"),
            ] {
                let letters = text.chars().collect::<Vec<_>>();
                for typed in [2, letters.len() / 2, letters.len() - 1, letters.len()] {
                    let typed = letters[..typed].iter().collect::<String>();
                    for focus in [None, Some(at)] {
                        assert_eq!(
                            answer(&typed, focus, &shared),
                            answer(&typed, focus, &state.searcher.request()),
                            "{typed:?} from {focus:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_search_for_places_has_a_limit_of_its_own() {
        let dir = TempDir::new("places-own-limit");
        let pack = dir.join("pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        write_named_pois(&mut writer);
        let scenes = write_scenes(&mut writer);
        writer.finish().expect("finish");
        let mut state = state_for(&pack, true);
        let usual = state.clone();
        let small = crate::search::Budget {
            walked: 1,
            ..Default::default()
        };
        state.places = Arc::new(TextSearcher::clone(&state.places).with_budget(small));
        let streets = scenes.iter().map(|scene| (scene.street, scene.at));
        let names = ["Harbor Tower", "Garden Tower", "Juniper Coffee"];
        let mut found = 0;
        for (name, at) in names
            .map(|name| (name, [-79.0, 55.0]))
            .into_iter()
            .chain(streets)
        {
            let words = name.split(' ').collect::<Vec<_>>();
            for typed in 1..=words.len() {
                for focus in [None, Some(at)] {
                    let options = TextSearchOptions {
                        focus,
                        ..TextSearchOptions::new(words[..typed].join(" "), 5)
                    };
                    let alone = state.places.search(&options).expect("search");
                    let text = options.query.clone();
                    let answered = |state: &AppState| {
                        let asked = PlacesRequest::Text(options.clone());
                        let answer = places_answer(state, asked).expect("answer");
                        !answer.features.is_empty()
                    };
                    let named = alone.iter().any(|hit| {
                        hit.record.layer == Layer::Poi.as_str()
                            && search_key(&hit.record.name) == search_key(name)
                    });
                    if named && answered(&usual) {
                        assert!(answered(&state), "{text:?} from {focus:?}");
                        found += 1;
                    }
                }
            }
        }
        assert!(found > 8, "{found} searches find the place");
    }

    #[test]
    fn an_answer_spends_the_same_reads_however_much_was_asked_before_it() {
        use crate::record::{DerivedSourceProvenance, PostcodeRecord, Record};

        let dir = TempDir::new("autocomplete-reads");
        let pack = dir.join("pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        let scenes = write_scenes(&mut writer);
        for Scene { at: [lon, lat], .. } in &scenes {
            let postcode = Record::Postcode(PostcodeRecord {
                postcode: "9712 AB".to_string(),
                country: None,
                geometry: point_geometry(*lon, *lat),
                source: DerivedSourceProvenance::osm_address_records(5),
            });
            writer.add(&postcode, None).expect("postcode");
        }
        writer.finish().expect("finish");
        let spent = |state: &AppState, query: &str, focus| {
            let request = state.searcher.request();
            let options = TextAutocompleteOptions {
                focus,
                ..TextAutocompleteOptions::new(query, 5)
            };
            let named = Named {
                request: (options.clone(), None),
                languages: api::Languages::default(),
                lists_hierarchy: false,
            };
            suggestions(state, options.clone(), &named, &request).expect("suggestions");
            state
                .searcher
                .search_within(&options, &request)
                .expect("search");
            request.read()
        };
        let served = state_for(&pack, true);
        let asked = scenes[..2]
            .iter()
            .flat_map(|scene| {
                let texts = [
                    scene.town.to_string(),
                    format!("{}, {}", scene.street, scene.town),
                    format!("{} 9712 AB {}", scene.street, scene.town),
                ];
                texts
                    .into_iter()
                    .flat_map(|text| [(text.clone(), None), (text, Some(scene.at))])
            })
            .collect::<Vec<_>>();
        for (text, focus) in &asked {
            spent(&served, text, *focus);
        }
        for (text, focus) in asked {
            let first = spent(&state_for(&pack, true), &text, focus);
            assert!(first > 0, "{text:?} from {focus:?}");
            assert_eq!(
                spent(&served, &text, focus),
                first,
                "{text:?} from {focus:?}"
            );
        }
    }

    const STREETS_AMONG_HOLDERS: [(&str, [&str; 3]); 13] = [
        (
            "Vorkel Street",
            [
                "Quimby Street Vorkel Temple",
                "Vorkel Street Temple",
                "St. Vorkel's Temple",
            ],
        ),
        (
            "Vorkel Street West",
            [
                "West Quimby Street Vorkel Temple",
                "Vorkel Street West Temple",
                "West Vorkel Street",
            ],
        ),
        (
            "Vorkelstraße",
            [
                "Kapelle Vorkelstraße",
                "Vorkelstraße Kapelle",
                "Quimb Vorkelstr. Kapelle",
            ],
        ),
        (
            "Vorkelstraat",
            [
                "Kapel Vorkelstraat",
                "Vorkelstraat Kapel",
                "Oude Vorkelstraat Kapel",
            ],
        ),
        (
            "Avenue Vorkel",
            [
                "Temple Avenue Vorkel",
                "Avenue Vorkel Temple",
                "Vorkel Temple Avenue",
            ],
        ),
        (
            "Calle Vorkel",
            [
                "Templo Calle Vorkel",
                "Calle Vorkel Templo",
                "Vorkel Templo Calle",
            ],
        ),
        (
            "Воркельская улица",
            [
                "Храм Воркельская улица",
                "Воркельская улица Храм",
                "улица Храм Воркельская",
            ],
        ),
        (
            "Οδός Βορκέλη",
            [
                "Ναός Οδός Βορκέλη",
                "Οδός Βορκέλη Ναός",
                "Βορκέλη Ναός Οδός",
            ],
        ),
        (
            "شارع فوركل",
            ["معبد شارع فوركل", "شارع فوركل معبد", "فوركل معبد شارع"],
        ),
        (
            "Đường Vorkên",
            [
                "Chùa Đường Vorkên",
                "Đường Vorkên Chùa",
                "Vorkên Chùa Đường",
            ],
        ),
        (
            "Vorkel Caddesi",
            [
                "Tapınak Vorkel Caddesi",
                "Vorkel Caddesi Tapınak",
                "Caddesi Tapınak Vorkel",
            ],
        ),
        ("沃克尔路", ["沃克尔路寺", "沃克尔路步行街", "老沃克尔路寺"]),
        (
            "Vorkelón",
            [
                "Teatro Vorkelón",
                "Vorkelón Teatro",
                "Plaza Vorkelón Teatro",
            ],
        ),
    ];

    fn known_for(importance: u8) -> crate::record::Prominence {
        crate::record::Prominence {
            importance,
            ..Default::default()
        }
    }

    fn street_called(id: i64, name: &str, [lon, lat]: [f64; 2]) -> crate::record::Record {
        crate::record::Record::Street(crate::record::StreetRecord {
            other_ways: Default::default(),
            language_names: Vec::new(),
            road_class: crate::record::RoadClass::Residential,
            alt_names: Vec::new(),
            locality: None,
            name: name.to_string(),
            geometry: point_geometry(lon, lat),
            representative_point: [lon, lat],
            source: SourceProvenance::osm(ObjectType::Way, id),
        })
    }

    #[tokio::test]
    async fn a_street_typed_in_full_or_shortened_leads_places_that_hold_its_words() {
        for importance in [0, 90, 150] {
            let dir = TempDir::new("autocomplete-street-among-holders");
            let pack = dir.join("pack");
            let mut writer = PackFixture::create(&pack).expect("writer");
            let mut ids = 1..;
            for (east, (street, holders)) in STREETS_AMONG_HOLDERS.into_iter().enumerate() {
                let at = [east as f64 * 10.0, 20.0];
                let mut id = || ids.next().expect("an id");
                let mut records = vec![street_called(id(), street, [at[0] + 0.1, at[1]])];
                for step in 1..=12 {
                    let holder = holders[step % holders.len()];
                    let beside = [at[0] + step as f64 * 0.001, at[1]];
                    let mut holder = poi(id(), holder, "amenity:place_of_worship", beside);
                    holder.prominence = known_for(importance);
                    records.push(holder.into());
                }
                for record in records {
                    writer.add(&record, None).expect("record");
                }
            }
            writer.finish().expect("finish");
            let router = build_router(state_for(&pack, true), None, None);
            let mut shortened = 0;
            for (east, (street, _)) in STREETS_AMONG_HOLDERS.into_iter().enumerate() {
                let words = autocomplete_tokens(street);
                let mut texts = vec![street.to_string(), street.to_lowercase()];
                for (at, word) in words.iter().enumerate() {
                    for form in crate::parse::lattice::forms_both_ways(word) {
                        let mut words = words.clone();
                        words[at] = form;
                        texts.push(words.join(" "));
                        shortened += 1;
                    }
                }
                for typed in texts {
                    for limit in ["1", "5", "20"] {
                        let query = serde_urlencoded::to_string([
                            ("q", typed.as_str()),
                            ("focus", &format!("{},20", east as f64 * 10.0)),
                            ("limit", limit),
                        ])
                        .expect("query");
                        let found = get_ok(&router, &format!("/autocomplete?{query}")).await;
                        let first = &found["features"][0]["properties"];
                        assert_eq!(first["name"], street, "{typed:?} at {limit}, {importance}");
                        assert_eq!(first["layer"], "street", "{typed:?} at {limit}");
                    }
                }
            }
            assert!(shortened > 20, "{shortened} shortened texts");
        }
    }

    #[tokio::test]
    async fn a_street_typed_without_its_direction_leads_places_that_hold_its_words() {
        const EVERY: usize = 7;
        let directions = include_str!("../parse/lattice/data/directionals.txt")
            .lines()
            .filter(|line| !line.starts_with('#'))
            .filter_map(|line| line.split('|').next())
            .filter(|word| word.chars().count() > 2 && word.chars().all(char::is_alphabetic))
            .step_by(EVERY)
            .collect::<Vec<_>>();
        assert!(directions.len() > 30, "{directions:?}");
        let dir = TempDir::new("autocomplete-street-without-direction");
        let pack = dir.join("pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        let spot = |at: usize| [(at % 30) as f64 * 5.0, (at / 30) as f64 * 5.0];
        let mut ids = 1..;
        let mut id = || ids.next().expect("an id");
        for (at, direction) in directions.iter().enumerate() {
            for (side, street) in [
                (0, format!("Vorkel Street {direction}")),
                (1, format!("{direction} Vorkel Street")),
            ] {
                let [lon, lat] = spot(2 * at + side);
                let mut records = vec![street_called(id(), &street, [lon + 0.1, lat])];
                for step in 1..=8 {
                    let holder = ["Vorkel Street Temple", "Quimby Street Vorkel Temple"][step % 2];
                    let beside = [lon + step as f64 * 0.001, lat];
                    let mut holder = poi(id(), holder, "amenity:place_of_worship", beside);
                    holder.prominence = known_for(90);
                    records.push(holder.into());
                }
                for record in records {
                    writer.add(&record, None).expect("record");
                }
            }
        }
        writer.finish().expect("finish");
        let router = build_router(state_for(&pack, true), None, None);
        for (at, direction) in directions.iter().enumerate() {
            for side in 0..2 {
                let [lon, lat] = spot(2 * at + side);
                for typed in ["vorkel street", "vorkel st", "Vorkel St."] {
                    let query = serde_urlencoded::to_string([
                        ("q", typed),
                        ("focus", &format!("{lon},{lat}")),
                        ("limit", "5"),
                    ])
                    .expect("query");
                    let found = get_ok(&router, &format!("/autocomplete?{query}")).await;
                    let first = &found["features"][0]["properties"];
                    assert_eq!(first["layer"], "street", "{typed:?}, {direction:?} {side}");
                }
            }
        }
    }

    #[tokio::test]
    async fn a_street_that_begins_with_what_is_typed_keeps_a_row_among_nearer_holders() {
        let named = [
            ("Vorkelin Avenue", "Quimb Vorkelin", "Vorkelinmart"),
            ("Vorkelinstraße", "Quimb Vorkelin", "Vorkelinmarkt"),
            ("Воркелинская улица", "Аптека Воркелин", "Воркелинмаркет"),
            ("Βορκελίνου", "Φαρμακείο Βορκελίνου", "Βορκελίνμαρτ"),
            ("Đường Vorkelin", "Nhà thuốc Đường Vorkelin", "Đường Vor"),
            ("फोर्केलिन मार्ग", "दवा फोर्केलिन", "फोर्केलिनमार्ट"),
            ("فوركلين شارع", "صيدلية فوركلين", "فوركلينمارت"),
        ];
        let dir = TempDir::new("autocomplete-street-keeps-a-row");
        let pack = dir.join("pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        let mut ids = 1..;
        for (east, (street, holder, begins)) in named.into_iter().enumerate() {
            let at = [east as f64 * 10.0, 20.0];
            let mut id = || ids.next().expect("an id");
            let mut records = vec![
                street_called(id(), street, [at[0] + 0.15, at[1]]),
                poi(id(), begins, "shop:chemist", at).into(),
            ];
            for step in 1..=25 {
                let beside = [at[0] + f64::from(step) * 0.001, at[1]];
                let holder = format!("{holder} {step}");
                records.push(poi(id(), &holder, "amenity:pharmacy", beside).into());
            }
            for record in records {
                writer.add(&record, None).expect("record");
            }
        }
        writer.finish().expect("finish");
        let router = build_router(state_for(&pack, true), None, None);
        for (east, (street, ..)) in named.into_iter().enumerate() {
            let letters = street.chars().collect::<Vec<_>>();
            for typed in 4..=7 {
                let typed = letters[..typed].iter().collect::<String>();
                let ask = async |limit: usize| {
                    let query = serde_urlencoded::to_string([
                        ("q", typed.as_str()),
                        ("focus", &format!("{},20", east as f64 * 10.0)),
                        ("limit", &limit.to_string()),
                    ])
                    .expect("query");
                    get_ok(&router, &format!("/autocomplete?{query}")).await["features"].take()
                };
                let first = ask(1).await[0]["properties"]["name"].take();
                for limit in [3, 5, 8, 20] {
                    let found = ask(limit).await;
                    let rows = found.as_array().expect("features");
                    let at = rows
                        .iter()
                        .position(|row| row["properties"]["name"] == street);
                    assert!(
                        at.is_some_and(|at| at <= 2),
                        "{typed:?} at {limit}: {rows:?}"
                    );
                    assert_eq!(rows[0]["properties"]["name"], first, "{typed:?} at {limit}");
                    assert_eq!(rows.len(), limit, "{typed:?} at {limit}");
                }
            }
        }
    }

    #[tokio::test]
    async fn the_row_kept_for_a_street_is_never_taken_from_a_town() {
        use crate::record::{PlaceLayer, Record};

        const ROWS: usize = 5;
        let begins = [
            ("Vork", ["elin", "asta", "omir", "una", "ivel"]),
            ("Ворк", ["елин", "аста", "омир", "уна", "ивел"]),
            ("Βορκ", ["ελιν", "αστα", "ομιρ", "ουνα", "ιβελ"]),
            ("فورك", ["لين", "استا", "ومير", "ونا", "يفل"]),
            ("फोरक", ["लिन", "सता", "मिर", "वना", "विल"]),
        ];
        let dir = TempDir::new("autocomplete-street-and-towns");
        let pack = dir.join("pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        let mut ids = 1..;
        let mut id = || ids.next().expect("an id");
        for (east, (begin, ends)) in begins.into_iter().enumerate() {
            for towns in 0..=ROWS {
                let [lon, lat] = [east as f64 * 10.0, towns as f64 * 5.0];
                for (town, end) in ends.into_iter().take(towns).enumerate() {
                    let name = format!("{begin}{end}");
                    let town = place(id(), &name, "town", [lon + town as f64 * 0.01, lat]);
                    let town = Record::Place(PlaceLayer::Locality, town);
                    writer.add(&town, None).expect("town");
                }
                for step in 1..=9 {
                    let at = [lon + f64::from(step) * 0.001, lat];
                    let shop = poi(
                        id(),
                        &format!("{begin}{} {step}", ends[4]),
                        "shop:chemist",
                        at,
                    );
                    writer.add(&shop.into(), None).expect("shop");
                }
                let street = street_called(
                    id(),
                    &format!("{begin}{} {begin}", ends[3]),
                    [lon + 0.2, lat],
                );
                writer.add(&street, None).expect("street");
            }
        }
        writer.finish().expect("finish");
        let router = build_router(state_for(&pack, true), None, None);
        let mut streets = 0;
        for (east, (begin, _)) in begins.into_iter().enumerate() {
            for towns in 0..=ROWS {
                let focus = format!("{},{}", east as f64 * 10.0, towns as f64 * 5.0);
                let limit = ROWS.to_string();
                let query = [("q", begin), ("focus", &focus), ("limit", &limit)];
                let query = serde_urlencoded::to_string(query).expect("query");
                let found = get_ok(&router, &format!("/autocomplete?{query}")).await;
                let rows = found["features"].as_array().expect("features");
                let of = |layer: &str| {
                    rows.iter()
                        .filter(|row| row["properties"]["layer"] == layer)
                        .count()
                };
                assert_eq!(rows.len(), ROWS, "{begin} {towns}");
                assert_eq!(of("locality"), towns, "{begin} {towns}: {rows:?}");
                assert_eq!(of("street"), usize::from(towns < ROWS), "{begin} {towns}");
                streets += of("street");
            }
        }
        assert_eq!(streets, begins.len() * ROWS);
    }

    #[tokio::test]
    async fn the_street_around_the_corner_is_not_crowded_out_by_namesakes_a_town_away() {
        let dir = TempDir::new("autocomplete-around-the-corner");
        let (router, scenes) = router_of_scenes(&dir);
        for Scene { street, at, .. } in scenes {
            let query = serde_urlencoded::to_string([
                ("q", street),
                ("focus", &format!("{},{}", at[0], at[1])),
            ])
            .expect("query");
            for limit in [1, 5, 20] {
                let path = format!("/autocomplete?{query}&limit={limit}");
                let found = send(&router, request("GET", &path)).await.json();
                let first = &found["features"][0]["properties"];
                assert_eq!(first["name"], street, "at {limit}");
                assert_eq!(first["layer"], "street", "{street:?} at {limit}");
            }
        }
    }

    #[tokio::test]
    async fn what_is_called_as_typed_leads_a_nearer_place_that_only_holds_the_word() {
        use crate::record::{PlaceLayer, Record, RoadClass, StreetRecord};

        #[derive(Debug, Clone, Copy)]
        enum Beside {
            Area(PlaceLayer),
            Street,
            Shop,
            OnlyBegun,
        }
        let named = [
            ("Kreuzberg", "Liebling Kreuzberg Zeiten"),
            ("Muette", "Maison de retraite Muette"),
            ("Miranda", "Centro Cultural Miranda"),
            ("Арбат", "Кофейня Арбат"),
            ("Καλλιθέα", "Φαρμακείο Καλλιθέα"),
            ("Đống Đa", "Nhà thuốc Đống Đa"),
        ];
        for beside in [
            Beside::Area(PlaceLayer::Neighbourhood),
            Beside::Area(PlaceLayer::Locality),
            Beside::Street,
            Beside::Shop,
            Beside::OnlyBegun,
        ] {
            let dir = TempDir::new("autocomplete-called-as-typed-before-nearer-holder");
            let pack = dir.join("pack");
            let mut writer = PackFixture::create(&pack).expect("writer");
            let mut ids = 1..;
            for (east, (name, holder)) in named.into_iter().enumerate() {
                let at = [east as f64 * 10.0, 20.0];
                let off = [at[0] + 0.1, at[1]];
                let mut id = || ids.next().expect("an id");
                let holder = poi(id(), holder, "amenity:social_facility", at);
                let beside = match beside {
                    Beside::Area(layer) => Record::Place(layer, place(id(), name, "suburb", off)),
                    Beside::Street => Record::Street(StreetRecord {
                        other_ways: Default::default(),
                        language_names: Vec::new(),
                        road_class: RoadClass::Residential,
                        alt_names: Vec::new(),
                        locality: None,
                        name: name.to_string(),
                        geometry: point_geometry(off[0], off[1]),
                        representative_point: off,
                        source: SourceProvenance::osm(ObjectType::Way, id()),
                    }),
                    Beside::Shop => Record::Poi(poi(id(), name, "shop:books", off)),
                    Beside::OnlyBegun => {
                        Record::Poi(poi(id(), &format!("{name} 24"), "amenity:taxi", off))
                    }
                };
                for record in [Record::Poi(holder), beside] {
                    writer.add(&record, None).expect("record");
                }
            }
            writer.finish().expect("finish");
            let router = build_router(state_for(&pack, true), None, None);
            for (east, (name, holder)) in named.into_iter().enumerate() {
                let letters = name.chars().collect::<Vec<_>>();
                for typed in letters.len().div_ceil(2)..=letters.len() {
                    let whole = typed == letters.len();
                    let typed = letters[..typed].iter().collect::<String>();
                    let expected = match beside {
                        Beside::Area(_) => name,
                        Beside::Street | Beside::Shop if whole => name,
                        Beside::OnlyBegun => holder,
                        Beside::Street | Beside::Shop => continue,
                    };
                    for limit in ["1", "5", "20"] {
                        let query = serde_urlencoded::to_string([
                            ("q", typed.as_str()),
                            ("focus", &format!("{},20", east as f64 * 10.0)),
                            ("limit", limit),
                        ])
                        .expect("query");
                        let found = get_ok(&router, format!("/autocomplete?{query}")).await;
                        let first = &found["features"][0]["properties"]["name"];
                        assert_eq!(first, expected, "{typed:?} at {limit}, {beside:?}");
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn a_street_with_its_town_leads_namesakes_longer_names_and_misread_kinds() {
        let dir = TempDir::new("autocomplete-street-with-town");
        let (router, scenes) = router_of_scenes(&dir);
        for Scene {
            street,
            town,
            longer_town,
            at,
            ..
        } in &scenes
        {
            for (asked, off) in [(town, 0.0), (longer_town, LONGER_TOWN_OFF)] {
                for (typed, town_first) in [
                    (format!("{street}, {asked}"), false),
                    (format!("{asked} {street}"), true),
                ] {
                    let found = suggested(&router, &typed, 5).await;
                    let first = &found[0]["properties"];
                    assert_eq!(first["name"], *street, "{typed:?}");
                    assert_eq!(first["layer"], "street", "{typed:?}");
                    let there = stands_at(&found[0], [at[0] + off, at[1]]);
                    assert!(there || town_first, "{typed:?}");
                }
            }
        }
        assert!(category_typo("parklaan").is_some());
        for Scene { town, at, .. } in scenes {
            let query = serde_urlencoded::to_string([
                ("q", format!("parkng, {town}")),
                ("focus", format!("{},{}", at[0], at[1])),
            ])
            .expect("query");
            let path = format!("/autocomplete?{query}");
            let found = send(&router, request("GET", &path)).await.json();
            let first = &found["features"][0];
            assert_eq!(first["properties"]["name"], "P1", "{town:?}");
            assert!(stands_at(first, at), "{town:?}");
        }
    }

    #[tokio::test]
    async fn a_mistyped_kind_in_a_town_is_no_word_of_a_street_there_nor_a_lesser_known_namesake() {
        use crate::record::{PlaceLayer, Prominence, Record, RoadClass, StreetRecord};

        let dir = TempDir::new("autocomplete-mistyped-kind-in-town");
        let pack = dir.join("pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        let mut ids = 1..;
        let towns = ["Kehlen", "Mill", "Ørsta", "Калуга", "Αθήνα", "Hà Nội"];
        for (east, town) in towns.into_iter().enumerate() {
            let at = [east as f64 * 10.0, 20.0 + east as f64];
            for (kind, languages, middle, parking) in [
                ("city", 0, [at[0] + 3.0, at[1]], "Elsewhere"),
                ("village", 9, at, "Here"),
            ] {
                let mut id = || ids.next().expect("an id");
                let mut settled = place(id(), town, kind, middle);
                settled.prominence = Prominence {
                    importance: 0,
                    linked: languages > 0,
                    languages,
                };
                let street = StreetRecord {
                    other_ways: Default::default(),
                    language_names: Vec::new(),
                    road_class: RoadClass::Residential,
                    alt_names: Vec::new(),
                    locality: Some(town.to_string()),
                    name: "Old Parkng Walk".to_string(),
                    geometry: point_geometry(middle[0], middle[1]),
                    representative_point: middle,
                    source: SourceProvenance::osm(ObjectType::Way, id()),
                };
                let parked = [middle[0], middle[1] + 0.001];
                let parked = poi(id(), parking, "amenity:parking", parked);
                let town = Record::Place(PlaceLayer::Locality, settled.clone());
                let held = writer.add(&town, None).expect("town");
                writer.name_area(held, &settled);
                for record in [Record::Street(street), Record::Poi(parked)] {
                    writer
                        .add(&record, within(&[(PlaceLayer::Locality, held)]))
                        .expect("record");
                }
            }
        }
        writer.finish().expect("finish");
        let router = build_router(state_for(&pack, true), None, None);
        for town in towns {
            for typed in [format!("parkng {town}"), format!("parkng, {town}")] {
                let found = suggested(&router, &typed, 5).await;
                assert_eq!(found[0]["properties"]["name"], "Here", "{typed:?}");
            }
            let typed = format!("old parkng walk, {town}");
            let found = suggested(&router, &typed, 5).await;
            assert_eq!(found[0]["properties"]["layer"], "street", "{typed:?}");
        }
    }

    #[tokio::test]
    async fn a_street_whose_village_only_its_addresses_name_is_no_misread_kind() {
        use crate::record::{PlaceLayer, Prominence, Record};
        use crate::search::test_corpus::{address_record, write_located};

        let dir = TempDir::new("autocomplete-street-of-a-village");
        let pack = dir.join("pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        let villages = [
            ("Hasselt", "Zwartewaterland"),
            ("Mill", "Cuijk"),
            ("Ørsta", "Volda"),
            ("Калуга", "Обнинск"),
            ("Αθήνα", "Πάτρα"),
            ("Hà Nội", "Huế"),
        ];
        let mut ids = 1..;
        for (east, (village, municipality)) in villages.into_iter().enumerate() {
            let at = [east as f64 * 10.0, 20.0 + east as f64];
            let mut id = || ids.next().expect("an id");
            let mut settle = |name, kind, languages| {
                let mut settled = place(id(), name, kind, at);
                settled.prominence = Prominence {
                    importance: 0,
                    linked: true,
                    languages,
                };
                writer
                    .add(&Record::Place(PlaceLayer::Locality, settled), None)
                    .expect("place")
            };
            settle(village, "village", 9);
            let held = settle(municipality, "admin_level:8", 9);
            let context = || within(&[(PlaceLayer::Locality, held)]);
            let parked = poi(id(), "P1", "amenity:parking", [at[0], at[1] + 0.001]);
            writer
                .add(&Record::Poi(parked), context())
                .expect("parking");
            for number in ["2", "30"] {
                let node = format!("osm:node:{}", id());
                let house = address_record(&node, number, "Parklaan", Some(village), None);
                write_located(&mut writer, house, [at[0] + 0.001, at[1]], context());
            }
        }
        writer.finish().expect("finish");
        assert!(category_typo("parklaan").is_some());
        let router = build_router(state_for(&pack, true), None, None);
        for (village, _) in villages {
            for typed in [
                format!("Parklaan {village}"),
                format!("Parklaan, {village}"),
                format!("{village} Parklaan"),
            ] {
                let found = suggested(&router, &typed, 5).await;
                let street = &found[0]["properties"]["address"]["street"];
                assert_eq!(street, "Parklaan", "{typed:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_settlement_typed_by_another_of_its_names_leads_longer_names() {
        let dir = TempDir::new("autocomplete-called-abroad");
        let (router, scenes) = router_of_scenes(&dir);
        for Scene {
            called_abroad, at, ..
        } in scenes
        {
            for limit in [1, 5, 20] {
                let found = suggested(&router, called_abroad, limit).await;
                let layer = &found[0]["properties"]["layer"];
                assert_eq!(layer, "locality", "{called_abroad:?} at {limit}");
                assert!(stands_at(&found[0], at), "{called_abroad:?} at {limit}");
            }
        }
    }

    #[tokio::test]
    async fn a_kind_in_a_town_is_read_from_the_largest_place_of_that_name_exact_kind_first() {
        use crate::record::{PlaceLayer, Record};

        let dir = TempDir::new("autocomplete-kind-in-town");
        let pack = dir.join("pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        let mut ids = 1..;
        let mut add = |record: Record| {
            writer.add(&record, None).expect("record");
        };
        let towns = ["Vlissingen", "Mill", "Ørsta", "Калуга", "Αθήνα", "Hà Nội"];
        let namesakes = [("hamlet", 3.0), ("admin_level:10", -1.0), ("village", 1.0)];
        for (east, town) in towns.into_iter().enumerate() {
            let at = [east as f64 * 10.0, 20.0 + east as f64];
            let largest = ["town", "admin_level:8", "city"][east % 3];
            for (place_type, off) in namesakes.into_iter().chain([(largest, 0.0)]) {
                let middle = [at[0] + off, at[1]];
                let settled = place(ids.next().expect("an id"), town, place_type, middle);
                add(Record::Place(PlaceLayer::Locality, settled));
                let name = if off == 0.0 { "Grand" } else { "Elsewhere" };
                let hotel = [middle[0] + 0.01, middle[1]];
                for (name, category, spot) in [
                    ("Tents", "tourism:camp_site", middle),
                    (name, "tourism:hotel", hotel),
                ] {
                    let id = ids.next().expect("an id");
                    add(Record::Poi(poi(id, name, category, spot)));
                }
            }
        }
        writer.finish().expect("finish");
        let router = build_router(state_for(&pack, true), None, None);
        for town in towns {
            for typed in [format!("hotel {town}"), format!("{town} hotel")] {
                let found = suggested(&router, &typed, 5).await;
                assert_eq!(found[0]["properties"]["name"], "Grand", "{typed:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_place_asked_by_name_is_that_place_on_every_route() {
        use crate::country::CountryCode;
        use crate::record::{PlaceLayer, PlaceRecord, PoiRecord, Prominence, Record};

        let dir = TempDir::new("coarse-places");
        let pack = dir.join("pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        let place = |layer, name: &str, id, [lon, lat]: [f64; 2], importance| {
            Record::Place(
                layer,
                PlaceRecord {
                    alt_names: Vec::new(),
                    name: name.to_string(),
                    place_type: "city".to_string(),
                    geometry: point_geometry(lon, lat),
                    source: SourceProvenance::osm(ObjectType::Node, id),
                    prominence: Prominence {
                        importance,
                        linked: importance > 0,
                        languages: 0,
                    },
                    wikidata: None,
                },
            )
        };
        let us = writer
            .add(
                &place(PlaceLayer::Country, "United States", 1, [-98.0, 39.0], 0),
                None,
            )
            .expect("country");
        let mut subdivisions = std::collections::HashMap::new();
        let mut region = |writer: &mut PackFixture, name, id, code: &str, at| {
            let record = writer
                .add(
                    &place(PlaceLayer::Region, name, id, at, 0),
                    within(&[(PlaceLayer::Country, us)]),
                )
                .expect("region");
            subdivisions.insert(record, code.to_string());
            record
        };
        let ohio = region(&mut writer, "Ohio", 2, "US-OH", [-82.8, 40.3]);
        let indiana = region(&mut writer, "Indiana", 3, "US-IN", [-86.3, 39.9]);
        for (id, at, importance, state) in [
            (21, [-82.99, 39.96], 150, ohio),
            (22, [-85.92, 39.20], 90, indiana),
        ] {
            writer
                .add(
                    &place(PlaceLayer::Locality, "Columbus", id, at, importance),
                    within(&[(PlaceLayer::Country, us), (PlaceLayer::Region, state)]),
                )
                .expect("locality");
        }
        let japan = writer
            .add(
                &place(PlaceLayer::Country, "日本", 40, [138.0, 36.0], 0),
                None,
            )
            .expect("country");
        let kochi = writer
            .add(
                &place(PlaceLayer::Region, "高知県", 41, [133.5, 33.5], 0),
                within(&[(PlaceLayer::Country, japan)]),
            )
            .expect("region");
        subdivisions.insert(kochi, "JP-39".to_string());
        writer
            .add(
                &place(PlaceLayer::Locality, "佐川町", 42, [133.29, 33.50], 0),
                within(&[(PlaceLayer::Country, japan), (PlaceLayer::Region, kochi)]),
            )
            .expect("locality");
        writer
            .add(
                &PoiRecord {
                    prominence: Prominence {
                        importance: 250,
                        ..Default::default()
                    },
                    ..poi(30, "Columbus", "tourism:attraction", [-82.98, 39.95])
                }
                .into(),
                within(&[(PlaceLayer::Country, us), (PlaceLayer::Region, ohio)]),
            )
            .expect("POI");
        writer.set_country_codes(std::collections::HashMap::from([
            (us, CountryCode::parse("US").expect("code")),
            (japan, CountryCode::parse("JP").expect("code")),
        ]));
        writer.set_subdivision_codes(subdivisions);
        writer.finish().expect("finish");
        let router = build_router(state_for(&pack, true), None, None);
        let ask = |uri: &'static str| {
            let router = router.clone();
            async move {
                let found = send(&router, request("GET", uri)).await.json();
                found["features"]
                    .as_array()
                    .expect("features")
                    .iter()
                    .map(|feature| {
                        let properties = &feature["properties"];
                        (
                            properties["id"].as_str().unwrap_or_default().to_string(),
                            properties["label"].as_str().unwrap_or_default().to_string(),
                            properties["fallback"].as_bool().unwrap_or(false),
                        )
                    })
                    .collect::<Vec<_>>()
            }
        };
        let ids = |found: &[(String, String, bool)]| {
            found
                .iter()
                .map(|(id, _, _)| id.clone())
                .collect::<Vec<_>>()
        };

        let named = ask("/geocode?q=Columbus").await;
        assert_eq!(ids(&named), ["osm:node:21", "osm:node:22"]);
        assert_eq!(
            named
                .iter()
                .map(|(_, label, _)| label.as_str())
                .collect::<Vec<_>>(),
            ["Columbus, OH, United States", "Columbus, IN, United States"]
        );
        for uri in [
            "/geocode?q=Columbus%2C%20Indiana",
            "/autocomplete?q=Columbus%2C%20Indiana",
            "/places?q=Columbus%2C%20Indiana",
        ] {
            let found = ask(uri).await;
            assert_eq!(
                found.first().map(|(id, _, _)| id.as_str()),
                Some("osm:node:22"),
                "{uri}"
            );
            assert!(found.iter().all(|(_, _, marked)| !marked), "{uri}");
            assert!(
                !ids(&found).contains(&"osm:node:21".to_string()),
                "{uri}: {found:?}"
            );
        }
        assert_eq!(
            ids(&ask("/geocode?q=Columbus%2C%20Indiana").await),
            ["osm:node:22", "osm:node:3"],
            "the place asked, then the place it lies in"
        );
        assert_eq!(
            ids(
                &ask("/geocode?q=%E9%AB%98%E7%9F%A5%E7%9C%8C%E4%BD%90%E5%B7%9D%E7%94%BA%E4%B9%99")
                    .await
            ),
            ["osm:node:42", "osm:node:41"],
            "a town written after its region, then the region"
        );
        for uri in [
            "/geocode?q=%E9%AB%98%E7%9F%A5%E7%9C%8C%E4%BD%90%E5%B7%9D%E7%94%BA",
            "/autocomplete?q=%E9%AB%98%E7%9F%A5%E7%9C%8C%E4%BD%90%E5%B7%9D%E7%94%BA",
            "/places?q=%E9%AB%98%E7%9F%A5%E7%9C%8C%E4%BD%90%E5%B7%9D%E7%94%BA",
        ] {
            assert_eq!(
                ids(&ask(uri).await).first().map(String::as_str),
                Some("osm:node:42"),
                "{uri}: the town comes before the region it lies in"
            );
        }
        let places = ask("/places?q=Columbus").await;
        assert_eq!(ids(&places)[..2], ["osm:node:21", "osm:node:22"]);
        let compat = send(
            &router,
            request(
                "GET",
                "/compat/mapbox/search/geocode/v6/forward?q=Columbus%2C%20Indiana&access_token=pk.x",
            ),
        )
        .await
        .json();
        assert_eq!(
            compat["features"][0]["properties"]["context"]["region"]["name"], "Indiana",
            "{compat}"
        );
        assert!(
            compat["features"]
                .as_array()
                .expect("features")
                .iter()
                .all(|feature| feature["properties"]["context"]["region"]["name"] != "Ohio"),
            "{compat}"
        );
    }

    #[tokio::test]
    async fn a_house_found_inside_the_finest_stated_place_comes_before_its_stand_in() {
        use crate::country::CountryCode;
        use crate::record::{ObjectType, PlaceLayer};
        use crate::search::test_corpus::{address_record, chain, place, write_located};

        let dir = TempDir::new("stand-in-after-inside");
        let pack = dir.join("pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        let town_at = [140.31, 38.42];
        let japan = place(
            &mut writer,
            PlaceLayer::Country,
            "日本",
            ObjectType::Relation,
            60,
            [138.0, 36.0],
            None,
        );
        let region = place(
            &mut writer,
            PlaceLayer::Region,
            "霞ヶ原県",
            ObjectType::Relation,
            61,
            [140.2, 38.3],
            chain(&[(PlaceLayer::Country, japan)]),
        );
        let town = place(
            &mut writer,
            PlaceLayer::Locality,
            "雲錦市",
            ObjectType::Relation,
            62,
            town_at,
            chain(&[(PlaceLayer::Country, japan), (PlaceLayer::Region, region)]),
        );
        let area = place(
            &mut writer,
            PlaceLayer::Neighbourhood,
            "丙",
            ObjectType::Relation,
            63,
            [140.32, 38.43],
            chain(&[
                (PlaceLayer::Country, japan),
                (PlaceLayer::Region, region),
                (PlaceLayer::Locality, town),
            ]),
        );
        for (id, number, street, lon, lat, inside) in [
            ("osm:node:6101", "1-1", "桜台東", 140.305, 38.415, None),
            ("osm:node:6102", "2-5", "桜台東", 140.306, 38.416, None),
            ("osm:node:6103", "120", "丙", 140.321, 38.431, Some(area)),
            ("osm:node:6104", "121", "丙", 140.322, 38.432, Some(area)),
        ] {
            let mut house = address_record(id, number, street, Some("雲錦市"), None);
            house.address.region = Some("霞ヶ原県".to_owned());
            let mut tiers = vec![
                (PlaceLayer::Country, japan),
                (PlaceLayer::Region, region),
                (PlaceLayer::Locality, town),
            ];
            tiers.extend(inside.map(|area| (PlaceLayer::Neighbourhood, area)));
            write_located(&mut writer, house, [lon, lat], chain(&tiers));
        }
        writer.set_country_codes(std::collections::HashMap::from([(
            japan,
            CountryCode::parse("JP").expect("code"),
        )]));
        writer.finish().expect("finish");
        let router = build_router(state_for(&pack, true), None, None);
        let ask = |uri: String| {
            let router = router.clone();
            async move {
                let found = send(&router, request("GET", &uri)).await.json();
                found["features"]
                    .as_array()
                    .expect("features")
                    .iter()
                    .map(|feature| {
                        let properties = &feature["properties"];
                        (
                            properties["id"].as_str().unwrap_or_default().to_string(),
                            properties["fallback"].as_bool().unwrap_or(false),
                        )
                    })
                    .collect::<Vec<_>>()
            }
        };
        let block = "%E9%9C%9E%E3%83%B6%E5%8E%9F%E7%9C%8C%E9%9B%B2%E9%8C%A6%E5%B8%82%E6%A1%9C%E5%8F%B0%E6%9D%B1";
        let neighbourhood =
            "%E9%9C%9E%E3%83%B6%E5%8E%9F%E7%9C%8C%E9%9B%B2%E9%8C%A6%E5%B8%82%E4%B8%99";
        let found = ask(format!("/geocode?q={block}")).await;
        assert_eq!(
            found.first(),
            Some(&("osm:node:6101".to_string(), false)),
            "a house on the written block comes first and unmarked: {found:?}"
        );
        assert!(
            found.contains(&("osm:relation:62".to_string(), true)),
            "the town follows as a marked stand-in: {found:?}"
        );
        let found = ask(format!("/geocode?q={neighbourhood}")).await;
        assert_eq!(
            found.first(),
            Some(&("osm:relation:63".to_string(), false)),
            "{found:?}"
        );
        assert!(
            found.iter().any(|(id, _)| id == "osm:node:6103"),
            "the houses inside the written area follow it: {found:?}"
        );
        for route in ["autocomplete", "places"] {
            let found = ask(format!("/{route}?q={neighbourhood}")).await;
            assert_eq!(
                found.first(),
                Some(&("osm:relation:63".to_string(), false)),
                "{route}: {found:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_town_with_its_region_code_comes_before_namesakes_nesting_finer() {
        use crate::country::CountryCode;
        use crate::record::{PlaceLayer, PlaceRecord, Prominence, Record};
        use crate::search::test_corpus::{address_record, write_located};

        let dir = TempDir::new("town-with-code");
        let pack = dir.join("pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        let place = |layer, name: &str, id, [lon, lat]: [f64; 2], importance| {
            Record::Place(
                layer,
                PlaceRecord {
                    alt_names: Vec::new(),
                    name: name.to_string(),
                    place_type: "town".to_string(),
                    geometry: point_geometry(lon, lat),
                    source: SourceProvenance::osm(ObjectType::Relation, id),
                    prominence: Prominence {
                        importance,
                        linked: importance > 0,
                        languages: 0,
                    },
                    wikidata: None,
                },
            )
        };
        let country = writer
            .add(
                &place(PlaceLayer::Country, "Varnland", 90, [20.0, 50.0], 200),
                None,
            )
            .expect("country");
        let wesmark = writer
            .add(
                &place(PlaceLayer::Region, "Wesmark", 91, [19.0, 50.0], 150),
                within(&[(PlaceLayer::Country, country)]),
            )
            .expect("region");
        let ostra = writer
            .add(
                &place(PlaceLayer::Region, "Ostra", 92, [21.0, 50.0], 120),
                within(&[(PlaceLayer::Country, country)]),
            )
            .expect("region");
        let town = writer
            .add(
                &place(PlaceLayer::Locality, "Quellby", 93, [19.1, 50.1], 60),
                within(&[
                    (PlaceLayer::Country, country),
                    (PlaceLayer::Region, wesmark),
                ]),
            )
            .expect("town");
        let namesake = writer
            .add(
                &place(PlaceLayer::Locality, "Quellby", 94, [21.1, 50.1], 5),
                within(&[(PlaceLayer::Country, country), (PlaceLayer::Region, ostra)]),
            )
            .expect("namesake");
        writer
            .add(
                &place(PlaceLayer::Neighbourhood, "Wm", 95, [21.11, 50.11], 1),
                within(&[
                    (PlaceLayer::Country, country),
                    (PlaceLayer::Region, ostra),
                    (PlaceLayer::Locality, namesake),
                ]),
            )
            .expect("hamlet");
        for at in 0..6 {
            let id = format!("osm:node:{}", 9600 + at);
            write_located(
                &mut writer,
                address_record(
                    &id,
                    &(at + 1).to_string(),
                    "Mill Lane",
                    Some("Quellby"),
                    None,
                ),
                [19.1 + f64::from(at) * 0.01, 50.1],
                within(&[
                    (PlaceLayer::Country, country),
                    (PlaceLayer::Region, wesmark),
                    (PlaceLayer::Locality, town),
                ]),
            );
        }
        writer.set_country_codes(std::collections::HashMap::from([(
            country,
            CountryCode::parse("US").expect("code"),
        )]));
        writer.set_subdivision_codes(std::collections::HashMap::from([
            (wesmark, "US-WM".to_string()),
            (ostra, "US-OS".to_string()),
        ]));
        writer.finish().expect("finish");
        let router = build_router(state_for(&pack, true), None, None);
        for route in ["geocode", "autocomplete", "places"] {
            let found = send(
                &router,
                request("GET", &format!("/{route}?q=Quellby%2C%20WM%20")),
            )
            .await
            .json();
            let ids = found["features"]
                .as_array()
                .expect("features")
                .iter()
                .map(|feature| feature["properties"]["id"].as_str().unwrap_or_default())
                .collect::<Vec<_>>();
            assert_eq!(
                ids.first(),
                Some(&"osm:relation:93"),
                "{route}: the town inside the region the code names comes first: {ids:?}"
            );
            assert_eq!(
                ids.get(1),
                Some(&"osm:relation:91"),
                "{route}: the region follows the town: {ids:?}"
            );
            assert_eq!(
                found["features"][1]["properties"]["fallback"].as_bool(),
                None,
                "{route}: the region holding the town is not marked: {found}"
            );
        }
    }

    #[tokio::test]
    async fn a_town_held_by_the_region_a_code_names_comes_before_one_held_by_the_country() {
        use crate::country::CountryCode;
        use crate::record::{PlaceLayer, PlaceRecord, Prominence, Record};

        let dir = TempDir::new("code-region-or-country");
        let pack = dir.join("pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        let place = |layer, name: &str, id, [lon, lat]: [f64; 2], importance| {
            let place_type = match layer {
                PlaceLayer::Country => "country",
                PlaceLayer::Region => "state",
                _ => "town",
            };
            Record::Place(
                layer,
                PlaceRecord {
                    alt_names: Vec::new(),
                    name: name.to_string(),
                    place_type: place_type.to_string(),
                    geometry: point_geometry(lon, lat),
                    source: SourceProvenance::osm(ObjectType::Relation, id),
                    prominence: Prominence {
                        importance,
                        linked: importance > 0,
                        languages: 0,
                    },
                    wikidata: None,
                },
            )
        };
        let varnland = writer
            .add(
                &place(PlaceLayer::Country, "Varnland", 80, [20.0, 50.0], 200),
                None,
            )
            .expect("country");
        let brenmoor = writer
            .add(
                &place(PlaceLayer::Country, "Brenmoor", 81, [30.0, 40.0], 200),
                None,
            )
            .expect("country");
        let ostra = writer
            .add(
                &place(PlaceLayer::Region, "Ostra", 82, [30.0, 40.1], 120),
                within(&[(PlaceLayer::Country, brenmoor)]),
            )
            .expect("region");
        writer
            .add(
                &place(PlaceLayer::Locality, "Quellby", 83, [20.1, 50.1], 60),
                within(&[(PlaceLayer::Country, varnland)]),
            )
            .expect("town");
        writer
            .add(
                &place(PlaceLayer::Locality, "Quellby", 84, [30.1, 40.2], 30),
                within(&[(PlaceLayer::Country, brenmoor), (PlaceLayer::Region, ostra)]),
            )
            .expect("town");
        writer
            .add(
                &place(
                    PlaceLayer::Locality,
                    "Quellby Seaside",
                    85,
                    [20.5, 50.5],
                    40,
                ),
                within(&[(PlaceLayer::Country, varnland)]),
            )
            .expect("town");
        writer.set_country_codes(std::collections::HashMap::from([
            (varnland, CountryCode::parse("SE").expect("code")),
            (brenmoor, CountryCode::parse("NO").expect("code")),
        ]));
        writer.set_subdivision_codes(std::collections::HashMap::from([(
            ostra,
            "NO-SE".to_string(),
        )]));
        writer.finish().expect("finish");
        let router = build_router(state_for(&pack, true), None, None);
        for route in ["geocode", "autocomplete", "places"] {
            let found = send(&router, request("GET", &format!("/{route}?q=Quellby%20SE")))
                .await
                .json();
            let ids = found["features"]
                .as_array()
                .expect("features")
                .iter()
                .map(|feature| feature["properties"]["id"].as_str().unwrap_or_default())
                .collect::<Vec<_>>();
            assert_eq!(
                ids.first(),
                Some(&"osm:relation:84"),
                "{route}: the town inside the region the code names comes first: {ids:?}"
            );
            assert_eq!(
                ids.get(1),
                Some(&"osm:relation:82"),
                "{route}: the region follows the town: {ids:?}"
            );
            assert_eq!(
                found["features"][1]["properties"]["fallback"].as_bool(),
                None,
                "{route}: the region holding the town is not marked: {found}"
            );
        }
    }

    #[tokio::test]
    async fn a_bare_name_answers_its_best_known_place_whatever_its_tier() {
        use crate::country::CountryCode;
        use crate::record::{PlaceLayer, PlaceRecord, Prominence, Record};

        let dir = TempDir::new("bare-best-known");
        let pack = dir.join("pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        let place = |layer, name: &str, id, [lon, lat]: [f64; 2], importance| {
            Record::Place(
                layer,
                PlaceRecord {
                    alt_names: Vec::new(),
                    name: name.to_string(),
                    place_type: "town".to_string(),
                    geometry: point_geometry(lon, lat),
                    source: SourceProvenance::osm(ObjectType::Relation, id),
                    prominence: Prominence {
                        importance,
                        linked: importance > 0,
                        languages: 0,
                    },
                    wikidata: None,
                },
            )
        };
        let country = writer
            .add(
                &place(PlaceLayer::Country, "Varnland", 80, [20.0, 50.0], 200),
                None,
            )
            .expect("country");
        let region = |writer: &mut PackFixture, name, id, at, importance| {
            writer
                .add(
                    &place(PlaceLayer::Region, name, id, at, importance),
                    within(&[(PlaceLayer::Country, country)]),
                )
                .expect("region")
        };
        region(&mut writer, "Calvoria", 81, [21.0, 50.0], 180);
        let other = region(&mut writer, "Dunmere", 82, [19.0, 50.0], 120);
        writer
            .add(
                &place(PlaceLayer::Locality, "Calvoria", 83, [19.1, 50.1], 10),
                within(&[(PlaceLayer::Country, country), (PlaceLayer::Region, other)]),
            )
            .expect("locality");
        writer.set_country_codes(std::collections::HashMap::from([(
            country,
            CountryCode::parse("VA").expect("code"),
        )]));
        writer.finish().expect("finish");
        let router = build_router(state_for(&pack, true), None, None);
        for route in ["geocode", "autocomplete", "places"] {
            let found = send(&router, request("GET", &format!("/{route}?q=Calvoria")))
                .await
                .json();
            let ids = found["features"]
                .as_array()
                .expect("features")
                .iter()
                .map(|feature| feature["properties"]["id"].as_str().unwrap_or_default())
                .collect::<Vec<_>>();
            assert_eq!(
                ids.first(),
                Some(&"osm:relation:81"),
                "{route}: the best-known place of the name comes first: {ids:?}"
            );
            assert!(ids.contains(&"osm:relation:83"), "{route}: {ids:?}");
        }
    }

    #[tokio::test]
    async fn a_stated_place_that_contradicts_the_answer_follows_it_marked() {
        use crate::country::CountryCode;
        use crate::record::{ObjectType, PlaceLayer};
        use crate::search::test_corpus::{address_record, chain, place, write_located};

        let dir = TempDir::new("contradicted-stated-place");
        let pack = dir.join("pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        let country = place(
            &mut writer,
            PlaceLayer::Country,
            "Varnland",
            ObjectType::Relation,
            70,
            [20.0, 50.0],
            None,
        );
        let ostra = place(
            &mut writer,
            PlaceLayer::Region,
            "Ostra",
            ObjectType::Relation,
            71,
            [21.0, 50.0],
            chain(&[(PlaceLayer::Country, country)]),
        );
        let wesmark = place(
            &mut writer,
            PlaceLayer::Region,
            "Wesmark",
            ObjectType::Relation,
            72,
            [19.0, 50.0],
            chain(&[(PlaceLayer::Country, country)]),
        );
        let town = place(
            &mut writer,
            PlaceLayer::Locality,
            "Brenmoor",
            ObjectType::Relation,
            73,
            [21.1, 50.1],
            chain(&[(PlaceLayer::Country, country), (PlaceLayer::Region, ostra)]),
        );
        let other = place(
            &mut writer,
            PlaceLayer::Locality,
            "Quellby",
            ObjectType::Relation,
            74,
            [19.1, 50.1],
            chain(&[
                (PlaceLayer::Country, country),
                (PlaceLayer::Region, wesmark),
            ]),
        );
        for (id, number, at, region, locality, name) in [
            (
                "osm:node:7501",
                "12",
                [21.101, 50.101],
                ostra,
                town,
                "Brenmoor",
            ),
            (
                "osm:node:7502",
                "14",
                [21.102, 50.102],
                ostra,
                town,
                "Brenmoor",
            ),
            (
                "osm:node:7503",
                "3",
                [19.101, 50.101],
                wesmark,
                other,
                "Quellby",
            ),
        ] {
            let house = address_record(id, number, "Alder Road", Some(name), None);
            write_located(
                &mut writer,
                house,
                at,
                chain(&[
                    (PlaceLayer::Country, country),
                    (PlaceLayer::Region, region),
                    (PlaceLayer::Locality, locality),
                ]),
            );
        }
        for at in 0..12 {
            let id = format!("osm:node:{}", 7510 + at);
            let number = (20 + 2 * at).to_string();
            let street = format!(
                "Alder Road {}",
                ["North", "South"][usize::from(at % 2 == 0)]
            );
            write_located(
                &mut writer,
                address_record(&id, &number, &street, Some("Brenmoor"), None),
                [21.103 + f64::from(at) * 0.001, 50.103],
                chain(&[
                    (PlaceLayer::Country, country),
                    (PlaceLayer::Region, ostra),
                    (PlaceLayer::Locality, town),
                ]),
            );
        }
        writer.set_country_codes(std::collections::HashMap::from([(
            country,
            CountryCode::parse("VA").expect("code"),
        )]));
        writer.finish().expect("finish");
        let router = build_router(state_for(&pack, true), None, None);
        let ask = |uri: String| {
            let router = router.clone();
            async move {
                let found = send(&router, request("GET", &uri)).await.json();
                found["features"]
                    .as_array()
                    .expect("features")
                    .iter()
                    .map(|feature| {
                        let properties = &feature["properties"];
                        (
                            properties["id"].as_str().unwrap_or_default().to_string(),
                            properties["fallback"].as_bool().unwrap_or(false),
                        )
                    })
                    .collect::<Vec<_>>()
            }
        };
        let town = ("osm:relation:73".to_string(), true);
        let stated = ("osm:relation:72".to_string(), true);
        for (query, routes) in [
            (
                "Brenmoor%2C%20Wesmark",
                &["geocode", "autocomplete", "places"][..],
            ),
            ("Varnland%2C%20Brenmoor%2C%20Wesmark", &["geocode"][..]),
            (
                "Brenmoor%2C%20Wesmark%2C%20Varnland",
                &["geocode", "autocomplete", "places"][..],
            ),
        ] {
            for route in routes {
                let found = ask(format!("/{route}?q={query}")).await;
                assert_eq!(
                    found.first(),
                    Some(&town),
                    "{route} {query}: the finest stated place first, marked: {found:?}"
                );
                assert_eq!(
                    found.get(1),
                    Some(&stated),
                    "{route} {query}: the contradicted stated place follows at once: {found:?}"
                );
                assert_eq!(
                    found.iter().filter(|answer| **answer == stated).count(),
                    1,
                    "{route} {query}: the contradicted stated place follows once: {found:?}"
                );
            }
        }
        for route in ["geocode", "autocomplete", "places"] {
            let found = ask(format!("/{route}?q=Brenmoor%2C%20Wesmark&bbox=21,50,22,51")).await;
            assert_eq!(
                found.first(),
                Some(&town),
                "{route}: the stated town inside the box leads: {found:?}"
            );
            assert_eq!(
                found.iter().filter(|answer| **answer == stated).count(),
                0,
                "{route}: the stated region outside the box is not added: {found:?}"
            );
        }
        for route in ["geocode", "autocomplete", "places"] {
            let found = ask(format!("/{route}?q=Brenmoor%2C%20Ostra")).await;
            assert_eq!(
                found.first(),
                Some(&("osm:relation:73".to_string(), false)),
                "{route}: {found:?}"
            );
            assert!(
                found.iter().all(|(_, marked)| !marked),
                "{route}: {found:?}"
            );
        }
        for route in ["geocode", "autocomplete"] {
            let found = ask(format!(
                "/{route}?q=12%20Alder%20Road%2C%20Brenmoor%2C%20Wesmark%20"
            ))
            .await;
            assert_eq!(
                found.first(),
                Some(&("osm:node:7501".to_string(), true)),
                "{route}: the house in the stated town comes first, marked: {found:?}"
            );
            assert_eq!(
                found.get(1),
                Some(&stated),
                "{route}: the contradicted stated region follows the house at once: {found:?}"
            );
            assert_eq!(
                found.iter().filter(|answer| **answer == stated).count(),
                1,
                "{route}: the contradicted stated region follows once: {found:?}"
            );
        }
        let found = ask("/geocode?q=12%20Alder%20Road%2C%20Brenmoor%2C%20Ostra".to_string()).await;
        assert_eq!(
            found.first(),
            Some(&("osm:node:7501".to_string(), false)),
            "{found:?}"
        );
        assert!(
            !found.iter().any(|(id, _)| id == "osm:relation:71"),
            "a stated region that holds the house adds nothing: {found:?}"
        );
    }

    #[tokio::test]
    async fn autocomplete_writes_a_state_as_a_code_a_name_or_not_at_all() {
        use crate::country::CountryCode;
        use crate::record::{PlaceLayer, PlaceRecord, Prominence, Record};

        let dir = TempDir::new("autocomplete-state-forms");
        let pack = dir.join("pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        let place = |layer, name: &str, id, [lon, lat]: [f64; 2]| {
            Record::Place(
                layer,
                PlaceRecord {
                    alt_names: Vec::new(),
                    name: name.to_string(),
                    place_type: "city".to_string(),
                    geometry: point_geometry(lon, lat),
                    source: SourceProvenance::osm(ObjectType::Node, id),
                    prominence: Prominence {
                        importance: 100,
                        linked: true,
                        languages: 0,
                    },
                    wikidata: None,
                },
            )
        };
        let mut codes = std::collections::HashMap::new();
        let mut subdivisions = std::collections::HashMap::new();
        for (country, nation, state, code, lon) in [
            ("United States", "US", "Kentucky", "US-KY", -85.0),
            ("India", "IN", "Maharashtra", "IN-MH", 75.0),
            ("France", "FR", "Bretagne", "FR-BRE", 0.0),
        ] {
            let id = (lon as i64 + 1000) * 10;
            let nation_record = writer
                .add(&place(PlaceLayer::Country, country, id, [lon, 40.0]), None)
                .expect("country");
            codes.insert(nation_record, CountryCode::parse(nation).expect("code"));
            let region = writer
                .add(
                    &place(PlaceLayer::Region, state, id + 1, [lon, 41.0]),
                    within(&[(PlaceLayer::Country, nation_record)]),
                )
                .expect("region");
            subdivisions.insert(region, code.to_string());
            writer
                .add(
                    &place(PlaceLayer::Locality, "Rivertown", id + 2, [lon, 42.0]),
                    within(&[
                        (PlaceLayer::Country, nation_record),
                        (PlaceLayer::Region, region),
                    ]),
                )
                .expect("locality");
        }
        writer.set_country_codes(codes);
        writer.set_subdivision_codes(subdivisions);
        writer.finish().expect("finish");
        let router = build_router(state_for(&pack, true), None, None);

        let found = send(&router, request("GET", "/autocomplete?q=Rivertown"))
            .await
            .json();
        let mut labels = found["features"]
            .as_array()
            .expect("features")
            .iter()
            .map(|feature| feature["properties"]["label"].as_str().expect("label"))
            .collect::<Vec<_>>();
        labels.sort_unstable();
        assert_eq!(
            labels,
            [
                "Rivertown, France",
                "Rivertown, KY, United States",
                "Rivertown, Maharashtra, India",
            ]
        );
    }

    #[tokio::test]
    async fn a_result_larger_than_a_point_carries_its_bbox_on_every_route() {
        let (_dir, router) = features_router("bbox");
        let boxed = |answer: &serde_json::Value| {
            let properties = &answer["features"][0]["properties"];
            (properties["id"].clone(), properties.get("bbox").cloned())
        };
        let with = |id: &str, bbox: serde_json::Value| (serde_json::json!(id), Some(bbox));
        let town = with(
            "osm:relation:207",
            serde_json::json!([-79.6, 45.4, -79.4, 45.6]),
        );
        let street = with(
            "osm:way:230",
            serde_json::json!([-79.21, 45.1, -79.19, 45.12]),
        );
        let hall = with(
            "osm:way:240",
            serde_json::json!([-79.0002, 44.9999, -78.99985, 45.000125]),
        );
        let cafe = (serde_json::json!("osm:node:202"), None);
        let house = (serde_json::json!("osm:node:201"), None);

        for (uri, expected) in [
            ("/geocode?q=Quay%20Street", &street),
            ("/geocode?q=10%20Wharf%20Street%2C%20Millbrook", &house),
            ("/geocode?q=Seaview", &town),
            ("/places?ids=osm:relation:207", &town),
            ("/places?ids=osm:way:230", &street),
            ("/places?q=Foundry%20Hall", &hall),
            ("/places?ids=osm:way:240", &hall),
            ("/places?q=Copper%20Cafe", &cafe),
            ("/autocomplete?q=Seavi", &town),
            ("/autocomplete?q=Quay%20St", &street),
            ("/autocomplete?q=Foundry", &hall),
            ("/autocomplete?q=Copper", &cafe),
            ("/reverse?lon=-79.2&lat=45.1", &street),
            ("/reverse?lon=-79.0&lat=45.0&layer=poi", &hall),
            ("/reverse?lon=-79.1&lat=45.0&layer=poi", &cafe),
            ("/reverse?lon=-79.3&lat=45.3", &house),
        ] {
            let answer = get_ok(&router, uri).await;
            assert_eq!(&boxed(&answer), expected, "{uri}");
        }

        for (route, body, expected) in [
            (
                "/geocode",
                r#"[{"q": "Quay Street"}, {"q": "10 Wharf Street, Millbrook"}]"#,
                [&street, &house],
            ),
            (
                "/places",
                r#"[{"ids": "osm:relation:207"}, {"q": "Copper Cafe"}]"#,
                [&town, &cafe],
            ),
            (
                "/reverse",
                r#"[{"lon": -79.0, "lat": 45.0, "layer": "poi"},
                    {"lon": -79.3, "lat": 45.3}]"#,
                [&hall, &house],
            ),
        ] {
            for method in ["POST", "QUERY"] {
                let results = batch_results(&router, method, route, body).await;
                for (item, expected) in expected.into_iter().enumerate() {
                    assert_eq!(
                        &boxed(&results[item]["response"]),
                        expected,
                        "{method} {route} item {item}"
                    );
                }
            }
        }

        let rows = "{\"lon\": -79.2, \"lat\": 45.1}\n{\"lon\": -79.3, \"lat\": 45.3}\n";
        let lines = job_lines(&router, "/jobs?endpoint=reverse", rows).await;
        assert_eq!(lines.len(), 2);
        assert_eq!(boxed(&lines[0]["response"]), street);
        assert_eq!(boxed(&lines[1]["response"]), house);

        let reply = send(
            &router,
            upload(
                "/jobs?endpoint=geocode",
                "text/csv",
                "address\nQuay Street\n\"10 Wharf Street, Millbrook\"\n",
            ),
        )
        .await;
        assert_eq!(reply.status, StatusCode::CREATED);
        let rows = csv_rows(&reply.body);
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0]["geocode_bbox"],
            "-79.2100000,45.1000000,-79.1900000,45.1200000"
        );
        assert_eq!(rows[1]["geocode_bbox"], "");
    }

    fn write_zoned(writer: &mut PackFixture) -> Vec<(crate::pack::RowIndex, u16)> {
        use crate::record::context::{AdminContextTuple, RecordContext};
        use crate::record::{PlaceLayer, Record};
        let area = |layer, name: &str, id: i64, lon: f64| {
            Record::Place(layer, place(id, name, "admin_level:8", [lon, 47.5]))
        };
        let house = |id: i64, street: &str, lon: f64| -> Record {
            house(id, [lon, 47.0], address("10", street)).into()
        };
        let region = writer
            .add(&area(PlaceLayer::Region, "Lakeland", 308, -79.6), None)
            .expect("region");
        let town = writer
            .add(&area(PlaceLayer::Locality, "Portside", 307, -79.5), None)
            .expect("town");
        writer
            .add(&area(PlaceLayer::Locality, "Borderton", 309, -79.4), None)
            .expect("an area in two zones");
        writer
            .add(
                &house(301, "Maple Street", -79.0),
                Some(RecordContext {
                    admin_context: AdminContextTuple::from_tiers([
                        (PlaceLayer::Region, region),
                        (PlaceLayer::Locality, town),
                    ]),
                    ..Default::default()
                }),
            )
            .expect("a house in the town");
        writer
            .add(
                &house(302, "Cedar Street", -79.1),
                Some(RecordContext {
                    zone: Some(2),
                    ..Default::default()
                }),
            )
            .expect("a house zoned by its point");
        writer
            .add(
                &poi(303, "Thistle Cafe", "amenity:cafe", [-79.2, 47.0]).into(),
                None,
            )
            .expect("a cafe in no zone");
        vec![(region, 1), (town, 0)]
    }

    #[tokio::test]
    async fn a_result_carries_its_timezone_on_every_route() {
        let jobs = TempDir::new("timezone");
        let router = build_router(open(&FEATURES, &jobs, Limits::PATIENT), None, None);
        let osm = serde_json::json!({
            "text": "© OpenStreetMap contributors",
            "licence": "ODbL 1.0",
            "url": "https://www.openstreetmap.org/copyright",
        });
        let boundaries = serde_json::json!({
            "text": "Timezone boundaries © OpenStreetMap contributors",
            "licence": "ODbL 1.0",
            "url": "https://github.com/evansiroky/timezone-boundary-builder",
        });
        let zoned = |answer: &serde_json::Value| {
            let properties = &answer["features"][0]["properties"];
            (
                properties["id"].clone(),
                properties.get("timezone").cloned(),
                answer["geocoding"]["attribution"].clone(),
            )
        };
        let within = |id: &str, zone: &str| {
            (
                serde_json::json!(id),
                Some(serde_json::json!(zone)),
                serde_json::json!([osm, boundaries]),
            )
        };
        let without = |id: &str| (serde_json::json!(id), None, serde_json::json!([osm]));
        let region = within("osm:relation:308", "America/Winnipeg");
        let town = within("osm:relation:307", "America/Toronto");
        let border = without("osm:relation:309");
        let king = within("osm:node:301", "America/Toronto");
        let queen = within("osm:node:302", "America/Detroit");
        let cafe = without("osm:node:303");

        for (uri, expected) in [
            ("/geocode?q=10%20Maple%20Street", &king),
            ("/geocode?q=10%20Cedar%20Street", &queen),
            ("/geocode?q=Portside", &town),
            ("/geocode?q=Lakeland", &region),
            ("/geocode?q=Borderton", &border),
            ("/places?ids=osm:relation:307", &town),
            ("/places?ids=osm:relation:309", &border),
            ("/places?ids=osm:relation:308", &region),
            ("/places?q=Thistle%20Cafe", &cafe),
            ("/autocomplete?q=10%20Maple%20St", &king),
            ("/autocomplete?q=Portsi", &town),
            ("/autocomplete?q=Thistle", &cafe),
            ("/reverse?lon=-79.0&lat=47.0", &king),
            ("/reverse?lon=-79.1&lat=47.0", &queen),
            ("/reverse?lon=-79.2&lat=47.0&layer=poi", &cafe),
        ] {
            let answer = get_ok(&router, uri).await;
            assert_eq!(&zoned(&answer), expected, "{uri}");
        }

        for (route, body, expected) in [
            (
                "/geocode",
                r#"[{"q": "10 Maple Street"}, {"q": "Borderton"}]"#,
                [&king, &border],
            ),
            (
                "/places",
                r#"[{"ids": "osm:relation:308"}, {"q": "Thistle Cafe"}]"#,
                [&region, &cafe],
            ),
            (
                "/reverse",
                r#"[{"lon": -79.0, "lat": 47.0},
                    {"lon": -79.2, "lat": 47.0, "layer": "poi"}]"#,
                [&king, &cafe],
            ),
        ] {
            for method in ["POST", "QUERY"] {
                let results = batch_results(&router, method, route, body).await;
                for (item, expected) in expected.into_iter().enumerate() {
                    assert_eq!(
                        results[item]["status"], 200,
                        "{method} {route} item {item}: {}",
                        results[item]
                    );
                    assert_eq!(
                        &zoned(&results[item]["response"]),
                        expected,
                        "{method} {route} item {item}"
                    );
                }
            }
        }

        let rows = "{\"lon\": -79.1, \"lat\": 47.0}\n\
                    {\"lon\": -79.2, \"lat\": 47.0, \"layer\": \"poi\"}\n";
        let lines = job_lines(&router, "/jobs?endpoint=reverse", rows).await;
        assert_eq!(lines.len(), 2);
        assert_eq!(zoned(&lines[0]["response"]), queen);
        assert_eq!(zoned(&lines[1]["response"]), cafe);

        let rows = job_csv(
            &router,
            "/jobs?endpoint=geocode",
            "address\n10 Maple Street\nBorderton\n",
        )
        .await;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["geocode_timezone"], "America/Toronto");
        assert_eq!(rows[1]["geocode_timezone"], "");

        let (_jobs, router) = king_router("no-timezone");
        for uri in [
            "/geocode?q=10%20King%20Street%2C%20Toronto",
            "/reverse?lon=-79.0&lat=43.0",
            "/autocomplete?q=10%20King%20St",
        ] {
            let reply = send(&router, request("GET", uri)).await;
            assert_eq!(zoned(&reply.json()), without("osm:node:1"), "{uri}");
        }
    }

    #[tokio::test]
    async fn a_vendor_writes_the_zone_and_its_offset_now() {
        let (_dir, router) = features_router("timezone-vendors");
        let now = |zone: &str| crate::compat::time_zone::Offset::now(zone).expect("a zone");
        let here = |uri: &'static str| {
            let router = router.clone();
            async move {
                let answer = get_ok(&router, uri).await;
                let body = answer;
                body["items"][0]["timeZone"].clone()
            }
        };
        let zone = |name: &str| serde_json::json!({"name": name, "utcOffset": now(name).text()});
        assert_eq!(
            here("/compat/here/v1/geocode?q=10%20Maple%20Street&show=tz").await,
            zone("America/Toronto")
        );
        assert_eq!(
            here("/compat/here/v1/revgeocode?at=47.0,-79.1&show=streetInfo,tz").await,
            zone("America/Detroit")
        );
        assert_eq!(
            here("/compat/here/v1/geocode?q=10%20Maple%20Street").await,
            serde_json::Value::Null,
            "not asked"
        );

        let google = Request::builder()
            .method("POST")
            .uri("/compat/google/v1/places:searchText")
            .header(header::CONTENT_TYPE, "application/json")
            .header(
                "x-goog-fieldmask",
                "places.timeZone,places.utcOffsetMinutes",
            )
            .body(Body::from(r#"{"textQuery": "10 Maple Street"}"#))
            .unwrap();
        let reply = send(&router, google).await;
        assert_eq!(reply.status, StatusCode::OK);
        let place = reply.json()["places"][0].clone();
        assert_eq!(
            place,
            serde_json::json!({
                "timeZone": {"id": "America/Toronto"},
                "utcOffsetMinutes": now("America/Toronto").minutes(),
            })
        );
    }

    fn write_entered(writer: &mut PackFixture) {
        use crate::geo::Entrance;
        use crate::record::{PoiDetails, PoiRecord, Record};
        let entrance = |lon: i32, lat: i32, kind: &str| Entrance {
            at_e7: [lon, lat],
            kind: kind.to_string(),
        };
        let house = |id: i64, street: &str, lon: f64, access| -> Record {
            AddressRecord {
                building: None,
                access,
                disputed: false,
                street_postcodes: Vec::new(),
                address: address("10", street),
                geometry: point_geometry(lon, 49.0),
                location_precision: LocationPrecision::Centroid,
                source: SourceProvenance::osm(ObjectType::Way, id),
            }
            .into()
        };
        let poi = |id: i64, name: &str, lon: f64, details| -> Record {
            PoiRecord {
                details,
                source: SourceProvenance::osm(ObjectType::Way, id),
                ..poi(id, name, "amenity:cafe", [lon, 49.0])
            }
            .into()
        };
        for record in [
            house(
                401,
                "Birch Street",
                -79.0,
                vec![
                    entrance(-790_000_500, 489_999_000, "main"),
                    entrance(-789_999_000, 490_001_250, "service"),
                ],
            ),
            house(402, "Elm Street", -79.1, Vec::new()),
            poi(
                403,
                "Beacon Hall",
                -79.2,
                PoiDetails {
                    access: vec![entrance(-792_000_000, 490_002_000, "yes")],
                    ..PoiDetails::default()
                }
                .kept(),
            ),
            poi(404, "Pebble Cafe", -79.3, None),
        ] {
            writer.add(&record, None).expect("write");
        }
    }

    #[tokio::test]
    async fn a_result_carries_its_access_points_on_every_route() {
        let (_dir, router) = features_router("access");
        let entered = |answer: &serde_json::Value| {
            let properties = &answer["features"][0]["properties"];
            (properties["id"].clone(), properties.get("access").cloned())
        };
        let king = (
            serde_json::json!("osm:way:401"),
            Some(serde_json::json!([
                {"lon": -79.00005, "lat": 48.9999, "kind": "main"},
                {"lon": -78.9999, "lat": 49.000125, "kind": "service"},
            ])),
        );
        let hall = (
            serde_json::json!("osm:way:403"),
            Some(serde_json::json!([{"lon": -79.2, "lat": 49.0002, "kind": "yes"}])),
        );
        let queen = (serde_json::json!("osm:way:402"), None);
        let cafe = (serde_json::json!("osm:way:404"), None);

        for (uri, expected) in [
            ("/geocode?q=10%20Birch%20Street", &king),
            ("/geocode?q=10%20Elm%20Street", &queen),
            ("/places?q=Beacon%20Hall", &hall),
            ("/places?ids=osm:way:403", &hall),
            ("/places?q=Pebble%20Cafe", &cafe),
            ("/places?ids=osm:way:404", &cafe),
            ("/autocomplete?q=10%20Birch%20St", &king),
            ("/autocomplete?q=Beacon", &hall),
            ("/autocomplete?q=Pebble", &cafe),
            ("/reverse?lon=-79.0&lat=49.0", &king),
            ("/reverse?lon=-79.1&lat=49.0", &queen),
            ("/reverse?lon=-79.2&lat=49.0&layer=poi", &hall),
            ("/reverse?lon=-79.3&lat=49.0&layer=poi", &cafe),
        ] {
            let answer = get_ok(&router, uri).await;
            assert_eq!(&entered(&answer), expected, "{uri}");
        }

        for (route, body, expected) in [
            (
                "/geocode",
                r#"[{"q": "10 Birch Street"}, {"q": "10 Elm Street"}]"#,
                [&king, &queen],
            ),
            (
                "/places",
                r#"[{"ids": "osm:way:403"}, {"q": "Pebble Cafe"}]"#,
                [&hall, &cafe],
            ),
            (
                "/reverse",
                r#"[{"lon": -79.0, "lat": 49.0},
                    {"lon": -79.3, "lat": 49.0, "layer": "poi"}]"#,
                [&king, &cafe],
            ),
        ] {
            for method in ["POST", "QUERY"] {
                let results = batch_results(&router, method, route, body).await;
                for (item, expected) in expected.into_iter().enumerate() {
                    assert_eq!(
                        &entered(&results[item]["response"]),
                        expected,
                        "{method} {route} item {item}"
                    );
                }
            }
        }

        let rows = "{\"lon\": -79.2, \"lat\": 49.0, \"layer\": \"poi\"}\n\
                    {\"lon\": -79.1, \"lat\": 49.0}\n";
        let lines = job_lines(&router, "/jobs?endpoint=reverse", rows).await;
        assert_eq!(lines.len(), 2);
        assert_eq!(entered(&lines[0]["response"]), hall);
        assert_eq!(entered(&lines[1]["response"]), queen);

        let rows = job_csv(
            &router,
            "/jobs?endpoint=geocode",
            "address\n10 Birch Street\n10 Elm Street\n",
        )
        .await;
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0]["geocode_access"],
            "-79.0000500,48.9999000,main; -78.9999000,49.0001250,service"
        );
        assert_eq!(rows[1]["geocode_access"], "");
    }

    pub(crate) fn write_stated_names_pack(dir: &Path) {
        let _ = std::fs::remove_dir_all(dir);
        let mut writer = PackFixture::create(dir).expect("writer");
        let mut areas = Areas::default();
        write_stated_names(&mut writer, &mut areas);
        writer.finish().expect("finish");
    }

    fn write_stated_names(writer: &mut PackFixture, areas: &mut Areas) {
        use crate::country::CountryCode;
        use crate::record::{PlaceLayer, Record};
        let mut area = |layer, name: &str, id: i64| {
            let record = Record::Place(layer, place(id, name, "admin_level:4", [0.0, 0.0]));
            writer.add(&record, None).expect("area")
        };
        let austria = area(PlaceLayer::Country, "Österreich", 1);
        let wien = area(PlaceLayer::Region, "Wien", 2);
        let germany = area(PlaceLayer::Country, "Deutschland", 3);
        let munich = area(PlaceLayer::Locality, "München", 4);
        let russia = area(PlaceLayer::Country, "Россия", 5);
        let moscow = area(PlaceLayer::Locality, "Москва", 6);
        let switzerland = area(PlaceLayer::Country, "Schweiz/Suisse/Svizzera/Svizra", 7);
        let conthey = area(PlaceLayer::District, "Conthey", 8);
        let luxembourg = area(PlaceLayer::Country, "Luxembourg", 9);
        let letzebuerg = area(PlaceLayer::Locality, "Lëtzebuerg", 10);
        let code = |code: &str| CountryCode::parse(code).expect("code");
        areas.country_codes.extend([
            (austria, code("AT")),
            (germany, code("DE")),
            (russia, code("RU")),
            (switzerland, code("CH")),
        ]);
        let names = |names: [(&str, &str); 4]| {
            names
                .iter()
                .map(|(code, name)| (code.to_string(), name.to_string()))
                .collect::<Vec<_>>()
        };
        areas.language_names.extend([
            (
                austria,
                names([
                    ("en", "Austria"),
                    ("fr", "Autriche"),
                    ("de", "Österreich"),
                    ("ru", "Австрия"),
                ]),
            ),
            (
                wien,
                names([
                    ("en", "Vienna"),
                    ("fr", "Vienne"),
                    ("de", "Wien"),
                    ("ru", "Вена"),
                ]),
            ),
            (
                germany,
                names([
                    ("en", "Germany"),
                    ("fr", "Allemagne"),
                    ("de", "Deutschland"),
                    ("ru", "Германия"),
                ]),
            ),
            (
                munich,
                names([
                    ("en", "Munich"),
                    ("fr", "Munich"),
                    ("de", "München"),
                    ("ru", "Мюнхен"),
                ]),
            ),
            (
                russia,
                names([
                    ("en", "Russia"),
                    ("fr", "Russie"),
                    ("de", "Russland"),
                    ("ru", "Россия"),
                ]),
            ),
            (
                moscow,
                names([
                    ("en", "Moscow"),
                    ("fr", "Moscou"),
                    ("de", "Moskau"),
                    ("ru", "Москва"),
                ]),
            ),
            (
                switzerland,
                names([
                    ("de", "Schweiz"),
                    ("fr", "Suisse"),
                    ("it", "Svizzera"),
                    ("rm", "Svizra"),
                ]),
            ),
            (
                conthey,
                names([
                    ("de", "Gundis"),
                    ("fr", "Conthey"),
                    ("it", "Conthey"),
                    ("rm", "Gundis"),
                ]),
            ),
            (
                letzebuerg,
                names([
                    ("lb", "Lëtzebuerg"),
                    ("fr", "Luxembourg"),
                    ("de", "Luxemburg"),
                    ("en", "Luxembourg City"),
                ]),
            ),
        ]);
        areas.replace_writer_maps(writer);
        let house = |id: i64,
                     lon: f64,
                     number: &str,
                     street: &str,
                     town: &str,
                     postcode: &str,
                     country: Option<&str>|
         -> Record {
            house(
                id,
                [lon, 10.0],
                AddressComponents {
                    locality: Some(town.to_string()),
                    postcode: Some(postcode.to_string()),
                    country: country.map(str::to_string),
                    ..address(number, street)
                },
            )
            .into()
        };
        for (record, context) in [
            (
                house(11, 10.0, "42", "Heinestraße", "Vienna", "1020", Some("AT")),
                within(&[(PlaceLayer::Country, austria), (PlaceLayer::Region, wien)]),
            ),
            (
                house(12, 11.0, "1", "Marienplatz", "Munich", "80331", None),
                within(&[
                    (PlaceLayer::Country, germany),
                    (PlaceLayer::Locality, munich),
                ]),
            ),
            (
                house(
                    13,
                    12.0,
                    "43",
                    "Измайловский бульвар",
                    "Moscow",
                    "105043",
                    None,
                ),
                within(&[
                    (PlaceLayer::Country, russia),
                    (PlaceLayer::Locality, moscow),
                ]),
            ),
            (
                house(
                    15,
                    14.0,
                    "67",
                    "Route de la Télécabine",
                    "Nendaz",
                    "1997",
                    None,
                ),
                within(&[
                    (PlaceLayer::Country, switzerland),
                    (PlaceLayer::District, conthey),
                ]),
            ),
            (
                house(
                    16,
                    15.0,
                    "2",
                    "Rue du Fort",
                    "Lëtzebuerg",
                    "1124",
                    Some("Luxembourg"),
                ),
                within(&[
                    (PlaceLayer::Country, luxembourg),
                    (PlaceLayer::Locality, letzebuerg),
                ]),
            ),
            (
                house(14, 13.0, "5", "Hauptstraße", "Schwabing", "80801", None),
                within(&[
                    (PlaceLayer::Country, germany),
                    (PlaceLayer::Locality, munich),
                ]),
            ),
        ] {
            writer.add(&record, context).expect("write");
        }
    }

    #[tokio::test]
    async fn a_stated_place_is_named_as_its_area_in_every_language() {
        let (_dir, router) = features_router("stated-names");
        let named = |answer: &serde_json::Value| {
            let properties = &answer["features"][0]["properties"];
            (
                properties["label"].clone(),
                properties["address"]["locality"].clone(),
                properties["address_lines"].clone(),
            )
        };
        let expect = |label: &str, town: &str, lines: &[&str]| {
            (
                serde_json::json!(label),
                serde_json::json!(town),
                serde_json::json!(lines),
            )
        };
        for (route, lon, lang, expected) in [
            (
                "/geocode?q=42%20Heinestra%C3%9Fe",
                10.0,
                "",
                expect(
                    "42 Heinestraße, Wien, 1020, AT",
                    "Wien",
                    &["Heinestraße 42", "1020 Wien", "Österreich"],
                ),
            ),
            (
                "/geocode?q=42%20Heinestra%C3%9Fe",
                10.0,
                "en",
                expect(
                    "42 Heinestraße, Vienna, 1020, AT",
                    "Vienna",
                    &["Heinestraße 42", "1020 Vienna", "Austria"],
                ),
            ),
            (
                "/geocode?q=42%20Heinestra%C3%9Fe",
                10.0,
                "fr",
                expect(
                    "42 Heinestraße, Vienne, 1020, AT",
                    "Vienne",
                    &["Heinestraße 42", "1020 Vienne", "Autriche"],
                ),
            ),
            (
                "/geocode?q=42%20Heinestra%C3%9Fe",
                10.0,
                "ru",
                expect(
                    "42 Heinestraße, Вена, 1020, AT",
                    "Вена",
                    &["Heinestraße 42", "1020 Вена", "Австрия"],
                ),
            ),
            (
                "/geocode?q=1%20Marienplatz",
                11.0,
                "",
                expect(
                    "1 Marienplatz, München, 80331",
                    "München",
                    &["Marienplatz 1", "80331 München", "Deutschland"],
                ),
            ),
            (
                "/geocode?q=1%20Marienplatz",
                11.0,
                "fr",
                expect(
                    "1 Marienplatz, Munich, 80331",
                    "Munich",
                    &["Marienplatz 1", "80331 Munich", "Allemagne"],
                ),
            ),
            (
                "/geocode?q=1%20Marienplatz",
                11.0,
                "ru",
                expect(
                    "1 Marienplatz, Мюнхен, 80331",
                    "Мюнхен",
                    &["Marienplatz 1", "80331 Мюнхен", "Германия"],
                ),
            ),
            (
                "/geocode?q=43%20%D0%98%D0%B7%D0%BC%D0%B0%D0%B9%D0%BB%D0%BE%D0%B2%D1%81%D0%BA%D0%B8%D0%B9%20%D0%B1%D1%83%D0%BB%D1%8C%D0%B2%D0%B0%D1%80",
                12.0,
                "",
                expect(
                    "43 Измайловский бульвар, Москва, 105043",
                    "Москва",
                    &["Измайловский бульвар, 43", "Москва", "Россия", "105043"],
                ),
            ),
            (
                "/geocode?q=43%20%D0%98%D0%B7%D0%BC%D0%B0%D0%B9%D0%BB%D0%BE%D0%B2%D1%81%D0%BA%D0%B8%D0%B9%20%D0%B1%D1%83%D0%BB%D1%8C%D0%B2%D0%B0%D1%80",
                12.0,
                "de",
                expect(
                    "43 Измайловский бульвар, Moskau, 105043",
                    "Moskau",
                    &["Измайловский бульвар, 43", "Moskau", "Russland", "105043"],
                ),
            ),
            (
                "/geocode?q=5%20Hauptstra%C3%9Fe",
                13.0,
                "en",
                expect(
                    "5 Hauptstraße, Schwabing, 80801",
                    "Schwabing",
                    &["Hauptstraße 5", "80801 Schwabing", "Germany"],
                ),
            ),
        ] {
            let lang = if lang.is_empty() {
                String::new()
            } else {
                format!("&lang={lang}")
            };
            for uri in [
                format!("{route}{lang}"),
                format!("/reverse?lon={lon}&lat=10.0{lang}"),
            ] {
                let answer = get_ok(&router, &uri).await;
                assert_eq!(named(&answer), expected, "{uri}");
            }
        }
    }

    #[tokio::test]
    async fn a_stated_area_that_names_its_own_area_keeps_that_name() {
        let (_dir, router) = features_router("stated-own-name");
        for uri in [
            "/geocode?q=2%20Rue%20du%20Fort",
            "/reverse?lon=15.0&lat=10.0",
        ] {
            let answer = get_ok(&router, uri).await;
            let address = &answer["features"][0]["properties"]["address"];
            assert_eq!(address["country"], "Luxembourg", "{uri}");
            assert_eq!(address["locality"], "Lëtzebuerg", "{uri}");
        }
    }

    struct Canada {
        canada: crate::pack::RowIndex,
        ontario: crate::pack::RowIndex,
        toronto: crate::pack::RowIndex,
        germany: crate::pack::RowIndex,
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "a test fills an optional context with it"
    )]
    fn within(
        tiers: &[(crate::record::PlaceLayer, crate::pack::RowIndex)],
    ) -> Option<crate::record::context::RecordContext> {
        Some(crate::record::context::RecordContext {
            admin_context: crate::record::context::AdminContextTuple::from_tiers(
                tiers.iter().copied(),
            ),
            ..Default::default()
        })
    }

    fn write_canada(writer: &mut PackFixture, areas: &mut Areas) -> Canada {
        use crate::country::CountryCode;
        use crate::record::{PlaceLayer, Record};
        let mut place = |layer, name: &str, id, context, importance: u8| {
            let area = crate::record::PlaceRecord {
                prominence: crate::record::Prominence {
                    importance,
                    linked: importance > 0,
                    languages: 0,
                },
                ..place(id, name, "admin_level:8", [-79.6, 52.5])
            };
            let id = writer.add(&Record::Place(layer, area), context);
            id.expect("area")
        };
        let canada = place(PlaceLayer::Country, "Canada", 511, None, 0);
        let in_canada = [(PlaceLayer::Country, canada)];
        let ontario = place(PlaceLayer::Region, "Ontario", 512, within(&in_canada), 0);
        let in_ontario = [in_canada[0], (PlaceLayer::Region, ontario)];
        let toronto = place(
            PlaceLayer::Locality,
            "Toronto",
            513,
            within(&in_ontario),
            140,
        );
        place(
            PlaceLayer::Locality,
            "Torino",
            515,
            within(&in_ontario),
            140,
        );
        let germany = place(PlaceLayer::Country, "Deutschland", 514, None, 0);
        let code = |code: &str| CountryCode::parse(code).expect("code");
        areas
            .country_codes
            .extend([(canada, code("CA")), (germany, code("DE"))]);
        areas.subdivision_codes.insert(ontario, "CA-ON".to_string());
        areas
            .language_names
            .insert(canada, vec![("de".to_string(), "Kanada".to_string())]);
        areas.default_languages.insert(canada, "en".to_string());
        areas.context_names.extend([
            (canada, vec!["Canada".to_string()]),
            (ontario, vec!["Ontario".to_string()]),
            (toronto, vec!["Toronto".to_string()]),
        ]);
        areas.replace_writer_maps(writer);
        Canada {
            canada,
            ontario,
            toronto,
            germany,
        }
    }

    fn write_lined(writer: &mut PackFixture, areas: &Canada) {
        use crate::record::{PlaceLayer, PoiRecord, Record};
        let stated = |number: &str, street: &str| address(number, street);
        let house = |id: i64, address: AddressComponents, lon: f64| -> Record {
            house(id, [lon, 51.0], address).into()
        };
        let poi = |id: i64, name: &str, address, lon: f64| -> Record {
            PoiRecord {
                address,
                ..poi(id, name, "amenity:cafe", [lon, 51.0])
            }
            .into()
        };
        let in_toronto = || {
            within(&[
                (PlaceLayer::Country, areas.canada),
                (PlaceLayer::Region, areas.ontario),
                (PlaceLayer::Locality, areas.toronto),
            ])
        };
        for (record, context) in [
            (
                house(
                    501,
                    AddressComponents {
                        postcode: Some("M5J 1A1".to_string()),
                        ..stated("10", "Front Street West")
                    },
                    -79.0,
                ),
                in_toronto(),
            ),
            (
                house(
                    502,
                    AddressComponents {
                        unit: Some("Apt 4".to_string()),
                        ..stated("20", "Dundas Street")
                    },
                    -79.1,
                ),
                in_toronto(),
            ),
            (
                house(
                    503,
                    AddressComponents {
                        locality: Some("Berlin".to_string()),
                        postcode: Some("10117".to_string()),
                        ..stated("12", "Unter den Linden")
                    },
                    -79.2,
                ),
                within(&[(PlaceLayer::Country, areas.germany)]),
            ),
            (house(504, stated("30", "Lone Road"), -79.3), None),
            (
                poi(505, "Ember Cafe", Some(stated("5", "Bay Street")), -79.4),
                in_toronto(),
            ),
            (poi(506, "Granary Hall", None, -79.5), in_toronto()),
        ] {
            writer.add(&record, context).expect("write");
        }
    }

    #[tokio::test]
    async fn a_result_carries_its_address_lines_on_every_route() {
        let (_dir, router) = features_router("address-lines");
        let lined = |answer: &serde_json::Value| {
            let properties = &answer["features"][0]["properties"];
            (
                properties["id"].clone(),
                properties.get("address_lines").cloned(),
            )
        };
        let with = |id: &str, lines: serde_json::Value| (serde_json::json!(id), Some(lines));
        let without = |id: &str| (serde_json::json!(id), None);
        let king = with(
            "osm:node:501",
            serde_json::json!(["10 Front Street West", "Toronto, ON M5J 1A1", "Canada"]),
        );
        let queen = with(
            "osm:node:502",
            serde_json::json!(["Apt 4", "20 Dundas Street", "Toronto, ON", "Canada"]),
        );
        let linden = with(
            "osm:node:503",
            serde_json::json!(["Unter den Linden 12", "10117 Berlin", "Deutschland"]),
        );
        let lone = without("osm:node:504");
        let cafe = with(
            "osm:node:505",
            serde_json::json!(["5 Bay Street", "Toronto, ON", "Canada"]),
        );
        let hall = without("osm:node:506");
        let town = without("osm:relation:513");
        let king_in_german = with(
            "osm:node:501",
            serde_json::json!(["10 Front Street West", "Toronto, ON M5J 1A1", "Kanada"]),
        );

        for (uri, expected) in [
            ("/geocode?q=10%20Front%20Street%20West", &king),
            (
                "/geocode?q=10%20Front%20Street%20West&lang=de",
                &king_in_german,
            ),
            ("/geocode?q=20%20Dundas%20Street", &queen),
            ("/geocode?q=Unter%20den%20Linden%2012", &linden),
            ("/geocode?q=30%20Lone%20Road", &lone),
            ("/geocode?q=Toronto", &town),
            ("/places?q=Ember%20Cafe", &cafe),
            ("/places?ids=osm:node:505", &cafe),
            (
                "/places?ids=osm:node:505&lang=de",
                &with(
                    "osm:node:505",
                    serde_json::json!(["5 Bay Street", "Toronto, ON", "Kanada"]),
                ),
            ),
            ("/places?q=Granary%20Hall", &hall),
            ("/places?ids=osm:node:506", &hall),
            ("/autocomplete?q=10%20Front%20St", &king),
            ("/autocomplete?q=10%20Front%20St&lang=de", &king_in_german),
            ("/autocomplete?q=Ember", &cafe),
            ("/autocomplete?q=Granary", &hall),
            ("/reverse?lon=-79.0&lat=51.0", &king),
            ("/reverse?lon=-79.0&lat=51.0&lang=de", &king_in_german),
            ("/reverse?lon=-79.1&lat=51.0", &queen),
            ("/reverse?lon=-79.2&lat=51.0", &linden),
            ("/reverse?lon=-79.3&lat=51.0", &lone),
            ("/reverse?lon=-79.4&lat=51.0&layer=poi", &cafe),
            ("/reverse?lon=-79.5&lat=51.0&layer=poi", &hall),
        ] {
            let answer = get_ok(&router, uri).await;
            assert_eq!(&lined(&answer), expected, "{uri}");
        }
        let reply = send(&router, request("GET", "/reverse?lon=-79.0&lat=51.0")).await;
        let areas = reply.json()["features"]
            .as_array()
            .expect("features")
            .iter()
            .skip(1)
            .map(|feature| {
                let properties = &feature["properties"];
                (
                    properties["layer"].clone(),
                    properties.get("address_lines").cloned(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            areas,
            ["locality", "region", "country"].map(|layer| (serde_json::json!(layer), None))
        );

        for (route, body, expected) in [
            (
                "/geocode",
                r#"[{"q": "10 Front Street West"}, {"q": "30 Lone Road"},
                    {"q": "10 Front Street West", "lang": "de"}]"#,
                [&king, &lone, &king_in_german],
            ),
            (
                "/places",
                r#"[{"ids": "osm:node:505"}, {"q": "Granary Hall"}, {"q": "Ember Cafe"}]"#,
                [&cafe, &hall, &cafe],
            ),
            (
                "/reverse",
                r#"[{"lon": -79.1, "lat": 51.0},
                    {"lon": -79.5, "lat": 51.0, "layer": "poi"},
                    {"lon": -79.2, "lat": 51.0}]"#,
                [&queen, &hall, &linden],
            ),
        ] {
            for method in ["POST", "QUERY"] {
                let results = batch_results(&router, method, route, body).await;
                for (item, expected) in expected.into_iter().enumerate() {
                    assert_eq!(
                        &lined(&results[item]["response"]),
                        expected,
                        "{method} {route} item {item}"
                    );
                }
            }
        }

        let rows = "{\"lon\": -79.4, \"lat\": 51.0, \"layer\": \"poi\"}\n\
                    {\"lon\": -79.3, \"lat\": 51.0}\n";
        let lines = job_lines(&router, "/jobs?endpoint=reverse", rows).await;
        assert_eq!(lines.len(), 2);
        assert_eq!(lined(&lines[0]["response"]), cafe);
        assert_eq!(lined(&lines[1]["response"]), lone);

        let rows = job_csv(
            &router,
            "/jobs?endpoint=geocode",
            "address\n10 Front Street West\n30 Lone Road\n20 Dundas Street\n",
        )
        .await;
        assert_eq!(rows.len(), 3);
        assert_eq!(
            rows[0]["geocode_address_lines"],
            "10 Front Street West; Toronto, ON M5J 1A1; Canada"
        );
        assert_eq!(rows[1]["geocode_address_lines"], "");
        assert_eq!(
            rows[2]["geocode_address_lines"],
            "Apt 4; 20 Dundas Street; Toronto, ON; Canada"
        );
    }

    fn write_matched(writer: &mut PackFixture, areas: &Canada) {
        use crate::record::PlaceLayer;
        let context = within(&[
            (PlaceLayer::Country, areas.canada),
            (PlaceLayer::Region, areas.ontario),
            (PlaceLayer::Locality, areas.toronto),
        ]);
        let address = AddressComponents {
            postcode: Some("M5H 1A1".to_string()),
            ..address("10", "King Street West")
        };
        let house = house(601, [-79.0, 53.0], address);
        let cafe = poi(605, "Lantern Cafe", "amenity:cafe", [-79.4, 53.0]);
        let market = poi(
            606,
            "Lamplight Market",
            "amenity:marketplace",
            [-79.01, 53.0],
        );
        let abbreviated = AddressRecord {
            building: None,
            address: AddressComponents {
                number: "12".to_string(),
                street: Some("Queen St W".to_string()),
                postcode: None,
                ..house.address.clone()
            },
            geometry: point_geometry(-79.2, 53.0),
            source: SourceProvenance::osm(ObjectType::Node, 602),
            ..house.clone()
        };
        writer.add(&house.into(), context.clone()).expect("house");
        writer
            .add(&abbreviated.into(), context.clone())
            .expect("abbreviated house");
        writer.add(&cafe.into(), context.clone()).expect("cafe");
        writer.add(&market.into(), context).expect("market");
    }

    fn write_reverse_houses(writer: &mut PackFixture) {
        for (id, number, lon) in [
            (801, "10", -79.0),
            (802, "12", -79.0001),
            (803, "14", -79.0002),
        ] {
            let house = house(id, [lon, 43.0], address(number, "Mill Lane"));
            writer.add(&house.into(), None).expect("house");
        }
    }

    #[tokio::test]
    async fn a_reverse_with_a_layer_answers_its_nearest_results_up_to_the_limit() {
        let (_dir, router) = features_router("reverse-limit");
        let reply = send(
            &router,
            request(
                "GET",
                "/reverse?lon=-79.00005&lat=43.0&layer=address&limit=5",
            ),
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK);
        let nearest = feature_ids(&reply.json());
        assert_eq!(nearest.len(), 3, "{nearest:?}");
        assert_eq!(nearest[2], "osm:node:803", "nearest first");
        let reply = send(
            &router,
            request(
                "GET",
                "/reverse?lon=-79.00005&lat=43.0&layer=address&limit=2",
            ),
        )
        .await;
        assert_eq!(feature_ids(&reply.json()).len(), 2);
        let reply = send(
            &router,
            request("GET", "/reverse?lon=-79.00005&lat=43.0&layer=address"),
        )
        .await;
        assert_eq!(feature_ids(&reply.json()).len(), 1);
        let reply = send(
            &router,
            request("GET", "/reverse?lon=-79.0&lat=43.0&limit=2"),
        )
        .await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    }

    fn write_reverse_streets(writer: &mut PackFixture) {
        let street = |id, name: &str, coordinates: Vec<[f64; 2]>| crate::record::StreetRecord {
            language_names: Vec::new(),
            other_ways: Default::default(),
            road_class: crate::record::RoadClass::Residential,
            alt_names: Vec::new(),
            locality: None,
            name: name.to_string(),
            representative_point: coordinates[0],
            geometry: geojson::Geometry::new(geojson::GeometryValue::LineString {
                coordinates: coordinates
                    .into_iter()
                    .map(|point| point.to_vec().into())
                    .collect(),
            }),
            source: SourceProvenance::osm(ObjectType::Way, id),
        };
        let near = (0..8)
            .map(|step| [-79.0 + f64::from(step) * 0.00002, 59.00005])
            .collect();
        writer
            .add(&street(901, "Court Street", near).into(), None)
            .expect("near");
        writer
            .add(
                &street(
                    902,
                    "Park Place",
                    vec![[-79.0, 59.0001], [-78.9998, 59.0001]],
                )
                .into(),
                None,
            )
            .expect("far");
    }

    #[tokio::test]
    async fn a_reverse_with_a_limit_answers_each_street_once() {
        let (_dir, router) = features_router("reverse-streets");
        let reply = send(
            &router,
            request(
                "GET",
                "/reverse?lon=-79.00005&lat=59.0&layer=street&limit=5",
            ),
        )
        .await;
        assert_eq!(feature_ids(&reply.json()), ["osm:way:901", "osm:way:902"]);
        let reply = send(
            &router,
            request("GET", "/reverse?lon=-79.00005&lat=59.0&layer=street"),
        )
        .await;
        assert_eq!(feature_ids(&reply.json()), ["osm:way:901"]);
    }

    #[tokio::test]
    async fn parcel_geocode_requires_a_unique_location_in_the_stated_prefecture() {
        use crate::record::{PlaceLayer, PlaceRecord, Record};

        let dir = TempDir::new("parcel-geocode");
        let pack = dir.join("pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        writer.set_dataset_meta(BTreeMap::from([(
            "registry".to_owned(),
            crate::record::DatasetMeta {
                licence: None,
                parcels: true,
            },
        )]));
        let osaka = writer
            .add(
                &Record::Place(
                    PlaceLayer::SubRegion,
                    PlaceRecord {
                        alt_names: Vec::new(),
                        name: "大阪府".to_owned(),
                        place_type: "admin_level:4".to_owned(),
                        geometry: point_geometry(135.52, 34.68),
                        source: SourceProvenance::osm(ObjectType::Relation, 1),
                        prominence: Default::default(),
                        wikidata: None,
                    },
                ),
                None,
            )
            .expect("prefecture");
        writer
            .add(
                &Record::Place(
                    PlaceLayer::SubRegion,
                    PlaceRecord {
                        alt_names: Vec::new(),
                        name: "京都府".to_owned(),
                        place_type: "admin_level:4".to_owned(),
                        geometry: point_geometry(135.76, 35.02),
                        source: SourceProvenance::osm(ObjectType::Relation, 2),
                        prominence: Default::default(),
                        wikidata: None,
                    },
                ),
                None,
            )
            .expect("stated prefecture");
        for (row, number, lon) in [
            (1, "31-57", 135.61),
            (2, "31-57", 135.63),
            (3, "42-53", 135.62),
        ] {
            writer
                .add(
                    &AddressRecord {
                        building: None,
                        access: Vec::new(),
                        disputed: false,
                        street_postcodes: Vec::new(),
                        address: AddressComponents {
                            number: number.to_owned(),
                            block_number_len: None,
                            street: Some("真上町二丁目".to_owned()),
                            place: None,
                            unit: None,
                            locality: Some("高槻市".to_owned()),
                            areas: Vec::new(),
                            region: (row != 3).then(|| "大阪府".to_owned()),
                            postcode: None,
                            country: None,
                        },
                        geometry: point_geometry(lon, 34.86),
                        location_precision: LocationPrecision::Point,
                        source: SourceProvenance::imported("registry", row),
                    }
                    .into(),
                    within(&[(PlaceLayer::SubRegion, osaka)]),
                )
                .expect("parcel");
        }
        writer.finish().expect("finish");

        let router = build_router(open(&pack, &dir.join("jobs"), Limits::PATIENT), None, None);
        for (query, bbox, expected) in [
            ("高槻市真上町二丁目31-57", "", None),
            (
                "大阪府高槻市真上町二丁目31-57",
                "&bbox=135.609,34.859,135.611,34.861",
                Some("registry:row:1"),
            ),
            ("大阪府高槻市真上町二丁目42-53", "", Some("registry:row:3")),
            ("京都府高槻市真上町二丁目42-53", "", None),
            (
                "京都府高槻市真上町二丁目31-57",
                "&bbox=135.609,34.859,135.611,34.861",
                None,
            ),
        ] {
            let query = serde_urlencoded::to_string([("q", query)]).expect("encode query");
            let uri = format!("/geocode?{query}&layer=address&limit=1{bbox}");
            let answer = get_ok(&router, &uri).await;
            let body = answer;
            let features = body["features"].as_array().expect("features");
            match expected {
                Some(id) => {
                    let [feature] = features.as_slice() else {
                        panic!("expected one parcel: {body}");
                    };
                    assert_eq!(feature["properties"]["id"], id);
                    assert_eq!(feature["properties"]["match"]["housenumber"], "matched");
                }
                None => assert!(features.is_empty(), "{body}"),
            }
        }
    }

    #[tokio::test]
    async fn a_geocode_result_says_how_the_query_matched_it_on_every_form() {
        let (_dir, router) = features_router("query-match");
        let matched = |answer: &serde_json::Value| {
            let properties = &answer["features"][0]["properties"];
            (properties["id"].clone(), properties.get("match").cloned())
        };
        let with = |id: &str, parts: serde_json::Value| (serde_json::json!(id), Some(parts));
        let without = |id: &str| (serde_json::json!(id), None);
        let house = |more: &[(&str, &str)]| {
            let mut parts = serde_json::json!({"housenumber": "matched", "street": "matched"});
            for (part, how) in more {
                parts[part] = serde_json::json!(how);
            }
            with("osm:node:601", parts)
        };
        let in_town = house(&[("locality", "matched")]);
        let in_postcode = house(&[("postcode", "matched")]);
        let typo = with(
            "osm:node:601",
            serde_json::json!({"housenumber": "matched", "street": "partial"}),
        );
        let town_for_it = with(
            "osm:relation:513",
            serde_json::json!({
                "housenumber": "unmatched", "street": "unmatched", "locality": "matched",
            }),
        );
        let by_fields = house(&[("locality", "matched"), ("postcode", "matched")]);
        let in_region = house(&[("region", "matched")]);
        let town_by_fields = with(
            "osm:relation:513",
            serde_json::json!({
                "housenumber": "unmatched", "street": "unmatched", "locality": "matched",
                "region": "matched",
            }),
        );
        let town = with(
            "osm:relation:513",
            serde_json::json!({"locality": "matched"}),
        );
        let cafe = without("osm:node:605");
        let queen = with(
            "osm:node:602",
            serde_json::json!({"housenumber": "matched", "street": "matched"}),
        );
        let queen_in_part = with(
            "osm:node:602",
            serde_json::json!({"housenumber": "matched", "street": "partial"}),
        );

        for (uri, expected) in [
            ("/geocode?q=10%20King%20Street%20West,%20Toronto", &in_town),
            (
                "/geocode?q=10%20King%20Street%20West%20M5H%201A1",
                &in_postcode,
            ),
            ("/geocode?q=10%20Knig%20Street%20West", &typo),
            ("/geocode?q=12%20Queen%20Street%20West", &queen),
            ("/geocode?q=99%20Nowhere%20Road,%20Toronto", &town_for_it),
            (
                "/geocode?address=10%20King%20Street%20West&locality=Toronto&postcode=M5H%201A1",
                &by_fields,
            ),
            (
                "/geocode?address=10%20King%20Street%20West&region=Ontario",
                &in_region,
            ),
            (
                "/geocode?address=99%20Nowhere%20Road&locality=Toronto&region=Ontario",
                &town_by_fields,
            ),
            ("/geocode?q=Toronto", &town),
            ("/geocode?q=12%20Queen%20Street", &queen_in_part),
            (
                "/geocode?q=10%20King%20Street%20West&country=CA",
                &house(&[("country", "matched")]),
            ),
            ("/places?q=Lantern%20Cafe,%20Toronto", &cafe),
            ("/places?ids=osm:node:605", &cafe),
            ("/autocomplete?q=10%20King%20St", &without("osm:node:601")),
        ] {
            let answer = get_ok(&router, uri).await;
            assert_eq!(&matched(&answer), expected, "{uri}");
        }
        let reply = send(
            &router,
            request("GET", "/geocode?q=99%20Nowhere%20Road,%20Toronto"),
        )
        .await;
        assert_eq!(
            reply.json()["features"][0]["properties"]["fallback"],
            serde_json::json!(true)
        );

        let body = r#"[{"q": "10 King Street West, Toronto"},
                       {"address": "10 King Street West", "locality": "Toronto",
                        "postcode": "M5H 1A1"},
                       {"q": "99 Nowhere Road, Toronto"}, {"q": "Toronto"}]"#;
        for method in ["POST", "QUERY"] {
            let reply = send(&router, batch_request(method, "/geocode", body)).await;
            assert_eq!(reply.status, StatusCode::OK, "{method}");
            let results = reply.json()["results"].clone();
            for (item, expected) in [&in_town, &by_fields, &town_for_it, &town]
                .into_iter()
                .enumerate()
            {
                assert_eq!(
                    &matched(&results[item]["response"]),
                    expected,
                    "{method} item {item}"
                );
            }
        }
        let reply = send(
            &router,
            batch_request("POST", "/places", r#"[{"q": "Lantern Cafe, Toronto"}]"#),
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(matched(&reply.json()["results"][0]["response"]), cafe);

        let rows = "{\"q\": \"10 Knig Street West\"}\n\
                    {\"address\": \"10 King Street West\", \"region\": \"Ontario\"}\n";
        let lines = job_lines(&router, "/jobs?endpoint=geocode", rows).await;
        assert_eq!(lines.len(), 2);
        assert_eq!(matched(&lines[0]["response"]), typo);
        assert_eq!(matched(&lines[1]["response"]), in_region);
    }

    #[tokio::test]
    async fn a_suggestion_carries_its_highlights_and_no_other_result_does() {
        let (_dir, router) = features_router("highlights");
        let highlights = |answer: &serde_json::Value| {
            let properties = &answer["features"][0]["properties"];
            (
                properties["label"].clone(),
                properties.get("highlights").cloned(),
            )
        };
        let range = |start: u64, end: u64| serde_json::json!({"start": start, "end": end});
        let house = serde_json::json!("10 King Street West, M5H 1A1");
        for (uri, expected) in [
            (
                "/autocomplete?q=10%20King%20St",
                (
                    house.clone(),
                    Some(serde_json::json!([range(0, 2), range(3, 7), range(8, 10)])),
                ),
            ),
            (
                "/autocomplete?q=lant",
                (
                    serde_json::json!("Lantern Cafe, Toronto"),
                    Some(serde_json::json!([range(0, 4)])),
                ),
            ),
            (
                "/autocomplete?q=lantern&layer=poi",
                (
                    serde_json::json!("Lantern Cafe, Toronto"),
                    Some(serde_json::json!([range(0, 7)])),
                ),
            ),
            (
                "/autocomplete?q=cafe&focus=-79.4,53.0",
                (
                    serde_json::json!("Lantern Cafe, Toronto"),
                    Some(serde_json::json!([range(8, 12)])),
                ),
            ),
            ("/geocode?q=10%20King%20Street%20West", (house, None)),
            (
                "/places?q=Lantern%20Cafe",
                (serde_json::json!("Lantern Cafe, Toronto"), None),
            ),
            (
                "/places?q=coffeehouse&focus=-79.4,53.0",
                (serde_json::json!("Lantern Cafe, Toronto"), None),
            ),
            (
                "/places?ids=osm:node:605",
                (serde_json::json!("Lantern Cafe, Toronto"), None),
            ),
        ] {
            let answer = get_ok(&router, uri).await;
            assert_eq!(highlights(&answer), expected, "{uri}");
        }
    }

    #[tokio::test]
    async fn places_answers_no_more_than_its_limit_when_a_kind_and_a_name_both_match() {
        let pack = TempDir::new("places-limit-pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        for record in [
            poi(1, "Unrelated", "amenity:bar", [0.001, 0.0]),
            poi(2, "Bar One", "amenity:bar", [0.02, 0.0]),
        ] {
            writer.add(&record.into(), None).expect("bar");
        }
        writer.finish().expect("finish");
        let jobs = TempDir::new("places-limit-jobs");
        let router = build_router(open(&pack, &jobs, Limits::PATIENT), None, None);

        let answer = get_ok(&router, "/places?q=bar&focus=0,0&limit=1").await;
        assert_eq!(answer["features"].as_array().map(Vec::len), Some(1));
    }

    #[tokio::test]
    async fn a_two_letter_kind_word_finds_its_kind() {
        let pack = TempDir::new("short-kind-pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        writer
            .add(
                &poi(1, "Haneda", "aeroway:aerodrome", [139.78, 35.55]).into(),
                None,
            )
            .expect("airport");
        writer.finish().expect("finish");
        let jobs = TempDir::new("short-kind-jobs");
        let router = build_router(open(&pack, &jobs, Limits::PATIENT), None, None);

        let answer = get_ok(
            &router,
            "/autocomplete?q=%E7%A9%BA%E6%B8%AF&focus=139.7,35.6",
        )
        .await;
        assert_eq!(answer["features"][0]["properties"]["name"], "Haneda");
    }

    #[tokio::test]
    async fn a_two_letter_kind_word_of_a_language_not_spoken_there_finds_no_kind() {
        let (_dir, router) = features_router("short-kind-elsewhere");

        let answer = get_ok(&router, "/autocomplete?q=ti&focus=-79.0,53.0").await;
        let names = answer["features"]
            .as_array()
            .expect("features")
            .iter()
            .map(|feature| feature["properties"]["name"].clone())
            .collect::<Vec<_>>();
        assert!(
            !names.contains(&serde_json::json!("Kistler House")),
            "{names:?}"
        );
    }

    #[tokio::test]
    async fn a_kind_word_leads_only_where_its_language_is_spoken_or_asked() {
        let (_dir, router) = features_router("kind-language");
        let first =
            |answer: &serde_json::Value| answer["features"][0]["properties"]["name"].clone();
        for (uri, expected) in [
            (
                "/autocomplete?q=market&focus=-79.0,53.0",
                "Lamplight Market",
            ),
            ("/autocomplete?q=tori&focus=-79.0,53.0", "Torino"),
            (
                "/autocomplete?q=tori&focus=-79.0,53.0&lang=fi",
                "Lamplight Market",
            ),
            (
                "/autocomplete?q=tori&focus=-79.0,53.0&lang=FI",
                "Lamplight Market",
            ),
        ] {
            let answer = get_ok(&router, uri).await;
            assert_eq!(first(&answer), expected, "{uri}");
        }
    }

    #[tokio::test]
    async fn jobs_stream_a_csv_back_with_each_rows_answer() {
        let (_jobs, router) = king_router("jobs-csv");

        let body = "ref,street,town,zip\n\
                    a,10 King Street,,M5V 1A1\n\
                    b,,,\n\
                    c,10 King Street,,V6B 1A1\n\
                    d,10 King Street,,M5V 1A1\n";
        let reply = send(
            &router,
            upload(
                "/jobs?address=street&locality=town&postcode=zip",
                "text/csv",
                body,
            ),
        )
        .await;
        assert_eq!(reply.status, StatusCode::CREATED);
        assert_eq!(reply.content_type(), "text/csv");
        let location = reply.header("location").expect("location").to_string();

        let rows = csv_rows(&reply.body);
        assert_eq!(rows.len(), 4);
        assert_eq!(
            rows.iter()
                .map(|row| row["ref"].as_str())
                .collect::<Vec<_>>(),
            ["a", "b", "c", "d"]
        );
        let get = send(
            &router,
            request(
                "GET",
                "/geocode?address=10%20King%20Street&postcode=M5V%201A1",
            ),
        )
        .await
        .json();
        let coordinates = &get["features"][0]["geometry"]["coordinates"];
        assert_eq!(rows[0]["geocode_status"], "resolved");
        assert_eq!(
            rows[0]["geocode_lon"].parse::<f64>().unwrap(),
            coordinates[0].as_f64().unwrap()
        );
        assert_eq!(rows[1]["geocode_status"], "error");
        assert!(rows[1]["geocode_reason"].starts_with("invalid_query"));
        assert_eq!(rows[2]["geocode_status"], "unresolved", "{:?}", rows[2]);
        assert_eq!(rows[3]["geocode_lon"], rows[0]["geocode_lon"]);

        let status = send(&router, request("GET", &location)).await.json();
        assert_eq!(status["status"], "completed");
        assert_eq!(status["endpoint"], "geocode");
        assert_eq!(
            status["summary"],
            serde_json::json!({"total": 4, "succeeded": 3, "failed": 1})
        );
        assert!(status["expires_at"].is_u64());
        let again = send(&router, request("GET", &format!("{location}/results"))).await;
        assert_eq!(again.body, reply.body);
    }

    #[tokio::test]
    async fn jobs_answer_jsonl_rows_as_their_get() {
        let (_jobs, router) = king_router("jobs-jsonl");

        let body = "{\"id\": \"p\", \"lon\": -79.0, \"lat\": 43.0}\n\
                    \n\
                    {\"lon\": 999, \"lat\": 0}\n\
                    not json\n";
        let reply = send(
            &router,
            upload("/jobs?endpoint=reverse", "application/jsonl", body),
        )
        .await;
        assert_eq!(reply.status, StatusCode::CREATED);
        assert_eq!(reply.content_type(), "application/jsonl");
        let mut lines = std::str::from_utf8(&reply.body)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>();
        lines.sort_by_key(|line| line["row"].as_u64());
        assert_eq!(lines.len(), 3);

        let get = send(&router, request("GET", "/reverse?lon=-79&lat=43"))
            .await
            .json();
        assert_eq!(lines[0]["id"], "p");
        assert_eq!(lines[0]["status"], 200);
        assert_eq!(lines[0]["response"], get);
        assert_eq!(lines[1]["status"], 400);
        assert_eq!(lines[1]["error"]["error_code"], "invalid_coordinate");
        assert_eq!(lines[2]["error"]["error_code"], "malformed_body");
    }

    #[tokio::test]
    async fn jobs_answer_at_once_when_asked() {
        let (_jobs, router) = king_router("jobs-async");

        let mut request_ = upload("/jobs", "text/csv", "Address,City\n10 King Street,\n");
        request_
            .headers_mut()
            .insert("prefer", header::HeaderValue::from_static("respond-async"));
        let reply = send(&router, request_).await;
        assert_eq!(reply.status, StatusCode::ACCEPTED);
        let id = reply.json()["id"].as_str().expect("id").to_string();
        assert_eq!(
            reply.header("location"),
            Some(format!("/jobs/{id}").as_str())
        );

        let results = send(&router, request("GET", &format!("/jobs/{id}/results"))).await;
        let rows = csv_rows(&results.body);
        assert_eq!(rows[0]["geocode_status"], "resolved");
        let status = send(&router, request("GET", &format!("/jobs/{id}"))).await;
        assert_eq!(status.json()["status"], "completed");

        let deleted = send(&router, request("DELETE", &format!("/jobs/{id}"))).await;
        assert_eq!(deleted.status, StatusCode::NO_CONTENT);
        let gone = send(&router, request("GET", &format!("/jobs/{id}"))).await;
        assert_eq!(gone.status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn jobs_refuse_what_they_cannot_read() {
        let (_jobs, router) = king_router("jobs-refused");
        let code = |reply: &Reply| reply.json()["error_code"].as_str().map(str::to_string);

        let reply = send(&router, upload("/jobs", "application/json", "[]")).await;
        assert_eq!(reply.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);

        let reply = send(&router, upload("/jobs", "text/csv", "foo,bar\n1,2\n")).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        assert!(
            reply.json()["detail"]
                .as_str()
                .unwrap()
                .contains("foo, bar")
        );

        let reply = send(
            &router,
            upload("/jobs?address=street", "text/csv", "foo,bar\n1,2\n"),
        )
        .await;
        assert_eq!(code(&reply).as_deref(), Some("malformed_parameter"));
        assert_eq!(reply.json()["invalid_params"][0]["name"], "street");

        let reply = send(&router, upload("/jobs", "application/jsonl", "{}\n")).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);

        let reply = send(
            &router,
            upload("/jobs?endpoint=search", "application/jsonl", "{}\n"),
        )
        .await;
        assert_eq!(reply.json()["invalid_params"][0]["name"], "endpoint");

        for (method, uri) in [
            ("GET", "/jobs/nope"),
            ("GET", "/jobs/nope/results"),
            ("POST", "/jobs/nope/cancel"),
            ("DELETE", "/jobs/nope"),
        ] {
            let reply = send(&router, request(method, uri)).await;
            assert_eq!(reply.status, StatusCode::NOT_FOUND, "{method} {uri}");
        }
        for (method, uri, allow) in [
            ("GET", "/jobs", "POST"),
            ("PUT", "/jobs/nope", "DELETE, GET"),
            ("POST", "/jobs/nope/results", "GET"),
        ] {
            let reply = send(&router, request(method, uri)).await;
            assert_eq!(
                reply.status,
                StatusCode::METHOD_NOT_ALLOWED,
                "{method} {uri}"
            );
            assert_eq!(reply.header("allow"), Some(allow));
        }
    }

    #[tokio::test]
    async fn jobs_outlive_a_restart() {
        let (jobs, router) = king_router("jobs-restart");
        let reply = send(
            &router,
            upload("/jobs", "text/csv", "street\n10 King Street\n"),
        )
        .await;
        let location = reply.header("location").expect("location").to_string();
        std::fs::write(
            jobs.join("interrupted.json"),
            serde_json::json!({
                "id": "interrupted",
                "endpoint": "geocode",
                "status": "running",
                "input_format": "csv",
                "output_format": "csv",
                "summary": {"total": 0, "succeeded": 0, "failed": 0},
                "created_at": 0,
                "results_url": "/jobs/interrupted/results",
            })
            .to_string(),
        )
        .expect("write a running job");

        let router = build_router(king_state(&jobs, Limits::PATIENT), None, None);
        let status = send(&router, request("GET", &location)).await.json();
        assert_eq!(status["status"], "completed");
        let results = send(&router, request("GET", &format!("{location}/results"))).await;
        assert_eq!(results.body, reply.body);
        let interrupted = send(&router, request("GET", "/jobs/interrupted"))
            .await
            .json();
        assert_eq!(interrupted["status"], "failed");
        assert!(interrupted["error"].as_str().unwrap().contains("restarted"));
    }

    #[tokio::test]
    async fn a_job_file_an_earlier_version_wrote_reads_back_byte_for_byte() {
        let jobs = TempDir::new("jobs-earlier-files");
        let expires_at = crate::http::jobs::unix_now() + 3600;
        let files = [
            (
                "done",
                format!(
                    r#"{{"id":"done","endpoint":"geocode","status":"completed","input_format":"csv","output_format":"csv","summary":{{"total":2,"succeeded":1,"failed":1}},"created_at":10,"completed_at":20,"expires_at":{expires_at},"results_url":"/jobs/done/results"}}"#
                ),
            ),
            (
                "stopped",
                format!(
                    r#"{{"id":"stopped","endpoint":"reverse","status":"cancelled","input_format":"jsonl","output_format":"jsonl","summary":{{"total":1,"succeeded":1,"failed":0}},"created_at":10,"completed_at":20,"expires_at":{expires_at},"results_url":"/jobs/stopped/results"}}"#
                ),
            ),
            (
                "broken",
                format!(
                    r#"{{"id":"broken","endpoint":"geocode","status":"failed","input_format":"csv","output_format":"jsonl","summary":{{"total":0,"succeeded":0,"failed":0}},"created_at":10,"completed_at":20,"expires_at":{expires_at},"results_url":"/jobs/broken/results","error":"the CSV could not be read: bad row"}}"#
                ),
            ),
        ];
        for (id, file) in &files {
            std::fs::write(jobs.join(format!("{id}.json")), file).expect("write a job file");
        }

        let router = build_router(king_state(&jobs, Limits::PATIENT), None, None);
        for (id, file) in &files {
            let reply = send(&router, request("GET", &format!("/jobs/{id}"))).await;
            assert_eq!(reply.status, StatusCode::OK, "{id}");
            assert_eq!(reply.text(), *file, "{id}");
        }
    }

    #[tokio::test]
    async fn a_job_file_that_contradicts_itself_is_dropped() {
        let jobs = TempDir::new("jobs-contradicting-files");
        let files = [
            (
                "running-with-error",
                r#"{"id":"running-with-error","endpoint":"geocode","status":"running","input_format":"csv","output_format":"csv","summary":{"total":0,"succeeded":0,"failed":0},"created_at":10,"results_url":"/jobs/running-with-error/results","error":"why"}"#,
            ),
            (
                "failed-without-error",
                r#"{"id":"failed-without-error","endpoint":"geocode","status":"failed","input_format":"csv","output_format":"csv","summary":{"total":0,"succeeded":0,"failed":0},"created_at":10,"completed_at":20,"expires_at":9999999999,"results_url":"/jobs/failed-without-error/results"}"#,
            ),
            (
                "completed-without-expiry",
                r#"{"id":"completed-without-expiry","endpoint":"geocode","status":"completed","input_format":"csv","output_format":"csv","summary":{"total":0,"succeeded":0,"failed":0},"created_at":10,"results_url":"/jobs/completed-without-expiry/results"}"#,
            ),
        ];
        for (id, file) in files {
            std::fs::write(jobs.join(format!("{id}.json")), file).expect("write a job file");
        }

        let router = build_router(king_state(&jobs, Limits::PATIENT), None, None);
        for (id, _) in files {
            let reply = send(&router, request("GET", &format!("/jobs/{id}"))).await;
            assert_eq!(reply.status, StatusCode::NOT_FOUND, "{id}");
            assert!(!jobs.join(format!("{id}.json")).exists(), "{id}");
        }
    }

    #[tokio::test]
    async fn an_empty_batch_answers_no_results() {
        let (_jobs, router) = king_router("empty-batch");
        for route in ["/geocode", "/places", "/reverse"] {
            let reply = send(&router, batch_request("POST", route, "[]")).await;
            assert_eq!(reply.status, StatusCode::OK, "{route}");
            assert_eq!(
                reply.json(),
                serde_json::json!({
                    "results": [],
                    "summary": {"total": 0, "succeeded": 0, "failed": 0},
                }),
                "{route}"
            );
        }
    }

    #[tokio::test]
    async fn a_reverse_with_an_empty_point_is_refused() {
        let (_jobs, router) = king_router("empty-point");
        let reply = send(&router, request("GET", "/reverse?lon=&lat=")).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        assert_eq!(reply.content_type(), openapi::PROBLEM_JSON);
    }

    #[tokio::test]
    async fn an_empty_job_upload_has_no_header_row_or_no_rows() {
        let (_jobs, router) = king_router("empty-job");
        let reply = send(&router, upload("/jobs", "text/csv", "")).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        assert_eq!(reply.content_type(), openapi::PROBLEM_JSON);

        let reply = send(
            &router,
            upload("/jobs?endpoint=geocode", "application/jsonl", ""),
        )
        .await;
        assert_eq!(reply.status, StatusCode::CREATED);
        assert_eq!(reply.text(), "");
        let location = reply.header("location").expect("location").to_string();
        let status = send(&router, request("GET", &location)).await.json();
        assert_eq!(status["status"], "completed");
        assert_eq!(
            status["summary"],
            serde_json::json!({"total": 0, "succeeded": 0, "failed": 0})
        );
    }

    #[tokio::test]
    async fn batch_answers_each_item_alone() {
        let (_jobs, router) = king_router("batch-items");

        let reply = send(
            &router,
            batch_request(
                "POST",
                "/geocode?postcode=M5V%201A1",
                r#"[
                    {"id": "row-1", "address": "10 King Street"},
                    {"id": "row-2", "address": ""},
                    {"address": "10 King Street", "postcode": "V6B 1A1"},
                    {"id": 7, "address": "10 King Street"},
                    {"id": "row-5", "address": "10 King Street", "limit": 999},
                    {"id": "row-6", "address": ["10 King Street"]},
                    {"id": "row-7", "address": "10 King Street", "postcode": null}
                ]"#,
            ),
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(reply.content_type(), "application/json");
        let body = reply.json();
        let results = body["results"].as_array().expect("results");
        assert_eq!(results.len(), 7);

        assert_eq!(results[0]["id"], "row-1");
        assert_eq!(results[0]["status"], 200);
        assert_eq!(
            results[0]["response"]["features"]
                .as_array()
                .expect("features")
                .len(),
            1
        );
        assert!(results[0].get("error").is_none());
        assert!(
            results[0]["response"]["features"][0]["properties"]
                .get("confidence")
                .is_none(),
            "a Pack never calibrated rates no answer"
        );

        assert_eq!(results[1]["id"], "row-2");
        assert_eq!(results[1]["status"], 400);
        assert_eq!(results[1]["error"]["error_code"], "invalid_query");
        assert_eq!(
            results[1]["error"]["request_id"].as_str(),
            reply.header("x-request-id")
        );
        assert!(results[1].get("response").is_none());

        assert!(results[2].get("id").is_none());
        assert_eq!(results[2]["status"], 200);
        assert_eq!(results[2]["response"]["features"], serde_json::json!([]));

        assert!(results[3].get("id").is_none());
        assert_eq!(results[3]["status"], 400);
        assert_eq!(results[3]["error"]["invalid_params"][0]["name"], "id");

        assert_eq!(results[4]["error"]["error_code"], "limit_too_large");
        assert_eq!(results[5]["error"]["invalid_params"][0]["name"], "address");

        assert_eq!(results[6]["status"], 200);
        assert_eq!(
            results[6]["response"]["features"]
                .as_array()
                .expect("features")
                .len(),
            1
        );

        assert_eq!(
            body["summary"],
            serde_json::json!({"total": 7, "succeeded": 3, "failed": 4})
        );
    }

    #[tokio::test]
    async fn batch_item_with_a_repeated_field_fails_as_get_does() {
        let (_jobs, router) = king_router("batch-repeated");

        let get = send(
            &router,
            request("GET", "/geocode?address=10%20King%20Street&address=x"),
        )
        .await;
        let batch = send(
            &router,
            batch_request(
                "POST",
                "/geocode",
                r#"[{"address": "10 King Street", "address": "x"}]"#,
            ),
        )
        .await;
        assert_eq!(get.status, StatusCode::BAD_REQUEST);
        assert_eq!(get.json()["error_code"], "malformed_parameter");
        let result = &batch.json()["results"][0];
        assert_eq!(result["status"], get.status.as_u16());
        assert_eq!(result["error"]["error_code"], get.json()["error_code"]);
    }

    #[tokio::test]
    async fn batch_is_refused_when_every_slot_is_taken() {
        let jobs = TempDir::new("batch-busy");
        let state = king_state(&jobs, Limits::PATIENT);
        let slots = Arc::clone(state.batch_slots());
        let taken = Arc::clone(&slots)
            .try_acquire_many_owned(slots.available_permits() as u32)
            .expect("take every slot");
        let router = build_router(state, None, None);

        let body = r#"[{"address": "10 King Street"}]"#;
        let reply = send(&router, batch_request("POST", "/geocode", body)).await;
        assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(reply.json()["error_code"], "busy");
        assert_eq!(reply.header("retry-after"), Some("1"));

        let single = send(
            &router,
            request("GET", "/geocode?address=10%20King%20Street"),
        )
        .await;
        assert_eq!(single.status, StatusCode::OK);

        drop(taken);
        let reply = send(&router, batch_request("POST", "/geocode", body)).await;
        assert_eq!(reply.status, StatusCode::OK);
    }

    #[tokio::test]
    async fn batch_rejects_a_bad_request_whole() {
        let jobs = TempDir::new("batch-request-errors");
        let limits =
            limits_with(|limits| limits.max_batch_items = NonZeroUsize::new(3).expect("3"));
        let router = build_router(king_state(&jobs, limits), None, None);
        let error = |reply: &Reply| reply.json()["error_code"].as_str().map(str::to_string);

        for body in [r#"{"q": "King"}"#, "[1, 2]", "[{}, \"q\"]", "not json", ""] {
            let reply = send(&router, batch_request("POST", "/geocode", body)).await;
            assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(reply.content_type(), "application/problem+json");
            assert_eq!(error(&reply).as_deref(), Some("malformed_body"), "{body}");
        }

        let too_many = format!(
            "[{}]",
            vec![r#"{"address": "King"}"#; limits.max_batch_items() + 1].join(",")
        );
        let reply = send(&router, batch_request("POST", "/geocode", too_many)).await;
        assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(error(&reply).as_deref(), Some("too_many_items"));

        let full = format!(
            "[{}]",
            vec![r#"{"address": "King"}"#; limits.max_batch_items()].join(",")
        );
        let reply = send(&router, batch_request("POST", "/geocode", full)).await;
        assert_eq!(reply.status, StatusCode::OK);

        let mut declared = batch_request("POST", "/geocode", "[]");
        declared.headers_mut().insert(
            header::CONTENT_LENGTH,
            header::HeaderValue::from(limits.max_batch_body_bytes() + 1),
        );
        let reply = send(&router, declared).await;
        assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(error(&reply).as_deref(), Some("body_too_large"));

        let oversized = " ".repeat(limits.max_batch_body_bytes() + 1);
        for method in ["POST", "QUERY"] {
            let request = batch_request(method, "/geocode", oversized.clone());
            let reply = send(&router, request).await;
            assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE, "{method}");
            assert_eq!(error(&reply).as_deref(), Some("body_too_large"));
        }

        for content_type in [None, Some("text/plain"), Some("application/jsonx")] {
            let mut request = batch_request("POST", "/geocode", "[]");
            match content_type {
                Some(value) => request.headers_mut().insert(
                    header::CONTENT_TYPE,
                    header::HeaderValue::from_static(value),
                ),
                None => request.headers_mut().remove(header::CONTENT_TYPE),
            };
            let reply = send(&router, request).await;
            assert_eq!(
                reply.status,
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "{content_type:?}"
            );
            assert_eq!(error(&reply).as_deref(), Some("unsupported_media_type"));
        }

        let mut charset = batch_request("POST", "/geocode", "[]");
        charset.headers_mut().insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("Application/JSON; charset=utf-8"),
        );
        let reply = send(&router, charset).await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(
            reply.json()["summary"],
            serde_json::json!({"total": 0, "succeeded": 0, "failed": 0})
        );
    }

    #[tokio::test]
    async fn batchable_routes_take_query_and_post() {
        let (_jobs, router) = king_router("batch-methods");

        let body = r#"[{"lon": -79.0, "lat": 43.0}, {"lon": 999, "lat": 0}]"#;
        let tagged = |method| {
            let mut request = batch_request(method, "/reverse", body);
            request
                .headers_mut()
                .insert("x-request-id", header::HeaderValue::from_static("same"));
            request
        };
        let query = send(&router, tagged("QUERY")).await;
        let post = send(&router, tagged("POST")).await;
        assert_eq!(query.status, StatusCode::OK);
        assert_eq!(query.json()["results"][0]["status"], 200);
        assert_eq!(query.json()["results"][1]["status"], 400);
        assert_eq!(query.body, post.body);

        for route in [
            "/geocode?address=10%20King%20Street",
            "/places?ids=osm:node:1",
            "/reverse?lon=0&lat=0",
        ] {
            let reply = send(&router, request("GET", route)).await;
            assert_eq!(reply.status, StatusCode::OK, "{route}");
            assert_eq!(reply.header("allow"), Some(batch::METHODS));
            assert_eq!(reply.header("accept-query"), Some("application/json"));
        }
        let reply = send(&router, request("GET", "/geocode?address=")).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        assert_eq!(reply.header("accept-query"), Some("application/json"));
        assert!(reply.json()["request_id"].is_string());

        for route in ["/geocode", "/places", "/reverse"] {
            for method in ["HEAD", "PUT", "DELETE", "PATCH", "OPTIONS"] {
                let reply = send(&router, request(method, route)).await;
                assert_eq!(
                    reply.status,
                    StatusCode::METHOD_NOT_ALLOWED,
                    "{method} {route}"
                );
                assert_eq!(
                    reply.header("allow"),
                    Some(batch::METHODS),
                    "{method} {route}"
                );
            }
        }
        let reply = send(&router, request("QUERY", "/autocomplete")).await;
        assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(reply.header("allow"), Some("GET"));
        assert!(reply.header("accept-query").is_none());
    }

    #[derive(Debug, Deserialize)]
    struct PanicParams {
        q: String,
    }

    fn panic_on_boom(state: &AppState, query: String) -> Result<ForwardCollection> {
        assert_ne!(query, "boom", "label {} out of range", 7);
        api::forward_collection(&state.pack, query, Vec::new())
    }

    #[tokio::test]
    async fn batch_item_panic_fails_only_that_item() {
        let jobs = TempDir::new("batch-panic");
        let log = ErrorLog::capture();
        let mut state = king_state(&jobs, Limits::PATIENT);
        state.error_log = log.clone();
        let router = Router::new()
            .route(
                "/boom",
                axum::routing::post(
                    |State(state): State<AppState>, request: Request<Body>| async move {
                        let lookup = Lookup {
                            route: "/boom",
                            prepare: |_: &AppState, params: PanicParams| Ok(params.q),
                            place: |_: &String| (),
                            answer: panic_on_boom,
                        };
                        batch::run(state, lookup, request).await
                    },
                ),
            )
            .layer(middleware::from_fn_with_state(
                log.clone(),
                request_id::propagate,
            ))
            .with_state(state);

        let mut tagged = batch_request(
            "POST",
            "/boom",
            r#"[{"q": "fine"}, {"id": "x", "q": "boom"}, {"q": "fine"}]"#,
        );
        tagged
            .headers_mut()
            .insert("cf-ray", header::HeaderValue::from_static("ray-batch"));
        let reply = send(&router, tagged).await;
        assert_eq!(reply.status, StatusCode::OK);
        let body = reply.json();
        assert_eq!(result_statuses(&body), [200, 500, 200]);
        let error = &body["results"][1]["error"];
        assert_eq!(body["results"][1]["id"], "x");
        assert_eq!(error["error_code"], "internal_error");
        assert_eq!(error["request_id"], "ray-batch");
        assert!(error.get("detail").is_none());
        assert!(!body.to_string().contains("out of range"));

        let lines = log_lines(&log);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0]["request_id"], "ray-batch");
        assert_eq!(lines[0]["route"], "/boom");
        assert_eq!(lines[0]["item"], 1);
        assert!(
            lines[0]["cause"]
                .as_str()
                .expect("cause")
                .contains("label 7 out of range")
        );
    }

    #[test]
    fn parses_the_country_filter() {
        let parse = |value: Option<&str>| {
            let param = serde_json::from_value::<Param>(serde_json::json!(value)).expect("param");
            parse_countries(&param).map_err(|_| ())
        };

        assert_eq!(parse(None), Ok(Vec::new()));
        assert_eq!(parse(Some("")), Ok(Vec::new()));
        assert_eq!(parse(Some("  ")), Ok(Vec::new()));

        assert_eq!(parse(Some("nz")), Ok(vec!["NZ".to_string()]));
        assert_eq!(
            parse(Some(" nz , AU ")),
            Ok(vec!["NZ".to_string(), "AU".to_string()])
        );
        assert_eq!(parse(Some("nz,NZ")), Ok(vec!["NZ".to_string()]));
        assert_eq!(parse(Some("NZ,,AU")).map(|v| v.len()), Ok(2));

        for bad in ["Canada", "C", "CAN", "1A", "C-A"] {
            assert!(parse(Some(bad)).is_err(), "{bad:?} should be rejected");
        }
    }

    #[tokio::test]
    async fn a_lookup_past_its_timeout_stops_with_a_503() {
        let jobs = TempDir::new("lookup-timeout");
        let limits = limits_with(|limits| limits.lookup_timeout_ms = NonZeroU64::MIN);
        let router = Router::new()
            .route(
                "/slow",
                axum::routing::get(|State(state): State<AppState>| async move {
                    state
                        .lookups
                        .run(Class::Standard, || -> Result<&'static str> {
                            std::thread::sleep(Duration::from_millis(20));
                            stop::check()?;
                            Ok("answered")
                        })
                        .await
                }),
            )
            .with_state(king_state(&jobs, limits));

        let reply = send(&router, request("GET", "/slow")).await;
        assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(reply.content_type(), "application/problem+json");
        assert_eq!(reply.json()["error_code"], "timeout");
        assert_eq!(
            reply.json()["detail"],
            "the lookup took longer than the server allows, 1 ms"
        );
        assert!(reply.header("retry-after").is_none());
    }

    #[tokio::test]
    async fn a_panicking_lookup_answers_an_internal_error_and_the_pool_serves_on() {
        let jobs = TempDir::new("lookup-panic");
        let state = king_state(&jobs, Limits::PATIENT);
        let problem = state
            .lookups
            .run(Class::Standard, || -> Result<()> {
                panic!("label {} out of range", 7)
            })
            .await
            .expect_err("the lookup panicked");
        assert_eq!(problem.status(), 500);
        assert_eq!(
            problem.error_code(),
            crate::http::problem::ErrorCode::InternalError
        );
        assert_eq!(
            problem.cause().map(ToString::to_string).as_deref(),
            Some("blocking task panicked: label 7 out of range")
        );
        for at in 0..2 * Resources::probe().usable_cpus {
            assert_eq!(
                state
                    .lookups
                    .run(Class::Interactive, move || Ok(at))
                    .await
                    .ok(),
                Some(at)
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn every_lookup_route_answers_busy_while_the_workers_stay_taken() {
        let jobs = TempDir::new("lookup-busy");
        let limits = Limits {
            queue_caps: crate::http::admission::QueueCaps {
                interactive_ms: 1000,
                standard_ms: 1000,
            },
            ..Limits::DEFAULT
        };
        let state = king_state(&jobs, limits);
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let gate = Arc::new(std::sync::Mutex::new(gate));
        let (started, mut start) = tokio::sync::mpsc::unbounded_channel();
        let workers = Resources::probe().usable_cpus;
        let held = (0..workers)
            .map(|_| {
                let state = state.clone();
                let gate = Arc::clone(&gate);
                let started = started.clone();
                tokio::spawn(async move {
                    state
                        .lookups
                        .run(Class::Standard, move || {
                            let _ = started.send(());
                            let _ = gate.lock().expect("gate").recv();
                            Ok(())
                        })
                        .await
                })
            })
            .collect::<Vec<_>>();
        drop(started);
        for _ in 0..workers {
            tokio::time::timeout(Duration::from_secs(10), start.recv())
                .await
                .expect("the workers took the held lookups in time")
                .expect("a worker took a held lookup");
        }
        let router = build_router(state, None, None);

        for route in [
            "/geocode?q=10%20King%20Street",
            "/geocode?address=10%20King%20Street",
            "/places?q=King",
            "/autocomplete?q=10%20King",
            "/reverse?lon=-79&lat=43",
        ] {
            let reply = send(&router, request("GET", route)).await;
            assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE, "{route}");
            assert_eq!(reply.json()["error_code"], "busy", "{route}");
            assert_eq!(reply.header("retry-after"), Some("1"), "{route}");
        }

        for _ in 0..workers {
            release.send(()).expect("release");
        }
        for lookup in held {
            assert!(lookup.await.expect("joined").is_ok());
        }
        let reply = send(
            &router,
            request("GET", "/geocode?address=10%20King%20Street"),
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK);
    }

    fn slow_when_asked(state: &AppState, query: String) -> Result<ForwardCollection> {
        if query == "slow" {
            std::thread::sleep(Duration::from_millis(20));
            stop::check()?;
        }
        api::forward_collection(&state.pack, query, Vec::new())
    }

    #[tokio::test]
    async fn a_batch_item_past_its_timeout_fails_alone() {
        let jobs = TempDir::new("batch-timeout");
        let limits =
            limits_with(|limits| limits.lookup_timeout_ms = NonZeroU64::new(5).expect("5"));
        let router = Router::new()
            .route(
                "/slow",
                axum::routing::post(
                    |State(state): State<AppState>, request: Request<Body>| async move {
                        let lookup = Lookup {
                            route: "/slow",
                            prepare: |_: &AppState, params: PanicParams| Ok(params.q),
                            place: |_: &String| (),
                            answer: slow_when_asked,
                        };
                        batch::run(state, lookup, request).await
                    },
                ),
            )
            .with_state(king_state(&jobs, limits));

        let body = r#"[{"q": "fast"}, {"q": "slow"}, {"q": "fast"}]"#;
        let reply = send(&router, batch_request("POST", "/slow", body)).await;
        assert_eq!(reply.status, StatusCode::OK);
        let body = reply.json();
        assert_eq!(result_statuses(&body), [200, 503, 200]);
        assert_eq!(body["results"][1]["error"]["error_code"], "timeout");
        assert_eq!(body["summary"]["failed"], 1);
    }

    #[tokio::test]
    async fn a_job_stops_reading_at_the_row_cap() {
        let jobs = TempDir::new("jobs-row-cap");
        let limits = limits_with(|limits| limits.max_job_rows = NonZeroUsize::new(2).expect("2"));
        let router = build_router(king_state(&jobs, limits), None, None);

        let rows = "street\n10 King Street\n12 King Street\n14 King Street\n";
        let reply = send(&router, upload("/jobs", "text/csv", rows)).await;
        assert_eq!(reply.status, StatusCode::CREATED);
        assert_eq!(csv_rows(&reply.body).len(), 2);
        let location = reply.header("location").expect("location").to_string();
        let status = send(&router, request("GET", &location)).await.json();
        assert_eq!(status["status"], "failed");
        assert_eq!(status["summary"]["total"], 2);
        assert_eq!(
            status["error"],
            "a job holds at most 2 rows; the rest were not read"
        );
    }

    #[tokio::test]
    async fn a_job_upload_over_the_limit_is_refused() {
        let jobs = TempDir::new("jobs-upload-cap");
        let limits = limits_with(|limits| limits.max_job_upload_mib = Some(NonZeroU64::MIN));
        let router = build_router(king_state(&jobs, limits), None, None);

        let mut declared = upload("/jobs", "text/csv", "street\n10 King Street\n");
        declared.headers_mut().insert(
            header::CONTENT_LENGTH,
            header::HeaderValue::from((1u64 << 20) + 1),
        );
        let reply = send(&router, declared).await;
        assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(reply.json()["error_code"], "body_too_large");
    }

    #[tokio::test]
    async fn a_full_job_store_refuses_new_jobs() {
        let jobs = TempDir::new("jobs-store-full");
        std::fs::File::create(jobs.join("kept.results"))
            .expect("results")
            .set_len(1 << 30)
            .expect("length");
        std::fs::write(
            jobs.join("kept.json"),
            serde_json::json!({
                "id": "kept",
                "endpoint": "geocode",
                "status": "completed",
                "input_format": "csv",
                "output_format": "csv",
                "summary": {"total": 0, "succeeded": 0, "failed": 0},
                "created_at": 0,
                "completed_at": 0,
                "expires_at": crate::http::jobs::unix_now() + 3600,
                "results_url": "/jobs/kept/results",
            })
            .to_string(),
        )
        .expect("write a kept job");
        let limits = limits_with(|limits| limits.max_job_store_gib = NonZeroU64::MIN);
        let router = build_router(king_state(&jobs, limits), None, None);

        let reply = send(
            &router,
            upload("/jobs", "text/csv", "street\n10 King Street\n"),
        )
        .await;
        assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(reply.json()["error_code"], "busy");
        assert_eq!(reply.header("retry-after"), Some("60"));
        let kept = send(&router, request("GET", "/jobs/kept")).await;
        assert_eq!(kept.status, StatusCode::OK);
    }

    #[tokio::test]
    async fn the_served_spec_states_the_servers_limits() {
        let jobs = TempDir::new("spec-limits");
        let limits =
            limits_with(|limits| limits.max_batch_items = NonZeroUsize::new(7).expect("7"));
        let router = build_router(king_state(&jobs, limits), None, None);

        let spec = send(&router, request("GET", "/openapi.json")).await.json();
        for path in ["/geocode", "/reverse"] {
            assert_eq!(
                spec["paths"][path]["post"]["requestBody"]["content"]["application/json"]["schema"]
                    ["maxItems"],
                7,
                "{path}"
            );
        }
    }

    fn raw_get(addr: SocketAddr, path: &str) -> std::io::Result<(u16, String)> {
        use std::io::{Read, Write};
        let mut stream = std::net::TcpStream::connect(addr)?;
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n"
        )?;
        let mut reply = String::new();
        stream.read_to_string(&mut reply)?;
        let status = reply
            .split_whitespace()
            .nth(1)
            .and_then(|status| status.parse().ok())
            .ok_or_else(|| std::io::Error::other(format!("no status in {reply:?}")))?;
        let body = reply.split("\r\n\r\n").nth(1).unwrap_or_default();
        Ok((status, body.to_string()))
    }

    fn drain_app(state: AppState, started: Arc<tokio::sync::Notify>) -> Router {
        use axum::routing::get;
        let on_slow = Arc::clone(&started);
        Router::new()
            .route(
                "/slow",
                get(move || async move {
                    on_slow.notify_one();
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    "done"
                }),
            )
            .route(
                "/hang",
                get(move || async move {
                    started.notify_one();
                    std::future::pending::<&str>().await
                }),
            )
            .with_state(state)
    }

    async fn serve_until_stopped(
        app: Router,
        state: AppState,
        budget: Duration,
    ) -> (
        std::net::SocketAddr,
        tokio::sync::oneshot::Sender<()>,
        task::JoinHandle<Result<()>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("address");
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let stop_signal = async move {
            stopped
                .await
                .expect("the test sends stop before it drops the sender");
        };
        let server = tokio::spawn(run(listener, app, state, stop_signal, budget));
        (addr, stop, server)
    }

    #[tokio::test]
    async fn shutdown_lets_an_in_flight_request_finish() {
        let jobs = TempDir::new("shutdown-drain");
        let state = king_state(&jobs, Limits::PATIENT);
        let started = Arc::new(tokio::sync::Notify::new());
        let app = drain_app(state.clone(), Arc::clone(&started));
        let (addr, stop, server) = serve_until_stopped(app, state, Duration::from_secs(10)).await;

        let client = task::spawn_blocking(move || raw_get(addr, "/slow"));
        started.notified().await;
        stop.send(()).expect("stop");
        let mut refused = false;
        for _ in 0..200 {
            if std::net::TcpStream::connect(addr).is_err() {
                refused = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(refused, "the listener is still accepting");

        let (status, body) = client.await.expect("client").expect("reply");
        assert_eq!((status, body.as_str()), (200, "done"));
        server.await.expect("server").expect("clean stop");
    }

    #[tokio::test]
    async fn shutdown_gives_up_on_a_stuck_request_after_its_timeout() {
        use std::io::Write;
        let jobs = TempDir::new("shutdown-timeout");
        let state = king_state(&jobs, Limits::PATIENT);
        let started = Arc::new(tokio::sync::Notify::new());
        let app = drain_app(state.clone(), Arc::clone(&started));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("address");
        let server = tokio::spawn(run(
            listener,
            app,
            state,
            async move {
                started.notified().await;
            },
            Duration::from_millis(300),
        ));
        let mut stuck = std::net::TcpStream::connect(addr).expect("connect");
        write!(stuck, "GET /hang HTTP/1.1\r\nHost: test\r\n\r\n").expect("send");

        let began = std::time::Instant::now();
        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("shutdown is bounded")
            .expect("server")
            .expect("clean stop");
        assert!(began.elapsed() >= Duration::from_millis(300));
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum JobEvent {
        Row,
        Cancel,
        Break,
        Stall,
        End,
    }

    impl JobEvent {
        fn ends_the_upload(self) -> bool {
            matches!(self, Self::Break | Self::Stall | Self::End)
        }
    }

    #[tokio::test(start_paused = true)]
    async fn after_any_order_of_job_events_a_restart_finds_no_job_running_and_no_cancel_failed() {
        use JobEvent::{Break, Cancel, End, Row, Stall};
        const EVENTS: [JobEvent; 5] = [Row, Cancel, Break, Stall, End];
        let mut orders = vec![Vec::new()];
        let mut last = vec![Vec::new()];
        for _ in 0..4 {
            last = last
                .iter()
                .flat_map(|order: &Vec<JobEvent>| {
                    EVENTS
                        .into_iter()
                        .filter(|event| {
                            !event.ends_the_upload()
                                || !order.iter().any(|seen| seen.ends_the_upload())
                        })
                        .map(|event| [order.as_slice(), &[event]].concat())
                })
                .collect();
            orders.extend(last.iter().cloned());
        }

        let retention = Limits::PATIENT.job_retention();
        let unused = TempDir::new("job-orders-unused");
        let opened = king_state(&unused, Limits::PATIENT);
        for order in orders {
            let jobs = TempDir::new("job-orders");
            let mut state = opened.clone();
            state.jobs = Arc::new(JobStore::open(jobs.to_path_buf(), retention).expect("jobs"));
            state.stopping = CancellationToken::new();
            let (sender, mut received) =
                tokio::sync::mpsc::unbounded_channel::<std::io::Result<axum::body::Bytes>>();
            let (idle_at, mut idle) = tokio::sync::watch::channel(None);
            let mut received_chunks = 0;
            let body = Body::from_stream(futures_util::stream::poll_fn(move |cx| {
                let next = received.poll_recv(cx);
                match &next {
                    std::task::Poll::Pending => {
                        idle_at.send_replace(Some(received_chunks));
                    }
                    std::task::Poll::Ready(Some(_)) => received_chunks += 1,
                    std::task::Poll::Ready(None) => {}
                }
                next
            }));
            let job = jobs::submit(
                &state,
                uuid::Uuid::new_v4(),
                jobs::Endpoint::Geocode,
                body,
                None,
            )
            .await
            .expect("submit");
            let id = job.snapshot().id;
            let mut upload = Some(sender);
            let mut cancelled_while_open = false;
            let mut sent_chunks = 0;
            for event in &order {
                match event {
                    Row => {
                        if let Some(upload) = &upload {
                            let answered = job.snapshot().summary.total + jobs::WINDOW_ROWS;
                            let rows = "{}\n".repeat(jobs::WINDOW_ROWS);
                            if upload.send(Ok(rows.into())).is_ok() {
                                sent_chunks += 1;
                                job.answered_rows(answered).await;
                            }
                        }
                    }
                    Cancel => {
                        cancelled_while_open |= upload.is_some();
                        state.jobs().cancel(&id).expect("the job is held");
                    }
                    Break => {
                        if let Some(upload) = upload.take() {
                            let broken = std::io::Error::other("the client went away");
                            drop(upload.send(Err(broken)));
                        }
                    }
                    Stall => {
                        let stalled = Duration::from_secs(bounds::UPLOAD_STALL_SECONDS + 1);
                        let waiting = async {
                            idle.wait_for(|chunks| {
                                chunks.is_some_and(|chunks| chunks >= sent_chunks)
                            })
                            .await
                            .is_ok()
                        };
                        tokio::select! {
                            () = job.ended() => {}
                            upload_idle = waiting => {
                                if upload_idle {
                                    tokio::time::advance(stalled).await;
                                }
                                job.ended().await;
                            }
                        }
                        upload = None;
                    }
                    End => upload = None,
                }
            }
            cancelled_while_open |= upload.is_some();
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            run(
                listener,
                Router::new(),
                state,
                async {},
                Duration::from_secs(10),
            )
            .await
            .expect("clean stop");
            drop(upload);

            let restarted = JobStore::open(jobs.to_path_buf(), retention).expect("restart");
            let status = restarted.status(&id).expect("the job outlives the restart");
            assert_ne!(
                status.lifecycle.error(),
                Some("the server restarted while the job ran"),
                "{order:?}"
            );
            if cancelled_while_open {
                assert_eq!(
                    status.lifecycle.status(),
                    jobs::Status::Cancelled,
                    "{order:?}: {status:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn shutdown_cancels_a_running_job_and_stops_at_once() {
        let jobs = TempDir::new("shutdown-job");
        let state = king_state(&jobs, Limits::PATIENT);
        let router = build_router(state.clone(), None, None);
        let (addr, stop, server) =
            serve_until_stopped(router.clone(), state.clone(), Duration::from_secs(30)).await;

        let (upload, location) = task::spawn_blocking(move || {
            use std::io::{Read, Write};
            let rows = format!("street\n{}", "10 King Street\n".repeat(6000));
            let mut upload = std::net::TcpStream::connect(addr).expect("connect");
            write!(
                upload,
                "POST /jobs HTTP/1.1\r\nHost: test\r\nContent-Type: text/csv\r\n\
                 Transfer-Encoding: chunked\r\n\r\n{:x}\r\n{rows}\r\n",
                rows.len()
            )
            .expect("send");
            let mut head = [0; 512];
            let read = upload.read(&mut head).expect("response head");
            let head = String::from_utf8_lossy(&head[..read]).into_owned();
            assert!(head.starts_with("HTTP/1.1 201"), "{head}");
            let location = head
                .lines()
                .find_map(|line| line.strip_prefix("location: "))
                .expect("location")
                .to_string();
            let mut results = upload.try_clone().expect("results");
            std::thread::spawn(move || std::io::copy(&mut results, &mut std::io::sink()));
            (upload, location)
        })
        .await
        .expect("upload");
        let status = || async { send(&router, request("GET", &location)).await.json() };
        let answered = 23 * 256;
        let mut running = status().await;
        for _ in 0..1000 {
            if running["summary"]["total"].as_u64() >= Some(answered) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
            running = status().await;
        }
        assert_eq!(running["status"], "running");
        assert_eq!(running["summary"]["total"], answered);

        let began = std::time::Instant::now();
        stop.send(()).expect("stop");
        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("shutdown is bounded")
            .expect("server")
            .expect("clean stop");
        assert!(
            began.elapsed() < Duration::from_secs(5),
            "waited {:?} for a cancelled job",
            began.elapsed()
        );

        let stopped = status().await;
        assert_eq!(stopped["status"], "cancelled");
        assert!(stopped["completed_at"].is_u64());
        assert!(stopped["summary"]["total"].as_u64() >= Some(answered));
        let record = std::fs::read_to_string(
            jobs.join(format!("{}.json", stopped["id"].as_str().expect("id"))),
        )
        .expect("record on disk");
        assert!(record.contains("\"cancelled\""), "{record}");

        drop(upload);
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    enum Sent {
        Missing,
        Empty,
        Filled,
    }

    type Sents = BTreeMap<&'static str, Sent>;

    #[derive(Debug, PartialEq)]
    enum Expect {
        Answer,
        Problem {
            error_code: &'static str,
            detail: &'static str,
        },
    }

    const NOT_BOTH_FIELDS: Expect = Expect::Problem {
        error_code: "malformed_parameter",
        detail: "give the address as q or as address, locality, region and postcode, not both",
    };
    const EMPTY_Q: Expect = Expect::Problem {
        error_code: "invalid_query",
        detail: "q must not be empty",
    };

    struct Rules {
        route: &'static str,
        fields: &'static [&'static str],
        fixed: &'static [(&'static str, &'static str)],
        filled: &'static [(&'static str, &'static str)],
        outcome_classes: &'static [&'static [&'static str]],
        empty_is_missing: &'static [&'static str],
        batchable: bool,
        expect: fn(&Sents) -> Expect,
    }

    fn field_names<P: serde::de::DeserializeOwned>() -> &'static [&'static str] {
        use serde::de::{Error as _, Visitor, value::Error};

        struct Fields<'a>(&'a std::cell::Cell<&'static [&'static str]>);

        impl<'de> serde::Deserializer<'de> for Fields<'_> {
            type Error = Error;

            fn deserialize_any<V: Visitor<'de>>(self, _: V) -> Result<V::Value, Error> {
                Err(Error::custom("params are a struct"))
            }

            fn deserialize_struct<V: Visitor<'de>>(
                self,
                _: &'static str,
                fields: &'static [&'static str],
                _: V,
            ) -> Result<V::Value, Error> {
                self.0.set(fields);
                Err(Error::custom("fields read"))
            }

            serde::forward_to_deserialize_any! {
                bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
                bytes byte_buf option unit unit_struct newtype_struct seq tuple
                tuple_struct map enum identifier ignored_any
            }
        }

        let fields = std::cell::Cell::new(&[][..]);
        let _ = P::deserialize(Fields(&fields));
        assert!(!fields.get().is_empty(), "read no fields");
        fields.get()
    }

    fn rules() -> [Rules; 4] {
        [
            Rules {
                route: "/geocode",
                batchable: true,
                fields: field_names::<GeocodeParams>(),
                fixed: &[("limit", "0"), ("hierarchy", "true")],
                filled: &[
                    ("q", "10 King Street"),
                    ("focus", "-79,43"),
                    ("bbox", "-80,42,-78,44"),
                    ("address", "10 King Street"),
                    ("locality", "Toronto"),
                    ("region", "Ontario"),
                    ("postcode", "M5V 1A1"),
                    ("layer", "address"),
                    ("country", "CA"),
                    ("lang", "fr,de"),
                ],
                outcome_classes: &[&["q"], &["address"], &["locality", "region", "postcode"]],
                empty_is_missing: &[
                    "focus", "bbox", "locality", "region", "postcode", "layer", "country", "lang",
                ],
                expect: |sent| {
                    let fields = ["address", "locality", "region", "postcode"]
                        .iter()
                        .any(|field| sent[field] != Sent::Missing);
                    match (sent["q"], fields) {
                        (Sent::Empty | Sent::Filled, true) => NOT_BOTH_FIELDS,
                        (Sent::Empty, false) => EMPTY_Q,
                        (Sent::Filled, false) => Expect::Answer,
                        (Sent::Missing, _) if sent["address"] == Sent::Filled => Expect::Answer,
                        (Sent::Missing, _) => Expect::Problem {
                            error_code: "invalid_query",
                            detail: "give q, or address with its other fields",
                        },
                    }
                },
            },
            Rules {
                route: "/places",
                batchable: true,
                fields: field_names::<PlacesParams>(),
                fixed: &[("limit", "0"), ("hierarchy", "true")],
                filled: &[
                    ("q", "King Street"),
                    ("ids", "osm:node:1"),
                    ("country", "CA"),
                    ("focus", "-79,43"),
                    ("bbox", "-80,42,-78,44"),
                    ("lang", "fr,de"),
                ],
                outcome_classes: &[&["q"], &["ids"]],
                empty_is_missing: &["country", "focus", "bbox", "lang"],
                expect: |sent| match (sent["q"], sent["ids"]) {
                    (Sent::Missing, Sent::Missing) => Expect::Problem {
                        error_code: "invalid_query",
                        detail: "give q, or ids",
                    },
                    (Sent::Empty, Sent::Missing) => EMPTY_Q,
                    (Sent::Filled, Sent::Missing) | (Sent::Missing, Sent::Filled) => Expect::Answer,
                    (Sent::Missing, Sent::Empty) => Expect::Problem {
                        error_code: "malformed_parameter",
                        detail: "ids names no id",
                    },
                    (Sent::Empty | Sent::Filled, Sent::Empty | Sent::Filled) => Expect::Problem {
                        error_code: "malformed_parameter",
                        detail: "give q or ids, not both",
                    },
                },
            },
            Rules {
                route: "/autocomplete",
                batchable: false,
                fields: field_names::<AutocompleteParams>(),
                fixed: &[("limit", "0"), ("hierarchy", "true")],
                filled: &[
                    ("q", "10 King"),
                    ("country", "CA"),
                    ("layer", "address"),
                    ("focus", "-79,43"),
                    ("bbox", "-80,42,-78,44"),
                    ("lang", "fr,de"),
                ],
                outcome_classes: &[&["q"]],
                empty_is_missing: &["q", "country", "layer", "focus", "bbox", "lang"],
                expect: |_| Expect::Answer,
            },
            Rules {
                route: "/reverse",
                batchable: true,
                fields: field_names::<ReverseParams>(),
                fixed: &[
                    ("lon", "-79"),
                    ("lat", "43"),
                    ("limit", "0"),
                    ("radius", "150"),
                    ("accuracy_m", "20"),
                    ("hierarchy", "true"),
                ],
                filled: &[("layer", "address"), ("lang", "fr,de")],
                outcome_classes: &[&["layer"]],
                empty_is_missing: &["layer", "lang"],
                expect: |_| Expect::Answer,
            },
        ]
    }

    #[tokio::test]
    async fn every_text_parameter_missing_empty_or_filled_answers_by_the_rules() {
        let (_jobs, router) = king_router("param-matrix");
        for rules in rules() {
            let mut stated = rules
                .fixed
                .iter()
                .chain(rules.filled)
                .map(|(name, _)| *name)
                .collect::<Vec<_>>();
            stated.sort_unstable();
            let mut fields = rules.fields.to_vec();
            fields.sort_unstable();
            assert_eq!(
                stated, fields,
                "{}: every parameter needs a rule and a value",
                rules.route
            );

            let modes = rules.outcome_classes.iter().flat_map(|class| class.iter());
            assert!(
                modes
                    .clone()
                    .all(|mode| rules.filled.iter().any(|(name, _)| name == mode)),
                "{}: a mode is a text parameter",
                rules.route
            );
            let filters = rules
                .filled
                .iter()
                .map(|(name, _)| *name)
                .filter(|name| !modes.clone().any(|mode| mode == name))
                .collect::<Vec<_>>();
            let unsent = filters
                .iter()
                .map(|name| (*name, Sent::Missing))
                .collect::<Sents>();
            let mut combos = vec![unsent];
            for class in rules.outcome_classes {
                let options = std::iter::once(None)
                    .chain(class.iter().flat_map(|member| {
                        [Sent::Empty, Sent::Filled].map(|state| Some((*member, state)))
                    }))
                    .collect::<Vec<_>>();
                combos = combos
                    .iter()
                    .flat_map(|combo| {
                        options.iter().map(move |option| {
                            let mut sent = combo.clone();
                            for member in *class {
                                let state = match option {
                                    Some((name, state)) if name == member => *state,
                                    _ => Sent::Missing,
                                };
                                sent.insert(member, state);
                            }
                            sent
                        })
                    })
                    .collect();
            }
            let mut outcomes = Vec::<(Expect, &Sents)>::new();
            for combo in &combos {
                let expect = (rules.expect)(combo);
                match outcomes.iter_mut().find(|(seen, _)| *seen == expect) {
                    Some(outcome) => outcome.1 = combo,
                    None => outcomes.push((expect, combo)),
                }
            }
            let mut cells = combos.clone();
            for (_, combo) in &outcomes {
                for filter in &filters {
                    for state in [Sent::Empty, Sent::Filled] {
                        let mut sent = (*combo).clone();
                        sent.insert(filter, state);
                        cells.push(sent);
                    }
                }
            }

            let mut answers = BTreeMap::<Sents, serde_json::Value>::new();
            for sent in cells {
                let mut pairs = rules.fixed.to_vec();
                for (name, value) in rules.filled {
                    match sent[name] {
                        Sent::Missing => {}
                        Sent::Empty => pairs.push((name, "")),
                        Sent::Filled => pairs.push((name, value)),
                    }
                }
                let uri = format!(
                    "{}?{}",
                    rules.route,
                    serde_urlencoded::to_string(&pairs).expect("query")
                );
                let reply = send(&router, request("GET", &uri)).await;
                let body = reply.json();
                if rules.batchable {
                    let item = pairs
                        .iter()
                        .map(|(name, value)| ((*name).to_string(), serde_json::json!(value)))
                        .collect::<serde_json::Map<_, _>>();
                    let batch = serde_json::json!([item]).to_string();
                    let batched = send(&router, batch_request("QUERY", rules.route, batch))
                        .await
                        .json();
                    let result = &batched["results"][0];
                    assert_eq!(result["status"], reply.status.as_u16(), "QUERY {uri}");
                    let mut answer = if reply.status == StatusCode::OK {
                        result["response"].clone()
                    } else {
                        result["error"].clone()
                    };
                    let mut get = body.clone();
                    for value in [&mut answer, &mut get] {
                        if let Some(object) = value.as_object_mut() {
                            object.remove("request_id");
                        }
                    }
                    assert_eq!(answer, get, "QUERY {uri} answers as its GET");
                }
                match (rules.expect)(&sent) {
                    Expect::Answer => {
                        assert_eq!(reply.status, StatusCode::OK, "{uri}: {body}");
                        let mut without_empty = sent.clone();
                        for (name, state) in &mut without_empty {
                            if *state == Sent::Empty && rules.empty_is_missing.contains(name) {
                                *state = Sent::Missing;
                            }
                        }
                        if without_empty != sent {
                            assert_eq!(
                                answers.get(&without_empty),
                                Some(&body),
                                "{uri}: an empty parameter that means none answers as if not sent"
                            );
                        }
                        answers.insert(sent, body);
                    }
                    Expect::Problem { error_code, detail } => {
                        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{uri}: {body}");
                        assert_eq!(body["error_code"], error_code, "{uri}: {body}");
                        assert_eq!(body["detail"], detail, "{uri}: {body}");
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn ids_past_the_limit_are_refused_however_many() {
        let jobs = TempDir::new("param-ids");
        let limits =
            limits_with(|limits| limits.max_batch_items = NonZeroUsize::new(7).expect("7"));
        let router = build_router(king_state(&jobs, limits), None, None);
        let at_limit = ["osm:node:1"; 7].join(",");
        let reply = send(&router, request("GET", &format!("/places?ids={at_limit}"))).await;
        assert_eq!(reply.status, StatusCode::OK);
        for count in [8, 5_000] {
            let many = ["osm:node:1"; 5_000][..count].join(",");
            let reply = send(&router, request("GET", &format!("/places?ids={many}"))).await;
            assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{count} ids");
            assert_eq!(reply.json()["error_code"], "limit_too_large", "{count} ids");
            assert_eq!(
                reply.json()["invalid_params"][0]["reason"],
                "at most 7 ids",
                "{count} ids"
            );
        }
        let one_past = ["osm:node:1"; 8].join(",");
        let items = serde_json::json!([{"ids": at_limit}, {"ids": one_past}]).to_string();
        let reply = send(&router, batch_request("QUERY", "/places", items)).await;
        assert_eq!(reply.status, StatusCode::OK);
        let results = reply.json()["results"].clone();
        assert_eq!(results[0]["status"], 200);
        assert_eq!(results[1]["status"], 400);
        assert_eq!(
            results[1]["error"]["invalid_params"][0]["reason"],
            "at most 7 ids"
        );
        let huge = format!("{}not-an-id", "osm:node:1,".repeat(1_000_000));
        let refused = place_ids(&huge, 7).unwrap_err();
        assert_eq!(refused.error_code().as_str(), "limit_too_large");
        assert_eq!(refused.invalid_params()[0].reason, "at most 7 ids");
    }

    fn with_headers(method: &str, uri: &str, headers: &[(&str, &str)]) -> Request<Body> {
        let mut request = request(method, uri);
        for (name, value) in headers {
            request.headers_mut().append(
                axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                header::HeaderValue::from_str(value).unwrap(),
            );
        }
        request
    }

    #[tokio::test]
    async fn responses_are_compressed_as_the_client_accepts() {
        use std::io::Read;

        let (_jobs, router) = king_router("compress");
        let uri = "/geocode?q=10%20King%20Street";

        let plain = send(&router, request("GET", uri)).await;
        assert!(plain.headers.get(header::CONTENT_ENCODING).is_none());

        let gzip = send(
            &router,
            with_headers("GET", uri, &[("accept-encoding", "gzip")]),
        )
        .await;
        assert_eq!(gzip.header("content-encoding"), Some("gzip"));
        assert!(
            gzip.header("vary")
                .unwrap()
                .to_ascii_lowercase()
                .contains("accept-encoding")
        );
        let mut decoded = Vec::new();
        flate2::read::GzDecoder::new(&gzip.body[..])
            .read_to_end(&mut decoded)
            .expect("gunzip");
        assert_eq!(decoded, plain.body);

        let zstd = send(
            &router,
            with_headers("GET", uri, &[("accept-encoding", "zstd")]),
        )
        .await;
        assert_eq!(zstd.header("content-encoding"), Some("zstd"));
        assert_eq!(
            zstd::stream::decode_all(&zstd.body[..]).expect("unzstd"),
            plain.body
        );

        let tiny = send(
            &router,
            with_headers("GET", "/healthz", &[("accept-encoding", "gzip")]),
        )
        .await;
        assert!(tiny.headers.get(header::CONTENT_ENCODING).is_none());
    }

    #[tokio::test]
    async fn compressed_jobs_still_stream_while_uploading() {
        use futures_util::{StreamExt, stream};
        use std::convert::Infallible;
        use std::io::Read;

        let (_jobs, router) = king_router("compress-stream");

        for encoding in ["gzip", "zstd"] {
            let (upload, rows) = tokio::sync::mpsc::channel::<String>(4);
            let body = Body::from_stream(stream::unfold(rows, |mut rows| async {
                rows.recv()
                    .await
                    .map(|chunk| (Ok::<_, Infallible>(chunk), rows))
            }));
            let request = Request::builder()
                .method("POST")
                .uri("/jobs?endpoint=reverse")
                .header(header::CONTENT_TYPE, "application/jsonl")
                .header(header::ACCEPT_ENCODING, encoding)
                .body(body)
                .unwrap();
            let rows = 2 * 256;
            upload
                .send("{\"lon\": -79.0, \"lat\": 43.0}\n".repeat(rows))
                .await
                .unwrap();
            let response = router
                .clone()
                .oneshot(request)
                .await
                .expect("router response");
            assert_eq!(response.status(), StatusCode::CREATED);
            assert_eq!(
                response
                    .headers()
                    .get(header::CONTENT_ENCODING)
                    .and_then(|value| value.to_str().ok()),
                Some(encoding)
            );

            let mut chunks = response.into_body().into_data_stream();
            let mut compressed = Vec::new();
            let first = tokio::time::timeout(Duration::from_secs(5), chunks.next()).await;
            let Ok(Some(Ok(first))) = first else {
                panic!("{encoding}: no bytes arrived before the upload ended");
            };
            compressed.extend_from_slice(&first);

            drop(upload);
            while let Some(chunk) = chunks.next().await {
                compressed.extend_from_slice(&chunk.expect("chunk"));
            }
            let mut decoded = Vec::new();
            match encoding {
                "gzip" => flate2::read::MultiGzDecoder::new(&compressed[..])
                    .read_to_end(&mut decoded)
                    .map(drop),
                _ => zstd::stream::copy_decode(&compressed[..], &mut decoded),
            }
            .expect("decode");
            assert_eq!(decoded.split(|byte| *byte == b'\n').count() - 1, rows);
        }
    }

    #[tokio::test]
    async fn tower_http_compression_still_polls_bodies_past_their_end() {
        let router = Router::new()
            .route(
                "/",
                axum::routing::get(|| async {
                    Body::from_stream(futures_util::stream::unfold(0, |n| async move {
                        (n < 2).then(|| (Ok::<_, std::io::Error>(vec![b'x'; 100]), n + 1))
                    }))
                }),
            )
            .layer(CompressionLayer::new());
        let response = router
            .oneshot(with_headers("GET", "/", &[("accept-encoding", "gzip")]))
            .await
            .expect("router response");
        let read = tokio::spawn(to_bytes(response.into_body(), usize::MAX)).await;
        assert!(
            read.is_err_and(|error| error.is_panic()),
            "tower-http#732 is fixed. Drop .fuse() in tail() in http/jobs.rs and in channel_body() in compat/mod.rs, and this test"
        );
    }
}
