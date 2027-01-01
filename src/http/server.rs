use std::{
    collections::{BTreeMap, btree_map::Entry},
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
    asks,
    categories::{self, Kind, Said, Wanted, Weights},
    http::{
        admission::{Class, Lookups},
        batch::{self, Lookup},
        bounds,
        chains::Branches,
        health, house,
        jobs::{self, JobStore},
        method, openapi,
        param::Param,
        problem::{InvalidParam, Problem},
        request_id::ErrorLog,
        revalidate::{AnswerSource, revalidate},
        version,
    },
    ids::{self, Catalogue, RecordId},
    limits::Limits,
    pack::{Reader, record_store::ReadMemo},
    record::Layer,
    resources::Resources,
    reverse::{GeocodeOptions, PackReverseGeocoder},
    search::{
        AddressGeocodeOptions, BIAS_RADIUS_M, BoundingBox, DEFAULT_SEARCH_LIMIT, KnownFrom,
        LastWord, OfKinds, OfPois, PoiNames, ReadAs, TOWN_RADIUS_M, TextAutocompleteOptions,
        TextSearchHit, TextSearchOptions, TextSearcher, TypedPlaces, autocomplete_tokens,
        effective_autocomplete_limit, effective_limit, explained, kind_typo, name_starts_as,
        street_name, suggest, typed_highlights,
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
    answer_source: AnswerSource,
}

const REMEMBERED_CALLERS: usize = 4_096;

type Callers = ReadMemo<(u64, u64), Arc<crate::search::Caller>>;

impl AppState {
    pub(crate) fn open(path: &Path, jobs: &Path, limits: Limits) -> Result<Self> {
        let pack = Arc::new(Reader::open(path)?);
        let answer_source = AnswerSource::of(&std::env::current_exe()?, &pack)?;
        let resources = Resources::probe();
        pack.container()
            .advise_random_reads(resources.available_memory_bytes);
        crate::categories::load();
        crate::asks::load();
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
            answer_source,
        })
    }

    pub(crate) fn answer_source(&self) -> AnswerSource {
        self.answer_source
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
    let lookups = Router::new()
        .route("/places", batchable(places, places_batch, max_body))
        .route("/autocomplete", get_only(autocomplete))
        .route("/geocode", batchable(geocode, geocode_batch, max_body))
        .route("/reverse", batchable(reverse, reverse_batch, max_body))
        .route_layer(middleware::from_fn_with_state(state.clone(), revalidate));
    lookups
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
                        ISO 3166-1 alpha-2 codes. A place in a territory with a \
                        code of its own is in both: `PR` and `US` each find San \
                        Juan. A code that is not two letters returns `400`. A \
                        code the Pack does not cover returns no results.",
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
            let mut collection = places_answer(state, named.request, &named.languages)?;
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

fn places_answer(
    state: &AppState,
    request: PlacesRequest,
    languages: &api::Languages,
) -> Result<ForwardCollection> {
    let (catalogue, ids) = match request {
        PlacesRequest::Text(mut options) => {
            let lookup = state.places.request();
            let query = options.query.clone();
            let focus = options.focus;
            options.focus =
                focus.or_else(|| options.bbox.and_then(crate::search::middle_of_a_town));
            let caller = match options.focus {
                Some([lon, lat]) => caller_at(state, lon, lat)?,
                None => Arc::default(),
            };
            let mut said = said_at(state, languages, &caller);
            let as_typed = TextAutocompleteOptions {
                query: options.query,
                limit: options.limit,
                layer: None,
                countries: options.countries.clone(),
                focus: options.focus,
                bbox: options.bbox,
            };
            options.query = as_meant(state, &as_typed, &mut said, &lookup)?
                .unwrap_or_else(|| as_typed.query.clone());
            let key = search_key(&options.query).unwrap_or_default();
            let subject = key
                .split_once(" in ")
                .map_or(key.as_str(), |(subject, _)| subject);
            let food = categories::presets_for_word("food");
            let words = subject.split_whitespace().collect::<Vec<_>>();
            let typed_places =
                state
                    .searcher
                    .typed_places(&options.query, &options.countries, &lookup)?;
            let limit = crate::search::effective_limit(options.limit);
            let listed = |hits: Vec<TextSearchHit>| -> Result<ForwardCollection> {
                let mut collection = api::forward_collection(&state.pack, query.clone(), hits)?;
                api::distinct_place_labels(&mut collection);
                api::measure_from(&mut collection, focus);
                Ok(collection)
            };
            if let Some((mut hits, bare)) = state.places.place_only(&options, false, &lookup)?
                && (!bare || hits.len() >= limit)
            {
                hits.truncate(limit);
                return listed(hits);
            }
            let asks_for_a_kind = lists_a_kind(&options.query, &said);
            let branches = if asks_for_a_kind {
                Vec::new()
            } else {
                Branches {
                    places: &state.places,
                    options: &as_typed,
                    request: &lookup,
                }
                .of(&options.query, limit)?
            };
            let mut named = Vec::new();
            let mut found = state
                .places
                .search_within(&options, &lookup.for_a_lookup())?;
            typed_places.place(&mut found, [0, 0])?;
            for hit in found {
                let asks_for_food = hit.record.category.as_deref().is_some_and(|category| {
                    categories::holds(&food, category)
                        && (crate::record::cuisines(&hit.record.tags)
                            .iter()
                            .any(|cuisine| {
                                search_key(cuisine).is_some_and(|key| words.contains(&key.as_str()))
                            })
                            || (words.contains(&"food")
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
            let asked = TextAutocompleteOptions {
                query: options.query.clone(),
                limit: options.limit,
                layer: None,
                countries: options.countries.clone(),
                focus: options.focus,
                bbox: options.bbox,
            };
            if !branches.is_empty() {
                let is_a_town = |hit: &TextSearchHit| {
                    hit.record.layer != Layer::Poi.as_str() && is_whole_name(hit, &key)
                };
                let towns = named.iter().take_while(|hit| is_a_town(hit)).count();
                let mut others = named.split_off(towns);
                others.retain(|hit| {
                    names_of(hit).any(|name| crate::search::name_has(name, &key))
                        && !branches
                            .iter()
                            .any(|branch| branch.record_id == hit.record_id)
                });
                named.extend(branches);
                named.extend(others);
                named.truncate(limit);
                return listed(named);
            }
            let typed = search_key(&options.query);
            let named_as_typed = !asks_for_a_kind
                && named
                    .first()
                    .is_some_and(|hit| search_key(&hit.record.name) == typed);
            let (mut hits, groups) = if named_as_typed {
                (named, [0, 0])
            } else {
                let nearest = nearest_of_category(
                    state,
                    &asked,
                    limit,
                    named,
                    Answers {
                        typos: true,
                        lists: Lists::Kinds,
                    },
                    &said,
                    &typed_places,
                )?;
                (nearest.hits, [nearest.called_as_typed, nearest.leading])
            };
            typed_places.place(&mut hits, groups)?;
            hits.truncate(limit);
            for hit in &mut hits {
                hit.highlights = Default::default();
            }
            return listed(hits);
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
                        ISO 3166-1 alpha-2 codes. A place in a territory with a \
                        code of its own is in both: `PR` and `US` each find San \
                        Juan. A code that is not two letters returns `400`. A \
                        code the Pack does not cover returns no results.",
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
    let (mut collection, asks_for_a_kind) = suggestions(state, options.clone(), named, &request)?;
    if !collection.features.is_empty() || asks_for_a_kind {
        return Ok(collection);
    }
    for query in state.searcher.respelled(&state.places, &options.query)? {
        let respelled = TextAutocompleteOptions {
            query,
            ..options.clone()
        };
        let (found, _) = suggestions(state, respelled, named, &request)?;
        if !found.features.is_empty() {
            let is_of_a_chain = |search: &api::Search| search.lists == api::SearchType::Chain;
            if found.searches.iter().any(is_of_a_chain) {
                collection.searches = found.searches;
            }
            collection.features = found.features;
            return Ok(collection);
        }
    }
    let names_a_place = !categories::says_only_how(&options.query);
    if layer.is_none() && names_a_place && autocomplete_tokens(&options.query).len() > 1 {
        let whole = TextSearchOptions {
            limit: effective_autocomplete_limit(options.limit),
            ..options.clone()
        };
        let mut hits = state.searcher.search_within(&whole, &request)?;
        for hit in &mut hits {
            hit.matched = Default::default();
            hit.highlights = typed_highlights(&whole.query, &hit.record.label);
        }
        let searches = collection.searches;
        collection = api::forward_collection(&state.pack, whole.query, hits)?;
        collection.searches = searches;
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
) -> Result<(ForwardCollection, bool)> {
    let languages = &named.languages;
    let layer = named.request.1;
    let focus = options.focus;
    options.focus = focus.or_else(|| options.bbox.and_then(crate::search::middle_of_a_town));
    let around = options.focus;
    let asked = effective_autocomplete_limit(options.limit);
    options.limit = asked.max(DEFAULT_SEARCH_LIMIT);
    let caller = || match around {
        Some([lon, lat]) => caller_at(state, lon, lat),
        None => Ok(Arc::default()),
    };
    let query = options.query.clone();
    let mut said = match layer {
        None => said_at(state, languages, &*caller()?),
        Some(_) => said_at(state, languages, &crate::search::Caller::default()),
    };
    if matches!(layer, None | Some(Layer::Poi))
        && let Some(meant) = as_meant(state, &options, &mut said, request)?
    {
        options.query = meant;
    }
    let placed = match layer {
        None => state.searcher.place_only(&options, true, request)?,
        Some(_) => None,
    };
    let typed = state
        .searcher
        .typed_places(&options.query, &options.countries, request)?;
    let mut asked_kinds = AskedKinds::none(options.focus);
    let mut names_a_house = false;
    let mut of_chains = Vec::new();
    let mut collection = if let Some((hits, false)) = placed {
        let mut found = api::forward_collection(&state.pack, query.clone(), hits)?;
        found.features.truncate(asked);
        found
    } else {
        loop {
            let limit = effective_autocomplete_limit(options.limit);
            let (mut called_as_typed, mut leading) = (0, 0);
            let mut hits = match layer {
                Some(Layer::Poi) => {
                    let options = TextAutocompleteOptions {
                        layer: None,
                        ..options.clone()
                    };
                    let hits = pois_as_typed(state, &options, &typed)?;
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
                    let named = named_as_typed(state, &options, &typed)?;
                    let addressed = named
                        .first()
                        .is_some_and(|hit| hit.features.number == Some(true));
                    let ranked = if addressed {
                        named
                    } else {
                        let nearest = nearest_of_category(
                            state,
                            &options,
                            limit,
                            named,
                            Answers {
                                typos: placed.is_empty(),
                                lists: Lists::Names,
                            },
                            &said,
                            &typed,
                        )?;
                        asked_kinds = nearest.asked;
                        if placed.is_empty() || asked_kinds.asks_for == AsksFor::Name {
                            leading = nearest.leading;
                            called_as_typed = nearest.called_as_typed;
                        }
                        let mut named = nearest.hits;
                        let rest = named.split_off(nearest.leading);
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
                    let mut rest = ranked.into_iter();
                    let mut hits = rest.by_ref().take(leading).collect::<Vec<_>>();
                    let mut rest = rest.peekable();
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
            typed.place(&mut hits, [called_as_typed, leading])?;
            let mut hits = places_before_their_access_points(state, hits)?;
            if let Some(focus) = options
                .focus
                .filter(|_| asked_kinds.around == options.focus)
            {
                nearest_branch_first(&mut hits, focus, &Typed::of(&options.query));
            }
            let as_written = TextAutocompleteOptions {
                query: query.clone(),
                ..options.clone()
            };
            let read_as = if asked_kinds.is_a_kind_as_typed() {
                ReadAs::Kind
            } else {
                ReadAs::Name
            };
            state
                .searcher
                .seat_typed_street(&as_written, &typed, read_as, &mut hits, asked)?;
            state
                .searcher
                .seat_typed_name_before_houses(&query, &mut hits)?;
            state
                .searcher
                .follow_stated(&options, &mut hits, limit, request)?;
            typed.finish(&mut hits)?;
            names_a_house = hits
                .first()
                .is_some_and(|hit| hit.features.number == Some(true));
            of_chains = hits
                .iter()
                .take(asked)
                .filter(|hit| hit.record.brand.is_some())
                .cloned()
                .collect();
            let mut found = api::forward_collection(&state.pack, query.clone(), hits)?;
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
    let asks_for_a_kind = asked_kinds.is_a_kind_as_typed();
    if matches!(layer, None | Some(Layer::Poi)) && !names_a_house {
        let told = Told {
            said: &said,
            languages: languages.codes(),
        };
        let chain = chain_typed(state, &options, &of_chains, &said, request)?;
        collection.searches = searches(state, &options, &told, asked_kinds, chain, request)?;
    }
    finish_suggestions(state, &mut collection, focus, named)?;
    if languages.is_empty() {
        api::localize_to_query(&state.pack, &mut collection, &query);
    }
    Ok((collection, asks_for_a_kind))
}

struct Told<'a> {
    said: &'a Said,
    languages: &'a [String],
}

fn searches(
    state: &AppState,
    options: &TextAutocompleteOptions,
    &Told { said, languages }: &Told<'_>,
    asked: AskedKinds,
    chain: Option<String>,
    request: &crate::search::Request,
) -> Result<Vec<api::Search>> {
    let AskedKinds {
        asks_for,
        steps,
        as_typed,
        around,
    } = asked;
    let query = &options.query;
    let read = asks::read(query);
    let listed = if asks_for == AsksFor::KindThere {
        Vec::new()
    } else {
        categories::becoming(query, said, read.weights(), PHRASES_WEIGHED)
    };
    let guesses = asks_for == AsksFor::Kind && read.is_likely() && chain.is_none();
    let answered = if guesses && listed.is_empty() && !as_typed {
        steps.as_slice()
    } else {
        &[]
    };
    let guessed = read
        .best_first()
        .take_while(|(_, share)| guesses && *share >= LEAST_SHARE_OFFERED);
    let guessed = answered
        .iter()
        .flatten()
        .copied()
        .chain(guessed.map(|(kind, _)| kind))
        .filter_map(|kind| {
            Some((
                categories::in_words(kind, said, languages)?,
                vec![vec![kind]],
            ))
        });
    let listed = listed
        .into_iter()
        .map(|phrase| (phrase.text, phrase.wanted.steps));
    let typed = as_typed.then(|| (query.trim(), steps.clone()));
    let of_the_chain = chain.as_deref().and_then(search_key);
    let first_found = |rows: &mut dyn Iterator<Item = (&str, Vec<Vec<Kind>>)>,
                       most: usize|
     -> Result<Vec<api::Search>> {
        let mut told = Vec::<Kind>::new();
        let mut found = Vec::<api::Search>::new();
        for (text, steps) in rows {
            if found.len() >= most {
                break;
            }
            let first = steps.first().map_or(&[][..], Vec::as_slice);
            if first.iter().all(|kind| told.contains(kind))
                || (of_the_chain.is_some() && search_key(text) == of_the_chain)
            {
                continue;
            }
            let finds = match around {
                Some(around) => is_near(state, options, &steps, around, request)?,
                None => state.places.count_of_kinds(&steps.concat())? > 0,
            };
            if finds {
                told.extend(first);
                found.push(api::Search {
                    lists: api::SearchType::Category,
                    text: text.to_owned(),
                });
            }
        }
        Ok(found)
    };
    let mut kinds = first_found(&mut typed.into_iter().chain(listed), 1)?;
    if kinds.is_empty() {
        kinds = first_found(&mut guessed.into_iter(), GUESSES_OFFERED)?;
    }
    let chain = chain.map(|text| api::Search {
        lists: api::SearchType::Chain,
        text,
    });
    Ok(chain.into_iter().chain(kinds).collect())
}

fn lists_a_kind(query: &str, said: &Said) -> bool {
    categories::wanted(query, said).is_some_and(|wanted| wanted.here)
}

fn chain_typed(
    state: &AppState,
    options: &TextAutocompleteOptions,
    listed: &[TextSearchHit],
    said: &Said,
    request: &crate::search::Request,
) -> Result<Option<String>> {
    let typed = search_key(&options.query);
    let tokens = autocomplete_tokens(&options.query);
    let is_long_enough = long_enough_for_a_kind(&options.query);
    Branches {
        places: &state.places,
        options,
        request,
    }
    .typed_among(listed, |name| {
        (is_long_enough || search_key(name) == typed)
            && (is_called(name, &tokens) || name_starts_as(name, &tokens, true))
            && !lists_a_kind(name, said)
    })
}

fn nearest_branch_first(hits: &mut [TextSearchHit], [lon, lat]: [f64; 2], typed: &Typed) {
    let mut chains = BTreeMap::<(String, String), Vec<(f64, usize)>>::new();
    for (at, hit) in hits.iter().enumerate() {
        let away = hit
            .record
            .point
            .map(|point| haversine_m(lon, lat, point.lon, point.lat));
        if hit.record.layer == Layer::Poi.as_str()
            && let Some(away) = away.filter(|away| *away <= BIAS_RADIUS_M)
            && let Some(name) = search_key(&hit.record.name)
        {
            let category = hit.record.category.clone().unwrap_or_default();
            chains.entry((name, category)).or_default().push((away, at));
        }
    }
    let is_stated = |hit: &TextSearchHit| {
        (0..typed.words.len()).any(|at| !typed.is_in_name(at, hit) && typed.is_around(at, hit))
    };
    for branches in chains.into_values() {
        if branches.len() < 2 || branches.iter().any(|&(_, at)| is_stated(&hits[at])) {
            continue;
        }
        let mut nearest = branches.clone();
        nearest.sort_by(|(one, _), (other, _)| one.total_cmp(other));
        let nearest = nearest.into_iter().map(|(_, from)| hits[from].clone());
        for (hit, (_, at)) in nearest.collect::<Vec<_>>().into_iter().zip(branches) {
            hits[at] = hit;
        }
    }
}

const ACCESS_POINT_M: f64 = 500.0;

fn places_before_their_access_points(
    state: &AppState,
    mut hits: Vec<TextSearchHit>,
) -> Result<Vec<TextSearchHit>> {
    let is_access = |hit: &TextSearchHit| {
        hit.record
            .category
            .as_deref()
            .is_some_and(categories::is_access_point)
    };
    let mut is_known = Vec::with_capacity(hits.len());
    for hit in &hits {
        let prominence = state.pack.records().prominence(hit.record_id)?;
        is_known.push(
            hit.record.layer == Layer::Poi.as_str()
                && prominence.is_some_and(|prominence| prominence.linked),
        );
    }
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
                    .is_some_and(|(access, place)| {
                        crate::search::name_has(access, place)
                            || (is_known[other] && crate::search::name_has(place, access))
                    })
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
    let ordered = order.into_iter().filter_map(|at| slots[at].take());
    Ok(ordered.collect())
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
            let kinds = categories.into_iter().map(Kind::from).collect::<Vec<_>>();
            let hits = pois_of_kinds(
                &worker,
                &kinds,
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
const PHRASES_TRIED: usize = 3;
const PHRASES_WEIGHED: usize = 12;
const LEAST_SHARE_OFFERED: f32 = 0.05;
const GUESSES_OFFERED: usize = 2;

fn long_enough_for_a_kind(query: &str) -> bool {
    autocomplete_tokens(query).concat().chars().count() >= MIN_KIND_CHARS
}

fn said_at(state: &AppState, languages: &api::Languages, caller: &crate::search::Caller) -> Said {
    let mut spoken = caller
        .areas
        .iter()
        .flat_map(|&area| state.pack.default_languages(area))
        .map(str::to_string)
        .collect::<Vec<_>>();
    if !spoken.is_empty() {
        spoken.push("en".to_string());
        spoken.extend(languages.codes().iter().cloned());
    }
    Said {
        country: caller.country.map(|country| country.to_string()),
        languages: spoken,
        here: false,
    }
}

fn named_as_typed(
    state: &AppState,
    options: &TextAutocompleteOptions,
    typed: &TypedPlaces<'_>,
) -> Result<Vec<TextSearchHit>> {
    let mut named = suggest(&state.searcher, &state.places, options, typed)?;
    if named.is_empty() {
        named = state.searcher.short_named(options, typed.request())?;
        named.extend(state.places.short_named(options, typed.request())?);
    }
    Ok(named)
}

fn pois_as_typed(
    state: &AppState,
    options: &TextAutocompleteOptions,
    typed: &TypedPlaces<'_>,
) -> Result<Vec<TextSearchHit>> {
    let named = state.places.autocomplete_candidates(options, typed)?;
    if named.is_empty() {
        return state.places.short_named(options, typed.request());
    }
    Ok(named)
}

struct Nearest {
    hits: Vec<TextSearchHit>,
    called_as_typed: usize,
    leading: usize,
    asked: AskedKinds,
}

struct AskedKinds {
    asks_for: AsksFor,
    steps: Vec<Vec<Kind>>,
    as_typed: bool,
    around: Option<[f64; 2]>,
}

impl AskedKinds {
    fn none(focus: Option<[f64; 2]>) -> Self {
        Self {
            asks_for: AsksFor::Kind,
            steps: Vec::new(),
            as_typed: false,
            around: focus,
        }
    }

    fn is_a_kind_as_typed(&self) -> bool {
        self.as_typed && self.asks_for == AsksFor::Kind
    }

    fn name(focus: Option<[f64; 2]>) -> Self {
        Self {
            asks_for: AsksFor::Name,
            ..Self::none(focus)
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lists {
    Names,
    Kinds,
}

#[derive(Clone, Copy)]
struct Answers {
    typos: bool,
    lists: Lists,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AsksFor {
    Kind,
    KindThere,
    Name,
}

fn nearest_of_category(
    state: &AppState,
    options: &TextAutocompleteOptions,
    limit: usize,
    named: Vec<TextSearchHit>,
    Answers { typos, lists }: Answers,
    said: &Said,
    typed_places: &TypedPlaces<'_>,
) -> Result<Nearest> {
    let as_named = |hits| Nearest {
        hits,
        called_as_typed: 0,
        leading: 0,
        asked: AskedKinds::none(options.focus),
    };
    let (mut named, by_name) =
        prefer_poi_names(state, options, limit, named, typed_places.request())?;
    let called_so = settlements_known_as(state, options, said)?;
    for (hit, _) in &called_so {
        if !named.iter().any(|kept| kept.record_id == hit.record_id) {
            named.push(hit.clone());
        }
    }
    let listed = categories::of_request(&options.query, &|words| categories::wanted(words, said));
    let exact = match listed {
        Some(request) => Some(request),
        None => surely_misspelt(state, options, said, &named, typed_places.request())?,
    };
    let here = exact
        .as_ref()
        .is_some_and(|request| request.whole && request.wanted.here);
    let may_lead = long_enough_for_a_kind(&options.query) || here;
    if !may_lead {
        return Ok(as_named(named));
    }
    let whole = exact.as_ref().is_some_and(|request| request.whole);
    let of_a_brand = if exact.is_none() && !typos {
        let beside = of_a_brand_beside(state, options, said, &named, typed_places)?.0;
        if beside.is_none() {
            return Ok(as_named(named));
        }
        beside
    } else {
        None
    };
    let typed = search_key(&options.query);
    let tokens = autocomplete_tokens(&options.query);
    let near = |hit: &TextSearchHit| {
        options.focus.is_some_and(|[lon, lat]| {
            hit.record
                .point
                .is_some_and(|point| haversine_m(lon, lat, point.lon, point.lat) <= BIAS_RADIUS_M)
        })
    };
    let is_typed = named
        .iter()
        .map(|hit| is_typed_as(state, hit, &tokens))
        .collect::<Result<Vec<_>>>()?;
    let asked_by_name = if whole {
        let steps = exact.iter().flat_map(|request| &request.wanted.steps);
        let kinds = steps.flatten().copied().collect::<Vec<_>>();
        named.iter().any(|hit| {
            near(hit)
                && hit.record.brand.is_some()
                && search_key(&hit.record.name) == typed
                && !crate::search::is_of_kinds(hit, &kinds)
        })
    } else {
        let asks_for_a_kind = || {
            asks::read(&options.query).is_sure()
                || !categories::becoming(&options.query, said, &Weights::default(), 1).is_empty()
        };
        let is_named_first = |hit: &TextSearchHit| {
            names_of(hit)
                .map(autocomplete_tokens)
                .any(|name| !name.is_empty() && tokens.starts_with(&name))
        };
        by_name.is_some_and(|by_name| {
            by_name == ByName::Whole || named.iter().any(is_named_first) || !asks_for_a_kind()
        }) || named
            .iter()
            .zip(&is_typed)
            .any(|(hit, is_typed)| near(hit) && *is_typed)
            || names_an_area_or_street(state, &named, &options.query)?
            || (exact.is_none() && is_wholly_named(&named, &options.query))
    };
    let asked = if of_a_brand.is_some() {
        of_a_brand
    } else if !asked_by_name {
        let asked = request_and_where(state, options, said, &named, typos, typed_places)?;
        if asked.is_none() && named.is_empty() && options.focus.is_some() {
            let from_nowhere = TextAutocompleteOptions {
                focus: None,
                ..options.clone()
            };
            request_and_where(state, &from_nowhere, said, &named, typos, typed_places)?
                .filter(|asked| asked.request.place.is_some())
        } else {
            asked
        }
    } else if !whole
        && by_name != Some(ByName::Whole)
        && !named
            .iter()
            .any(|hit| near(hit) && is_called(&hit.record.name, &tokens))
    {
        of_a_brand_beside(state, options, said, &named, typed_places)?.0
    } else {
        None
    };
    if asked_by_name && asked.is_none() {
        return Ok(Nearest {
            asked: AskedKinds::name(options.focus),
            ..as_named(named)
        });
    }
    let typed_words = Typed::of(&options.query);
    let is_spelt_so = |hit: &TextSearchHit, is_typed: bool| {
        is_typed
            || crate::search::name_has(&hit.record.name, &options.query)
            || typed_words.are_all_said(hit)
    };
    let Some(Asked {
        request,
        focus,
        called,
    }) = asked
    else {
        let is_listed = || {
            whole || !categories::becoming(&options.query, said, &Weights::default(), 1).is_empty()
        };
        let mut named = named;
        if options.focus.is_none() && typos {
            let is_listed = is_listed();
            if is_listed || asks::read(&options.query).is_sure() {
                let mut kept = Vec::with_capacity(named.len());
                for (hit, is_typed) in named.into_iter().zip(is_typed) {
                    if is_spelt_so(&hit, is_typed)
                        || (!is_listed && is_begun_or_misspelt(state, &hit, said, &tokens)?)
                    {
                        kept.push(hit);
                    }
                }
                named = kept;
            }
        }
        let whole = exact.filter(|request| request.whole);
        if whole.is_none() && is_known_as(state, options.focus, &named, &options.query)? {
            return Ok(Nearest {
                asked: AskedKinds::name(options.focus),
                ..as_named(named)
            });
        }
        return Ok(Nearest {
            asked: AskedKinds {
                as_typed: whole.is_some(),
                steps: whole.map_or_else(Vec::new, |request| request.wanted.steps),
                ..AskedKinds::none(options.focus)
            },
            ..as_named(named)
        });
    };
    let steps = &request.wanted.steps;
    let of_wanted = |hit: &TextSearchHit| {
        steps
            .iter()
            .any(|kinds| crate::search::is_of_kinds(hit, kinds))
    };
    let of_kinds = |kinds: &[Kind]| {
        pois_of_kinds(
            state,
            kinds,
            Some((focus, BIAS_RADIUS_M)),
            limit,
            &options.countries,
            options.bbox,
            typed_places.request(),
        )
    };
    let away = |hit: &TextSearchHit| {
        hit.record.point.map_or(f64::INFINITY, |point| {
            haversine_m(focus[0], focus[1], point.lon, point.lat)
        })
    };
    let mut sorts = steps
        .iter()
        .flatten()
        .map(|kind| kind.category)
        .collect::<Vec<_>>();
    if steps.iter().flatten().any(|kind| kind.is_cuisine()) {
        sorts.extend(categories::presets_for_word("food"));
    }
    let may_have_it = |hit: &TextSearchHit| {
        hit.record
            .category
            .as_deref()
            .is_some_and(|category| categories::holds(&sorts, category))
    };
    let mut called = called;
    let is_a_guess = categories::wanted(&request.words, said).is_none();
    let is_only_a_guess = is_a_guess && called.is_empty();
    if lists == Lists::Names && called.is_empty() {
        called = looked_around(state, options, &request, focus, typed_places)?;
    }
    let kind_words = Some(autocomplete_tokens(&request.words)).filter(|words| *words != tokens);
    let kind_words = kind_words.unwrap_or_default();
    let kind_words = |hit: &TextSearchHit| {
        if of_wanted(hit) {
            kind_words.as_slice()
        } else {
            &[]
        }
    };
    let asked_words = search_key(&request.words);
    let is_spelt_out = categories::is_listed_here(&request.words, said);
    let is_called_just_so = |hit: &TextSearchHit| {
        request.whole
            && near(hit)
            && !is_street_or_address(hit)
            && search_key(&hit.record.name) == asked_words
            && (hit.record.brand.is_some() || !(is_spelt_out || of_wanted(hit)))
    };
    let typed_name = |hit: &&TextSearchHit| {
        let kind_words = if is_a_guess { &[] } else { kind_words(hit) };
        let is_there = is_only_a_guess
            && request.place.is_some()
            && hit.record.layer == Layer::Poi.as_str()
            && away(hit) <= BIAS_RADIUS_M;
        is_there
            || is_called_just_so(hit)
            || is_signed_as(hit, &options.query)
            || (!whole && typed_words.is_the_name_of(hit, said, near(hit), kind_words))
            || (!whole && near(hit) && typed_words.are_all_in_name(hit))
    };
    called.extend(named.iter().filter(typed_name).cloned());
    let mut known_afar = None;
    if request.whole
        && request.wanted.here
        && let Some(asked_words) = &asked_words
    {
        for (hit, from) in called_so {
            if !is_a_town_called(state, &hit, asked_words, said)? {
                continue;
            }
            match from {
                KnownFrom::Near | KnownFrom::Everywhere => called.push(hit),
                KnownFrom::Afar => known_afar = known_afar.or(Some(hit)),
            }
        }
    }
    let left_unsaid = |hit: &TextSearchHit| {
        let kind_words = kind_words(hit);
        let is_said = |at: usize| {
            kind_words.contains(&typed_words.words[at])
                || typed_words.is_around(at, hit)
                || typed_words.is_in_name(at, hit)
        };
        let unsaid = (0..tokens.len()).filter(|&at| !is_said(at)).count();
        let own = autocomplete_tokens(&hit.record.name).len();
        (unsaid, own.saturating_sub(tokens.len() - unsaid))
    };
    let rank = |step: usize, hit: &TextSearchHit| {
        let away = away(hit);
        let is_called = called.iter().any(|kept| kept.record_id == hit.record_id);
        let unsaid = if is_called {
            left_unsaid(hit)
        } else {
            (usize::MAX, usize::MAX)
        };
        let (typed, more) = unsaid;
        let is_in_name = |at: &usize| typed_words.is_in_name(*at, hit);
        let in_name = if is_called {
            (0..tokens.len()).filter(is_in_name).count()
        } else {
            0
        };
        let in_name = std::cmp::Reverse(in_name);
        ((typed, away > TOWN_RADIUS_M, in_name, more, step), away)
    };
    let is_named = |hit: &TextSearchHit| crate::search::name_has(&hit.record.name, &request.words);
    let has_the_words = |hit: &&TextSearchHit| {
        lists == Lists::Kinds
            && away(hit) <= BIAS_RADIUS_M
            && (of_wanted(hit) || may_have_it(hit))
            && is_named(hit)
    };
    let mut found = named
        .iter()
        .filter(has_the_words)
        .chain(&called)
        .map(|hit| (rank(usize::from(!is_named(hit)), hit), hit.clone()))
        .collect::<Vec<_>>();
    found.sort_by_key(|(_, hit)| hit.record_id);
    found.dedup_by_key(|(_, hit)| hit.record_id);
    let listed = match lists {
        Lists::Names => &[],
        Lists::Kinds => steps.as_slice(),
    };
    for (step, kinds) in listed.iter().enumerate() {
        let in_town = found.iter().filter(|(((_, far, ..), _), _)| !far).count();
        if step > 0 && in_town >= limit {
            break;
        }
        for hit in of_kinds(kinds)? {
            if !found
                .iter()
                .any(|(_, kept)| kept.record_id == hit.record_id)
            {
                found.push((rank(step, &hit), hit));
            }
        }
    }
    found.sort_by(|((group, away), _), ((other, other_away), _)| {
        group.cmp(other).then(away.total_cmp(other_away))
    });
    let called_as_typed = found
        .iter()
        .take(limit)
        .take_while(|(rank, _)| rank.0.0 == 0);
    let called_as_typed = called_as_typed.count();
    let mut hits = found
        .into_iter()
        .map(|(_, hit)| hit)
        .take(limit)
        .collect::<Vec<_>>();
    let of_a_brand = request.wanted.steps.is_empty();
    let may_be_a_street = || {
        named
            .iter()
            .any(|hit| is_street_or_address(hit) && may_be_typing(hit, &tokens))
    };
    let is_as_listed = request.whole && is_spelt_out;
    let as_typed = !of_a_brand && !is_a_guess && (is_as_listed || !may_be_a_street());
    let asked = AskedKinds {
        asks_for: match &request.place {
            _ if of_a_brand => AsksFor::Name,
            None => AsksFor::Kind,
            Some(_) if as_typed => AsksFor::KindThere,
            Some(_) => AsksFor::Name,
        },
        steps: steps.clone(),
        as_typed,
        around: Some(focus),
    };
    if hits.is_empty() && lists == Lists::Names {
        let is_kept = |(hit, is_typed): &(TextSearchHit, bool)| {
            !(request.whole && as_typed) || is_spelt_so(hit, *is_typed)
        };
        let named = named.into_iter().zip(is_typed).filter(is_kept);
        return Ok(Nearest {
            asked,
            ..as_named(named.map(|(hit, _)| hit).collect())
        });
    }
    if hits.is_empty() {
        return Ok(as_named(named));
    }
    if let Some(town) = known_afar {
        let row = called_as_typed.max(crate::search::WEAK_ROW);
        hits.insert(row.min(hits.len()), town);
        hits.truncate(limit);
    }
    for hit in &mut hits {
        hit.highlights = typed_highlights(&options.query, &hit.record.label);
    }
    let leads = here
        || (said.here && !is_a_guess)
        || of_a_brand
        || !called.is_empty()
        || (!request.whole && !is_known_as(state, options.focus, &named, &options.query)?);
    let (called_as_typed, leading) = if leads {
        (called_as_typed, hits.len())
    } else {
        (0, 0)
    };
    let is_foreign = !is_a_guess && !request.wanted.here;
    let (mut ordered, mut rest) = (Vec::new(), Vec::new());
    for (hit, is_typed) in named.into_iter().zip(is_typed) {
        if !leads && is_typed && (is_foreign || near(&hit)) {
            ordered.push(hit);
        } else {
            rest.push(hit);
        }
    }
    for hit in hits.into_iter().chain(rest) {
        if !ordered.iter().any(|kept| kept.record_id == hit.record_id) {
            ordered.push(hit);
        }
    }
    Ok(Nearest {
        hits: ordered,
        called_as_typed,
        leading,
        asked,
    })
}

fn is_half_a_name(words: &str, named: &[TextSearchHit], focus: Option<[f64; 2]>) -> bool {
    let tokens = autocomplete_tokens(words);
    focus.is_some_and(|focus| {
        nearby(named, focus).any(|hit| {
            let name = &hit.record.name;
            is_called(name, &tokens) && !crate::search::name_has(name, words)
        })
    })
}

fn is_called_so_and_is_no(hit: &TextSearchHit, words: &str, steps: &[Vec<Kind>]) -> bool {
    is_just_called(hit, words) && !crate::search::is_of_kinds(hit, &steps.concat())
}

fn surely_misspelt(
    state: &AppState,
    options: &TextAutocompleteOptions,
    said: &Said,
    named: &[TextSearchHit],
    request: &crate::search::Request,
) -> Result<Option<categories::Request>> {
    let query = &options.query;
    if is_half_a_name(query, named, options.focus) {
        return Ok(None);
    }
    let is_spoken = |word: &str| categories::wanted(word, said).is_some_and(|wanted| wanted.here);
    let Some(kinds) = kind_typo(query, is_spoken) else {
        return Ok(None);
    };
    let steps = vec![kinds];
    let read = asks::read(query);
    let guessed = [steps.clone(), read.steps()].concat();
    if !read.is_sure()
        || read.is_surely_not(&steps)
        || named
            .iter()
            .any(|hit| is_called_so_and_is_no(hit, query, &guessed))
        || names_an_area_or_street(state, named, query)?
        || may_mean_an_area(state, options, said, named, request)?
    {
        return Ok(None);
    }
    Ok(Some(categories::Request {
        words: search_key(query).unwrap_or_default(),
        wanted: Wanted { steps, here: true },
        place: None,
        beside: None,
        linked: false,
        place_is_a_town: false,
        whole: true,
    }))
}

fn is_known_as(
    state: &AppState,
    focus: Option<[f64; 2]>,
    places: &[TextSearchHit],
    query: &str,
) -> Result<bool> {
    for hit in places {
        let is_named = crate::search::name_has(&hit.record.name, query)
            || area_names(state, hit)?
                .iter()
                .any(|name| crate::search::name_has(name, query));
        if is_named
            && (hit.record.layer != Layer::Poi.as_str()
                || focus.is_none_or(|focus| nearby(std::slice::from_ref(hit), focus).count() > 0)
                || state
                    .pack
                    .records()
                    .prominence(hit.record_id)?
                    .is_some_and(|prominence| prominence.linked))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn is_just_called(hit: &TextSearchHit, words: &str) -> bool {
    let own = categories::without_joining_words(words);
    hit.record.layer == Layer::Poi.as_str()
        && own.is_some()
        && names_of(hit).any(|name| categories::without_joining_words(name) == own)
}

fn is_whole_name(hit: &TextSearchHit, words: &str) -> bool {
    names_of(hit).any(|name| search_key(name).as_deref() == Some(words))
}

fn is_named(places: &[TextSearchHit], query: &str) -> bool {
    places
        .iter()
        .any(|hit| crate::search::name_has(&hit.record.name, query))
}

struct Asked {
    request: categories::Request,
    focus: [f64; 2],
    called: Vec<TextSearchHit>,
}

fn unsure(steps: Vec<Vec<Kind>>) -> Wanted {
    Wanted { steps, here: false }
}

fn guess(words: String, steps: Vec<Vec<Kind>>) -> categories::Request {
    categories::Request {
        words,
        wanted: unsure(steps),
        place: None,
        beside: None,
        linked: false,
        place_is_a_town: false,
        whole: false,
    }
}

fn guess_beside(split: categories::Split, steps: Vec<Vec<Kind>>) -> categories::Request {
    categories::Request {
        place: Some(split.place),
        beside: Some(split.beside),
        ..guess(split.what, steps)
    }
}

fn of_a_brand_beside(
    state: &AppState,
    options: &TextAutocompleteOptions,
    said: &Said,
    named: &[TextSearchHit],
    typed_places: &TypedPlaces<'_>,
) -> Result<(Option<Asked>, Vec<Asked>)> {
    let typed = Typed::of(&options.query);
    if named.iter().any(|hit| typed.is_a_road_as(hit)) {
        return Ok((None, Vec::new()));
    }
    let left_by_name = typed.least_unsaid(named);
    let mut beside_the_unknown = Vec::new();
    let typed_key = search_key(&options.query).unwrap_or_default();
    let mut splits = categories::splits(&options.query);
    splits.retain(|split| {
        split.written.chars().count() >= 2
            && long_enough_for_a_kind(&split.place)
            && categories::wanted(&split.what, said).is_none()
            && !categories::wanted(&split.place, said).is_some_and(|wanted| wanted.here)
    });
    splits.sort_by_key(|split| split.linked && !typed_key.starts_with(&split.written));
    let beside_anything = splits.iter().filter(|split| split.linked).cloned();
    let beside_anything = beside_anything.map(|split| (split, Beside::Anywhere));
    let beside_the_known = splits.iter().cloned().map(|split| {
        let beside = if split.linked {
            Beside::TownOrKnown
        } else {
            Beside::Town
        };
        (split, beside)
    });
    for (split, beside) in beside_the_known.chain(beside_anything) {
        let (written, what) = (split.written.clone(), split.what.clone());
        let request = guess_beside(split, Vec::new());
        let at = area_named(state, options, &request, beside, typed_places)?;
        let Some(focus) = at.or(options.focus) else {
            continue;
        };
        let mut called = of_a_name(state, options, &written, focus, typed_places.request())?;
        if called.is_empty() && what != written {
            called = of_a_name(state, options, &what, focus, typed_places.request())?;
        }
        if called.is_empty() || (at.is_some() && left_by_name < typed.least_unsaid(&called)) {
            continue;
        }
        let asked = Asked {
            request,
            focus,
            called,
        };
        if at.is_some() {
            return Ok((Some(asked), beside_the_unknown));
        }
        if beside != Beside::Anywhere {
            beside_the_unknown.push(asked);
        }
    }
    Ok((None, beside_the_unknown))
}

fn request_and_where(
    state: &AppState,
    options: &TextAutocompleteOptions,
    said: &Said,
    named: &[TextSearchHit],
    typos: bool,
    typed_places: &TypedPlaces<'_>,
) -> Result<Option<Asked>> {
    let branded = |request: &categories::Request| -> Result<Option<Asked>> {
        let Some(focus) = options.focus else {
            return Ok(None);
        };
        let place = request.place.as_ref();
        let place = place.filter(|place| !request.linked && request.beside.as_ref() != Some(place));
        let beside = request.beside.iter().chain(place);
        let is_an_area = area_named(state, options, request, Beside::Town, typed_places)?.is_some();
        for words in beside {
            let wanted = &request.wanted;
            let called = of_a_place_named(
                state,
                options,
                said,
                PlaceWords { words, is_an_area },
                focus,
                wanted,
                typed_places,
            )?;
            if !called.is_empty() {
                return Ok(Some(Asked {
                    request: request.clone(),
                    focus,
                    called,
                }));
            }
        }
        Ok(None)
    };
    let placed = |request: categories::Request, beside: Beside| -> Result<Option<Asked>> {
        let beside = if request.place_is_a_town {
            Beside::Town
        } else {
            beside
        };
        let found = if request.place.is_none() {
            options.focus
        } else {
            area_named(state, options, &request, beside, typed_places)?.filter(|at| {
                !said.here
                    || options.focus.is_some_and(|focus| {
                        haversine_m(focus[0], focus[1], at[0], at[1]) <= BIAS_RADIUS_M
                    })
            })
        };
        Ok(found.map(|focus| Asked {
            request,
            focus,
            called: Vec::new(),
        }))
    };
    let query = &options.query;
    let read = asks::read(query);
    let mut listed = categories::of_requests(query, &|words| categories::wanted(words, said));
    listed.retain(|request| {
        request.wanted.here || !asks::read(&request.words).is_surely_not(&request.wanted.steps)
    });
    if listed.is_empty() {
        listed.extend(surely_misspelt(
            state,
            options,
            said,
            named,
            typed_places.request(),
        )?);
    }
    let named_so = named_beside_its_kind(state, options, said, &listed, typed_places)?;
    if let Some(asked) = named_so {
        return Ok(Some(asked));
    }
    let mut wider = None;
    let mut listed_beside_a_place = Vec::new();
    for request in listed {
        let words = request.place.as_ref().filter(|_| !request.linked);
        let beside = words.map_or_else(Vec::new, |words| {
            categories::wanted(words, said).map_or_else(
                || kind_typo(words, |_| true).into_iter().collect(),
                |wanted| wanted.steps,
            )
        });
        if beside.is_empty() {
            listed_beside_a_place.push(request);
            continue;
        }
        if let Some(words) = words.filter(|words| categories::wanted(words, said).is_none()) {
            if let Some(asked) = branded(&request)? {
                return Ok(Some(asked));
            }
            if place_named(state, options, words, Beside::Town, typed_places)?.is_some() {
                listed_beside_a_place.push(request);
                continue;
            }
        }
        let asked = &request.wanted.steps;
        for steps in [
            categories::both(&beside, asked),
            categories::both(asked, &beside),
        ] {
            let request = guess(search_key(query).unwrap_or_default(), steps);
            let found = match options.focus {
                Some(focus) => is_near(
                    state,
                    options,
                    &request.wanted.steps,
                    focus,
                    typed_places.request(),
                )?,
                None => false,
            };
            if found {
                return placed(request, Beside::Town);
            }
        }
        if let Some(words) = words
            && is_a_town_meant(state, options, words, said)?
        {
            listed_beside_a_place.push(request);
            continue;
        }
        if let Some(asked) = branded(&request)? {
            return Ok(Some(asked));
        }
        wider.get_or_insert_with(|| guess(request.words, request.wanted.steps));
    }
    let listed = listed_beside_a_place;
    let typed = Typed::of(query);
    let is_a_name_here = named.iter().any(|hit| typed.are_all_in_name(hit));
    let (of_an_area, of_brands) = of_a_brand_beside(state, options, said, named, typed_places)?;
    if of_an_area.is_some() {
        return Ok(of_an_area);
    }
    for request in &listed {
        if let Some(asked) = branded(request)? {
            return Ok(Some(asked));
        }
        let kinds = request.wanted.steps.concat();
        let beside_the_kind = of_brands.iter().find(|asked| {
            let of_kind = |hit| crate::search::is_of_kinds(hit, &kinds);
            asked.request.place.as_ref() == Some(&request.words) && asked.called.iter().any(of_kind)
        });
        if let Some(asked) = beside_the_kind {
            return Ok(Some(Asked {
                request: request.clone(),
                focus: asked.focus,
                called: asked.called.clone(),
            }));
        }
    }
    if let Some(request) = listed.first()
        && let Some(asked) = placed(
            request.clone(),
            match request.linked {
                _ if is_a_name_here && read.is_surely_not(&request.wanted.steps) => Beside::Town,
                true => Beside::Anywhere,
                false => Beside::TownOrKnown,
            },
        )?
    {
        return Ok(Some(asked));
    }
    let steps = read.steps();
    let is_no_guess = |hit| {
        let is_near = options.focus.is_some_and(|focus| is_near_to(hit, focus));
        let is_no_such_kind = || !crate::search::is_of_kinds(hit, &steps.concat());
        is_called_so_and_is_no(hit, query, &steps)
            || (is_near
                && !read.is_sure()
                && crate::search::name_nearly_has(&hit.record.name, query))
            || (is_near && typed.words.len() > 1 && typed.are_all_in_name(hit) && is_no_such_kind())
            || typed.is_a_road_as(hit)
    };
    if !typos || is_known_as(state, options.focus, named, query)? || named.iter().any(is_no_guess) {
        return Ok(None);
    }
    let kinds = read.steps().concat();
    let beside_no_place = |asked: &Asked| {
        let place = asked.request.place.as_deref();
        place.is_none_or(|place| !asks::read(place).is_somewhere())
            && asked
                .called
                .iter()
                .any(|hit| crate::search::is_of_kinds(hit, &kinds))
    };
    if let Some(asked) = of_brands.into_iter().find(beside_no_place) {
        return Ok(Some(asked));
    }

    let ending = categories::becoming(query, said, read.weights(), PHRASES_TRIED);
    if !ending.is_empty() {
        let steps = ending.into_iter().flat_map(|phrase| phrase.wanted.steps);
        let request = categories::Request {
            words: search_key(query).unwrap_or_default(),
            wanted: Wanted {
                steps: steps.collect(),
                here: false,
            },
            place: None,
            beside: None,
            linked: false,
            place_is_a_town: false,
            whole: false,
        };
        return placed(request, Beside::Town);
    }
    let misspelt = categories::of_request(query, &|words| {
        kind_typo(words, |_| true).map(|kinds| unsure(vec![kinds]))
    })
    .filter(|request| !is_half_a_name(&request.words, named, options.focus))
    .map(|request| categories::Request {
        whole: false,
        ..request
    });
    if let Some(request) = misspelt.clone().filter(|request| request.place.is_some()) {
        if let Some(asked) = branded(&request)? {
            return Ok(Some(asked));
        }
        if let Some(asked) = placed(request, Beside::Town)? {
            return Ok(Some(asked));
        }
    }
    let mut elsewhere = false;
    let mut parts = Vec::new();
    let splits = categories::splits(query);
    for split in &splits {
        if names_an_area_or_street(state, named, &split.what)?
            && (asks::read(&split.what).is_sure()
                || place_named(state, options, &split.place, Beside::Town, typed_places)?.is_some())
        {
            return Ok(None);
        }
    }
    for split in splits {
        let what = asks::read(&split.what);
        if !what.is_sure() {
            continue;
        }
        let place = asks::read(&split.place);
        elsewhere |= place.is_somewhere() || (split.linked && !place.is_sure());
        let is_linked = split.linked;
        let request = guess_beside(split, what.steps());
        if let Some(asked) = branded(&request)? {
            return Ok(Some(asked));
        }
        let beside = if is_linked {
            Beside::Anywhere
        } else {
            Beside::Town
        };
        if let Some(asked) = placed(request.clone(), beside)? {
            return Ok(Some(asked));
        }
        parts.push(request);
    }
    let is_named_so = |request: &categories::Request| {
        let kinds = request.wanted.steps.concat();
        let place = request.place.as_deref();
        place.is_some_and(categories::is_in_no_phrase)
            && named.iter().any(|hit| {
                crate::search::name_has(&hit.record.name, query)
                    && crate::search::is_of_kinds(hit, &kinds)
            })
    };
    if listed.first().is_some_and(is_named_so) {
        return Ok(None);
    }
    let beside_the_unknown = listed.first().cloned().filter(|request| {
        let place = request.place.as_deref();
        !elsewhere && place.is_some_and(|place| !asks::read(place).is_somewhere())
    });
    let of_a_part = parts
        .into_iter()
        .chain(misspelt.clone())
        .chain(listed.into_iter().rev())
        .max_by_key(|request| request.words.split_whitespace().count());
    let guessed = misspelt
        .filter(|request| request.place.is_none() && !read.is_surely_not(&request.wanted.steps))
        .or_else(|| {
            let words = search_key(query).filter(|_| read.is_likely());
            words.map(|words| guess(words, read.steps()))
        });
    let request = if elsewhere && !said.here {
        None
    } else if guessed.is_some()
        && !may_mean_an_area(state, options, said, named, typed_places.request())?
    {
        guessed
    } else if said.here {
        of_a_part.or(wider)
    } else {
        wider
    };
    let Some((request, focus)) = request.zip(options.focus) else {
        return match beside_the_unknown {
            Some(request) => placed(request, Beside::Anywhere),
            None => Ok(None),
        };
    };
    let before_the_last = query.trim_end().rsplit_once(char::is_whitespace);
    let called = match before_the_last {
        Some((words, _)) => {
            let wanted = &request.wanted;
            let is_an_area =
                place_named(state, options, words, Beside::Town, typed_places)?.is_some();
            of_a_place_named(
                state,
                options,
                said,
                PlaceWords { words, is_an_area },
                focus,
                wanted,
                typed_places,
            )?
        }
        None => Vec::new(),
    };
    Ok(Some(Asked {
        request: categories::Request {
            place: None,
            ..request
        },
        focus,
        called,
    }))
}

fn nearby(hits: &[TextSearchHit], focus: [f64; 2]) -> impl Iterator<Item = &TextSearchHit> {
    hits.iter().filter(move |hit| is_near_to(hit, focus))
}

fn is_near_to(hit: &TextSearchHit, [lon, lat]: [f64; 2]) -> bool {
    hit.record
        .point
        .is_some_and(|point| haversine_m(lon, lat, point.lon, point.lat) <= BIAS_RADIUS_M)
}

fn is_street_or_address(hit: &TextSearchHit) -> bool {
    let layers = [Layer::Street, Layer::Address, Layer::Interpolation];
    layers
        .iter()
        .any(|layer| hit.record.layer == layer.as_str())
}

fn is_called(name: &str, words: &[String]) -> bool {
    let spelt = search_key(name).map(|key| key.replace(' ', ""));
    name_starts_as(name, words, false)
        || (!words.is_empty() && spelt.is_some_and(|spelt| spelt.starts_with(&words.concat())))
}

fn may_be_typing(hit: &TextSearchHit, words: &[String]) -> bool {
    let street = hit.record.address.street.as_deref();
    [Some(hit.record.name.as_str()), street]
        .into_iter()
        .flatten()
        .any(|name| is_called(name, words))
}

fn is_wholly_named(hits: &[TextSearchHit], typed: &str) -> bool {
    let said = hits.iter().filter(|hit| says_name(typed, hit));
    explained(typed, said, LastWord::MayBeBegun)
}

fn names_an_area_or_street(state: &AppState, hits: &[TextSearchHit], words: &str) -> Result<bool> {
    let Some(key) = search_key(words) else {
        return Ok(false);
    };
    let is_named = |name: &String| search_key(name).as_ref() == Some(&key);
    for hit in hits {
        if hit.record.layer != Layer::Poi.as_str() && is_named(&hit.record.name)
            || hit.record.address.street.as_ref().is_some_and(is_named)
            || area_names(state, hit)?.contains(&key)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn area_names(state: &AppState, hit: &TextSearchHit) -> Result<Arc<[String]>> {
    if hit.record.layer == Layer::Poi.as_str() || is_street_or_address(hit) {
        return Ok(Arc::default());
    }
    state.searcher.own_names(hit.record_id)
}

fn is_typed_as(state: &AppState, hit: &TextSearchHit, words: &[String]) -> Result<bool> {
    Ok(may_be_typing(hit, words)
        || area_names(state, hit)?
            .iter()
            .any(|name| is_called(name, words)))
}

fn known_from(
    state: &AppState,
    hit: &TextSearchHit,
    focus: Option<[f64; 2]>,
    said: &Said,
) -> Result<Option<KnownFrom>> {
    let country = said
        .country
        .as_deref()
        .and_then(crate::country::CountryCode::parse);
    state.searcher.known_from(hit, focus, country)
}

fn settlements_known_as(
    state: &AppState,
    options: &TextAutocompleteOptions,
    said: &Said,
) -> Result<Vec<(TextSearchHit, KnownFrom)>> {
    let limit = effective_autocomplete_limit(options.limit);
    let mut known = Vec::new();
    for hit in state.searcher.settlements_called(options, limit)? {
        if let Some(from) = known_from(state, &hit, options.focus, said)? {
            known.push((hit, from));
        }
    }
    Ok(known)
}

fn names_told_there(state: &AppState, hit: &TextSearchHit, said: &Said) -> Result<Vec<String>> {
    if said.languages.is_empty() {
        return Ok(area_names(state, hit)?.to_vec());
    }
    let told = said.languages.iter();
    let told = told.filter_map(|language| state.pack.language_name_as(hit.record_id, language));
    let told = told.map(|(_, name)| name);
    let named = std::iter::once(hit.record.name.as_str()).chain(told);
    Ok(named.filter_map(search_key).collect())
}

fn is_begun_or_misspelt(
    state: &AppState,
    hit: &TextSearchHit,
    said: &Said,
    words: &[String],
) -> Result<bool> {
    let is_near = |name: &String| crate::search::name_starts_as(name, words, true);
    let is_whole = |name: &String| autocomplete_tokens(name).concat() == words.concat();
    Ok(area_names(state, hit)?.iter().any(is_whole)
        || names_told_there(state, hit, said)?.iter().any(is_near))
}

fn may_mean_an_area(
    state: &AppState,
    options: &TextAutocompleteOptions,
    said: &Said,
    named: &[TextSearchHit],
    request: &crate::search::Request,
) -> Result<bool> {
    let words = autocomplete_tokens(&options.query);
    let is_meant = |hit: &TextSearchHit| -> Result<bool> {
        Ok(is_begun_or_misspelt(state, hit, said, &words)?
            && known_from(state, hit, options.focus, said)?.is_some())
    };
    for hit in named {
        if is_meant(hit)? {
            return Ok(true);
        }
    }
    for hit in state.searcher.famed_settlements(options, request)? {
        if is_meant(&hit)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn is_a_town_meant(
    state: &AppState,
    options: &TextAutocompleteOptions,
    words: &str,
    said: &Said,
) -> Result<bool> {
    let asked = TextAutocompleteOptions {
        query: words.to_owned(),
        ..options.clone()
    };
    for (hit, from) in settlements_known_as(state, &asked, said)? {
        if from != KnownFrom::Afar && is_a_town_called(state, &hit, words, said)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn is_a_town_called(state: &AppState, hit: &TextSearchHit, key: &str, said: &Said) -> Result<bool> {
    if !state.searcher.is_at_least_a("town", hit)? {
        return Ok(false);
    }
    let told = names_told_there(state, hit, said)?;
    Ok(told.iter().any(|name| name == key))
}

fn is_branded(hit: &TextSearchHit, words: &[String]) -> bool {
    hit.record
        .brand
        .as_ref()
        .is_some_and(|brand| is_called(&brand.name, words) || is_called(&hit.record.name, words))
}

fn is_signed_as(hit: &TextSearchHit, query: &str) -> bool {
    let signed = |text: &str| {
        let bare = |c: &char| !c.is_whitespace();
        text.contains(AND_SIGNS).then(|| {
            text.chars()
                .filter(bare)
                .flat_map(char::to_lowercase)
                .collect::<String>()
        })
    };
    signed(query)
        .is_some_and(|query| names_of(hit).any(|name| signed(name).as_ref() == Some(&query)))
}

fn is_wholly_called(hit: &TextSearchHit, words: &[String]) -> bool {
    names_of(hit).any(|name| autocomplete_tokens(name).concat() == words.concat())
}

fn names_of(hit: &TextSearchHit) -> impl Iterator<Item = &str> {
    let brand = hit.record.brand.as_ref().map(|brand| brand.name.as_str());
    [Some(hit.record.name.as_str()), brand]
        .into_iter()
        .flatten()
}

fn words_and_pairs(name: &str) -> Vec<String> {
    let mut words = autocomplete_tokens(name);
    let pairs = words.windows(2).map(<[String]>::concat);
    let pairs = pairs.collect::<Vec<_>>();
    words.extend(pairs);
    words
}

struct Typed {
    words: Vec<String>,
    is_unfinished: bool,
}

impl Typed {
    fn of(query: &str) -> Self {
        Self {
            words: autocomplete_tokens(query),
            is_unfinished: !query.ends_with(char::is_whitespace),
        }
    }

    fn begins(&self, at: usize, own: &[String]) -> bool {
        let word = &self.words[at];
        let is_last = self.is_unfinished && at + 1 == self.words.len();
        own.iter()
            .any(|own| own == word || (is_last && own.starts_with(word.as_str())))
    }

    fn is_in_name(&self, at: usize, hit: &TextSearchHit) -> bool {
        names_of(hit).any(|name| {
            crate::search::name_nearly_has(name, &self.words[at])
                || self.begins(at, &words_and_pairs(name))
        })
    }

    fn are_all_said(&self, hit: &TextSearchHit) -> bool {
        self.words.len() > 1
            && (0..self.words.len()).all(|at| self.is_in_name(at, hit) || self.is_around(at, hit))
    }

    fn is_a_road_as(&self, hit: &TextSearchHit) -> bool {
        is_street_or_address(hit) && self.names_the_road_of(hit)
    }

    fn names_the_road_of(&self, hit: &TextSearchHit) -> bool {
        let road = hit.record.address.street.as_deref();
        let road = road.unwrap_or(&hit.record.name);
        let own = words_and_pairs(road);
        let is_of_the_road = |at: &usize| {
            self.begins(*at, &own) || crate::search::name_nearly_has(road, &self.words[*at])
        };
        let typed = (0..self.words.len()).filter(is_of_the_road).count();
        typed >= autocomplete_tokens(road).len() && self.are_all_said(hit)
    }

    fn unsaid_to_the_letter(&self, hit: &TextSearchHit) -> usize {
        let own = names_of(hit).flat_map(words_and_pairs).collect::<Vec<_>>();
        let is_said = |at: &usize| self.begins(*at, &own) || self.is_around(*at, hit);
        (0..self.words.len()).filter(|at| !is_said(at)).count()
    }

    fn least_unsaid<'h>(&self, hits: impl IntoIterator<Item = &'h TextSearchHit>) -> usize {
        let unsaid = hits.into_iter().map(|hit| self.unsaid_to_the_letter(hit));
        unsaid.min().unwrap_or(usize::MAX)
    }

    fn are_all_in_name(&self, hit: &TextSearchHit) -> bool {
        !self.words.is_empty()
            && names_of(hit).any(|name| {
                let own = words_and_pairs(name);
                (0..self.words.len()).all(|at| self.begins(at, &own))
            })
    }

    fn is_around(&self, at: usize, hit: &TextSearchHit) -> bool {
        let label = hit.record.label.strip_prefix(hit.record.name.as_str());
        let street = hit.record.address.street.as_deref();
        [label, street]
            .into_iter()
            .flatten()
            .any(|around| self.begins(at, &autocomplete_tokens(around)))
    }

    fn is_the_name_of(
        &self,
        hit: &TextSearchHit,
        said: &Said,
        is_near: bool,
        kind_words: &[String],
    ) -> bool {
        if hit.record.layer != Layer::Poi.as_str() {
            return false;
        }
        let is_whole = autocomplete_tokens(&hit.record.name).len() <= self.words.len();
        let all = 0..self.words.len();
        if is_near && is_whole && all.clone().all(|at| self.is_in_name(at, hit)) {
            return true;
        }
        let (place, mut own) = all.partition::<Vec<_>, _>(|&at| self.is_around(at, hit));
        own.retain(|&at| self.is_in_name(at, hit) || !kind_words.contains(&self.words[at]));
        let own_words = own.iter().map(|&at| self.words[at].as_str());
        let own_words = own_words.collect::<Vec<_>>().join(" ");
        if !long_enough_for_a_kind(&own_words)
            || !own.iter().all(|&at| self.is_in_name(at, hit))
            || categories::wanted(&own_words, said).is_some()
        {
            return false;
        }
        let is_whole = is_whole || hit.record.brand.is_some();
        let names_it_beside_a_kind = || {
            categories::splits(&own_words).iter().any(|split| {
                categories::wanted(&split.what, said).is_some_and(|wanted| wanted.here)
                    && categories::wanted(&split.place, said).is_none()
                    && !asks::read(&split.place).is_sure()
            })
        };
        !asks::read(&own_words).is_sure()
            || (is_whole && (is_near || !place.is_empty()))
            || names_it_beside_a_kind()
    }
}

fn of_a_name(
    state: &AppState,
    options: &TextAutocompleteOptions,
    words: &str,
    focus: [f64; 2],
    request: &crate::search::Request,
) -> Result<Vec<TextSearchHit>> {
    let asked = TextAutocompleteOptions {
        query: words.to_owned(),
        focus: Some(focus),
        ..options.clone()
    };
    let typed = state
        .searcher
        .typed_places_within(&asked.query, &asked.countries, request)?;
    let tokens = autocomplete_tokens(words);
    let mut hits = pois_as_typed(state, &asked, &typed)?;
    hits.retain(|hit| {
        is_just_called(hit, words) || (hit.record.brand.is_some() && is_wholly_called(hit, &tokens))
    });
    Ok(nearby(&hits, focus).cloned().collect())
}

fn just_called(
    state: &AppState,
    options: &TextAutocompleteOptions,
    words: &str,
    kinds: &[Kind],
    focus: [f64; 2],
    request: &crate::search::Request,
) -> Result<Vec<TextSearchHit>> {
    let Some(name) = categories::without_joining_words(words) else {
        return Ok(Vec::new());
    };
    let called = |around| -> Result<Vec<TextSearchHit>> {
        let limit = crate::search::MAX_AUTOCOMPLETE_LIMIT;
        let (countries, bbox) = (&options.countries, options.bbox);
        let places = &state.places;
        let asked = OfKinds {
            kinds,
            name: &name,
            around,
            limit,
        };
        let mut hits = places.of_kinds(asked, countries, bbox, request)?;
        hits.retain(|hit| is_just_called(hit, words));
        Ok(hits)
    };
    let near = called(Some((focus, BIAS_RADIUS_M)))?;
    if near.is_empty() && categories::is_in_no_phrase(words) {
        return called(None);
    }
    Ok(near)
}

fn looked_around(
    state: &AppState,
    options: &TextAutocompleteOptions,
    request: &categories::Request,
    focus: [f64; 2],
    typed_places: &TypedPlaces<'_>,
) -> Result<Vec<TextSearchHit>> {
    let Some(words) = &request.place else {
        return Ok(Vec::new());
    };
    if area_named(state, options, request, Beside::Town, typed_places)?.is_some() {
        return Ok(Vec::new());
    }
    let asked = TextAutocompleteOptions {
        query: words.clone(),
        focus: Some(focus),
        ..options.clone()
    };
    let typed = state.searcher.typed_places_within(
        &asked.query,
        &asked.countries,
        typed_places.request(),
    )?;
    let mut hits = pois_as_typed(state, &asked, &typed)?;
    hits.retain(|hit| is_near_to(hit, focus) && is_just_called(hit, words));
    Ok(hits)
}

fn of_a_known_name(state: &AppState, hits: Vec<TextSearchHit>) -> Result<Vec<TextSearchHit>> {
    let mut known = Vec::new();
    for hit in hits {
        let prominence = state.pack.records().prominence(hit.record_id)?;
        if hit.record.brand.is_some() || prominence.is_some_and(|prominence| prominence.linked) {
            known.push(hit);
        }
    }
    Ok(known)
}

fn named_beside_its_kind(
    state: &AppState,
    options: &TextAutocompleteOptions,
    said: &Said,
    listed: &[categories::Request],
    typed_places: &TypedPlaces<'_>,
) -> Result<Option<Asked>> {
    let Some(focus) = options.focus.filter(|_| !said.here) else {
        return Ok(None);
    };
    let mut named = listed
        .iter()
        .filter_map(|request| Some((request.place.as_deref()?, request)))
        .collect::<Vec<_>>();
    named.sort_by_key(|(place, _)| std::cmp::Reverse(place.split(' ').count()));
    for (place, request) in named {
        let is_a_kind = !categories::is_in_no_phrase(place)
            && (!place.contains(' ') || categories::wanted(place, said).is_some());
        let kinds = request.wanted.steps.concat();
        let mut called = just_called(state, options, place, &kinds, focus, typed_places.request())?;
        if is_a_kind {
            called = of_a_known_name(state, called)?;
        }
        if called.is_empty() {
            continue;
        }
        let area = area_named(state, options, request, Beside::Town, typed_places)?;
        if let Some(area) = area {
            called = nearby(&called, area).cloned().collect();
        }
        if !called.is_empty() {
            let focus = area.unwrap_or(focus);
            let mut branches = of_a_name(state, options, place, focus, typed_places.request())?;
            branches.retain(|hit| hit.record.brand.is_some());
            called.extend(branches);
            return Ok(Some(Asked {
                request: request.clone(),
                focus,
                called,
            }));
        }
    }
    Ok(None)
}

#[derive(Clone, Copy)]
struct PlaceWords<'a> {
    words: &'a str,
    is_an_area: bool,
}

fn of_a_place_named(
    state: &AppState,
    options: &TextAutocompleteOptions,
    said: &Said,
    PlaceWords { words, is_an_area }: PlaceWords<'_>,
    focus: [f64; 2],
    wanted: &Wanted,
    typed_places: &TypedPlaces<'_>,
) -> Result<Vec<TextSearchHit>> {
    let asked = TextAutocompleteOptions {
        query: words.to_owned(),
        ..options.clone()
    };
    let typed = state.searcher.typed_places_within(
        &asked.query,
        &asked.countries,
        typed_places.request(),
    )?;
    let hits = pois_as_typed(state, &asked, &typed)?;
    let tokens = autocomplete_tokens(words);
    let kinds = wanted.steps.iter().flatten().copied().collect::<Vec<_>>();
    let food = categories::presets_for_word("food");
    let eats = kinds
        .iter()
        .any(|kind| kind.is_cuisine() || food.contains(&kind.category));
    let is_of_the_kind = |hit: &TextSearchHit| crate::search::is_of_kinds(hit, &kinds);
    let sells = |hit: &TextSearchHit| {
        let category = hit.record.category.as_deref().unwrap_or_default();
        is_of_the_kind(hit) || (eats && categories::holds(&food, category))
    };
    let long_enough = long_enough_for_a_kind(words);
    let may_be_a_name = long_enough && !is_an_area && categories::wanted(words, said).is_none();
    let is_a_word_apart = tokens.len() > 1 || categories::is_in_no_phrase(words);
    let is_unsure = !asks::read(words).is_sure();
    let has_words = |hit: &TextSearchHit| {
        let name = &hit.record.name;
        crate::search::name_has(name, words)
            || (is_unsure && crate::search::name_nearly_has(name, words))
    };
    let known_here = || -> Result<bool> {
        let known = Some(OfPois::Linked);
        let at = state
            .places
            .place_point(words, Some(focus), known, typed_places)?;
        Ok(at.near.is_some())
    };
    let mut is_a_landmark = None;
    let mut called = Vec::new();
    for hit in nearby(&hits, focus) {
        let mut is_so_named = may_be_a_name && is_wholly_called(hit, &tokens);
        let brand = hit.record.brand.as_ref();
        let is_a_branch = brand.is_some_and(|brand| is_called(&brand.name, &tokens));
        if is_so_named && !is_a_branch && !sells(hit) {
            is_so_named = is_a_word_apart
                && !match is_a_landmark {
                    Some(told) => told,
                    None => *is_a_landmark.insert(known_here()?),
                };
        }
        let is_one_so_named = may_be_a_name && has_words(hit) && is_of_the_kind(hit);
        let is_called = if long_enough {
            is_branded(hit, &tokens)
        } else {
            is_wholly_called(hit, &tokens)
        };
        if is_so_named || is_one_so_named || (is_called && sells(hit)) {
            called.push(hit.clone());
        }
    }
    Ok(called)
}

fn as_meant(
    state: &AppState,
    options: &TextAutocompleteOptions,
    said: &mut Said,
    request: &crate::search::Request,
) -> Result<Option<String>> {
    let signed = with_the_sign(state, options, said, request)?;
    let is_signed = signed.is_some();
    let options = TextAutocompleteOptions {
        query: signed.unwrap_or_else(|| options.query.clone()),
        ..options.clone()
    };
    let left = read_past(state, &options, said, request)?;
    Ok(left
        .map(|words| as_typed(&options.query, words))
        .or_else(|| is_signed.then_some(options.query)))
}

fn as_typed(query: &str, words: String) -> String {
    let typed = query.split_whitespace().collect::<Vec<_>>();
    let is_left = |run: &String| search_key(run).as_ref() == Some(&words);
    let mut runs = (1..=typed.len()).rev().flat_map(|size| typed.windows(size));
    let run = runs.find_map(|run| Some(run.join(" ")).filter(is_left));
    run.unwrap_or(words)
}

const AND_SIGNS: [char; 3] = ['&', '+', '＆'];

fn with_the_sign(
    state: &AppState,
    options: &TextAutocompleteOptions,
    said: &Said,
    request: &crate::search::Request,
) -> Result<Option<String>> {
    let query = options.query.as_str();
    let mut words = query.split_whitespace().collect::<Vec<_>>();
    let ands = (1..words.len()).filter(|&at| categories::is_and(words[at], said));
    let ands = ands.collect::<Vec<_>>();
    if ands.is_empty() || categories::wanted(&search_key(query).unwrap_or_default(), said).is_some()
    {
        return Ok(None);
    }
    let mut signed = false;
    for at in ands {
        let sides = [Some(words[at - 1]), words.get(at + 1).copied()];
        let beside = sides.into_iter().flatten().collect::<Vec<_>>().join(" ");
        let mut without = words.clone();
        without.remove(at);
        let being_typed = at + 2 == words.len() && !query.ends_with(char::is_whitespace);
        let [before, after] = sides.map(|side| autocomplete_tokens(side.unwrap_or_default()));
        let is_signed = |name: &str| {
            let parts = name.split(AND_SIGNS).map(autocomplete_tokens);
            let parts = parts.collect::<Vec<_>>();
            parts.windows(2).any(|parts| {
                let ends = (0..parts[0].len()).any(|at| parts[0][at..].concat() == before.concat());
                let opens = (0..=parts[1].len()).any(|to| {
                    let words = parts[1][..to].concat();
                    words == after.concat() || (being_typed && words.starts_with(&after.concat()))
                });
                ends && opens
            })
        };
        if before.is_empty() {
            continue;
        }
        for query in [beside, without.join(" ")] {
            let asked = TextAutocompleteOptions {
                query,
                ..options.clone()
            };
            let typed =
                state
                    .searcher
                    .typed_places_within(&asked.query, &asked.countries, request)?;
            let named = pois_as_typed(state, &asked, &typed)?;
            if named.iter().any(|hit| {
                let brand = hit.record.brand.as_ref();
                is_signed(&hit.record.name) || brand.is_some_and(|brand| is_signed(&brand.name))
            }) {
                if !names_an_area_with(
                    state,
                    options,
                    &words[at - 1..=(at + 1).min(words.len() - 1)],
                    request,
                )? {
                    words[at] = "&";
                    signed = true;
                }
                break;
            }
        }
    }
    let open = if query.ends_with(char::is_whitespace) {
        " "
    } else {
        ""
    };
    Ok(signed.then(|| words.join(" ") + open))
}

fn names_an_area_with(
    state: &AppState,
    options: &TextAutocompleteOptions,
    words: &[&str],
    request: &crate::search::Request,
) -> Result<bool> {
    let asked = TextAutocompleteOptions {
        query: words.join(" "),
        ..options.clone()
    };
    let typed = state
        .searcher
        .typed_places_within(&asked.query, &asked.countries, request)?;
    let tokens = autocomplete_tokens(&asked.query);
    for hit in state.searcher.autocomplete_candidates(&asked, &typed)? {
        let mut names = area_names(state, &hit)?.to_vec().into_iter();
        if names.any(|name| {
            crate::search::name_starts_as(&name, &tokens, false)
                || crate::search::name_has(&name, &asked.query)
        }) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn read_past(
    state: &AppState,
    options: &TextAutocompleteOptions,
    said: &mut Said,
    request: &crate::search::Request,
) -> Result<Option<String>> {
    let mut readings = categories::plainer(&options.query, said);
    if readings.iter().any(|reading| reading.half_typed)
        && !categories::becoming(&options.query, said, &Weights::default(), 1).is_empty()
    {
        readings.retain(|reading| !reading.half_typed);
    }
    if readings.is_empty()
        || categories::wanted(&search_key(&options.query).unwrap_or_default(), said).is_some()
        || state.searcher.place_only(options, true, request)?.is_some()
        || !state.searcher.postcode_reading(options)?.is_empty()
        || !state.searcher.place_in_area(options, request)?.is_empty()
    {
        return Ok(None);
    }
    let read = |query: &str| -> Result<(Vec<TextSearchHit>, TypedPlaces<'_>)> {
        let options = TextAutocompleteOptions {
            query: query.to_owned(),
            ..options.clone()
        };
        let typed =
            state
                .searcher
                .typed_places_within(&options.query, &options.countries, request)?;
        let hits = named_as_typed(state, &options, &typed)?;
        Ok((hits, typed))
    };
    let (named, typed) = read(&options.query)?;
    let addressed = named
        .first()
        .is_some_and(|hit| hit.features.number == Some(true));
    let tokens = autocomplete_tokens(&options.query);
    let being_typed = options
        .focus
        .is_some_and(|focus| nearby(&named, focus).any(|hit| may_be_typing(hit, &tokens)));
    if addressed || being_typed || is_named(&named, &options.query) {
        return Ok(None);
    }
    let asked = categories::of_request(&options.query, &|words| categories::wanted(words, said));
    if let Some(asked) = asked.filter(|asked| asked.place_is_a_town)
        && area_named(state, options, &asked, Beside::Town, &typed)?.is_some()
    {
        return Ok(None);
    }
    readings.retain(|reading| {
        let asks = || categories::wanted(&reading.words, said).is_some();
        if reading.half_typed && !long_enough_for_a_kind(&reading.words) {
            return asks();
        }
        named.is_empty() || (!reading.may_be_named && (!reading.half_typed || asks()))
    });
    let mut searched = BTreeMap::<&str, Vec<TextSearchHit>>::new();
    for reading in &readings {
        let words = autocomplete_tokens(&reading.words);
        let is_name = |hit: &TextSearchHit| {
            if long_enough_for_a_kind(&reading.words) {
                is_called(&hit.record.name, &words) || is_branded(hit, &words)
            } else {
                is_wholly_called(hit, &words)
            }
        };
        let kind = categories::wanted(&reading.words, said).filter(|wanted| {
            !reading.about || !asks::read(&options.query).is_surely_not(&wanted.steps)
        });
        let asks = kind.is_some()
            || match options.focus {
                Some(focus) => {
                    let hits = match searched.entry(&reading.words) {
                        Entry::Occupied(known) => known.into_mut(),
                        Entry::Vacant(new) => new.insert(read(&reading.words)?.0),
                    };
                    nearby(hits, focus).any(is_name)
                }
                None => false,
            };
        if asks {
            said.here = reading.here;
            return Ok(Some(reading.words.clone()));
        }
    }
    for reading in readings.iter().filter(|reading| !reading.half_typed) {
        if reading.joined || !long_enough_for_a_kind(&reading.words) {
            continue;
        }
        let mut hits = match searched.remove(reading.words.as_str()) {
            Some(hits) => hits,
            None => read(&reading.words)?.0,
        };
        hits.retain(|hit| hit.record.layer == Layer::Poi.as_str());
        let is_unsure = !asks::read(&reading.words).is_sure();
        let is_nearly_named = |focus| {
            let nearly = |hit: &TextSearchHit| {
                crate::search::name_nearly_has(&hit.record.name, &reading.words)
            };
            nearby(&hits, focus).any(nearly)
        };
        if (is_unsure
            && (hits.iter().any(|hit| is_whole_name(hit, &reading.words))
                || (reading.here && options.focus.is_some_and(is_nearly_named))))
            || is_known_as(state, options.focus, &hits, &reading.words)?
        {
            said.here = reading.here;
            return Ok(Some(reading.words.clone()));
        }
    }
    let clearest = |words: &str| {
        let read = asks::read(words);
        read.best_first().next().map_or(0.0, |(_, share)| share)
    };
    let says_what = |reading: &&categories::Plainer| {
        let clearer = || clearest(&reading.words) > clearest(&options.query);
        !reading.joined
            && !reading.about
            && long_enough_for_a_kind(&reading.words)
            && (!reading.half_typed || clearer())
    };
    if let Some(last) = readings.iter().rfind(says_what) {
        said.here = last.here;
        let plainest = TextAutocompleteOptions {
            query: last.words.clone(),
            ..options.clone()
        };
        let typed =
            state
                .searcher
                .typed_places_within(&plainest.query, &plainest.countries, request)?;
        if request_and_where(state, &plainest, said, &[], true, &typed)?.is_some() {
            return Ok(Some(last.words.clone()));
        }
    }
    if named.is_empty() {
        for reading in &readings {
            let is_name = |hit: &TextSearchHit| {
                let is_a_brand = hit.record.brand.is_some();
                (is_a_brand || long_enough_for_a_kind(&reading.words))
                    && is_whole_name(hit, &reading.words)
            };
            if read(&reading.words)?.0.iter().any(is_name) {
                said.here = reading.here;
                return Ok(Some(reading.words.clone()));
            }
        }
    }
    Ok(None)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ByName {
    Whole,
    InATown,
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
) -> Result<(Vec<TextSearchHit>, Option<ByName>)> {
    let Some(key) = search_key(&options.query) else {
        return Ok((hits, None));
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
            return Ok((hits, Some(ByName::Whole)));
        }
    }
    if first_whole {
        return Ok((hits, None));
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
        return Ok((hits, None));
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
        return Ok((hits, None));
    }
    hits.retain(|hit| {
        !qualified
            .iter()
            .any(|match_| match_.record_id == hit.record_id)
    });
    qualified.extend(hits);
    qualified.truncate(limit);
    Ok((qualified, Some(ByName::InATown)))
}

fn is_near(
    state: &AppState,
    options: &TextAutocompleteOptions,
    steps: &[Vec<Kind>],
    focus: [f64; 2],
    request: &crate::search::Request,
) -> Result<bool> {
    let nearby = Some((focus, BIAS_RADIUS_M));
    let (countries, bbox) = (&options.countries, options.bbox);
    Ok(!pois_of_kinds(state, &steps.concat(), nearby, 1, countries, bbox, request)?.is_empty())
}

fn pois_of_kinds(
    state: &AppState,
    kinds: &[Kind],
    focus: Option<([f64; 2], f64)>,
    limit: usize,
    countries: &[String],
    bbox: Option<BoundingBox>,
    request: &crate::search::Request,
) -> Result<Vec<TextSearchHit>> {
    let count = state.places.count_of_kinds(kinds)?;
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
            kinds,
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
        None => state.places.of_kinds(
            OfKinds {
                kinds,
                name: "",
                around: focus,
                limit,
            },
            countries,
            bbox,
            request,
        ),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Beside {
    Town,
    TownOrKnown,
    Anywhere,
}

fn area_named(
    state: &AppState,
    options: &TextAutocompleteOptions,
    request: &categories::Request,
    beside: Beside,
    typed: &TypedPlaces<'_>,
) -> Result<Option<[f64; 2]>> {
    let places = request.places();
    for words in &places {
        if let Some(town) = place_named(state, options, words, Beside::Town, typed)? {
            return Ok(Some(town));
        }
    }
    if matches!(beside, Beside::Town) {
        return Ok(None);
    }
    for words in &places {
        let towns = state
            .searcher
            .place_point(words, options.focus, None, typed)?;
        if towns.called_so.is_some() {
            return Ok(towns.called_so);
        }
    }
    if let Some(words) = places.last()
        && let Some(known) = place_named(state, options, words, beside, typed)?
    {
        return Ok(Some(known));
    }
    for words in &places {
        if let Some(street) = street_named(state, options, words, typed.request())? {
            return Ok(Some(street));
        }
    }
    Ok(None)
}

fn street_named(
    state: &AppState,
    options: &TextAutocompleteOptions,
    words: &str,
    request: &crate::search::Request,
) -> Result<Option<[f64; 2]>> {
    let Some(focus) = options.focus.filter(|_| long_enough_for_a_kind(words)) else {
        return Ok(None);
    };
    let asked = TextAutocompleteOptions {
        query: words.to_owned(),
        ..options.clone()
    };
    let typed = state
        .searcher
        .typed_places_within(&asked.query, &asked.countries, request)?;
    let tokens = autocomplete_tokens(words);
    let hits = state.searcher.autocomplete_candidates(&asked, &typed)?;
    let on_it = nearby(&hits, focus)
        .filter(|hit| {
            let street = hit.record.address.street.as_deref();
            street.is_some_and(|street| autocomplete_tokens(street).starts_with(&tokens))
        })
        .filter_map(|hit| hit.record.point)
        .map(|point| [point.lon, point.lat]);
    let away = |at: &[f64; 2]| haversine_m(focus[0], focus[1], at[0], at[1]);
    Ok(on_it.min_by(|one, other| away(one).total_cmp(&away(other))))
}

fn place_named(
    state: &AppState,
    options: &TextAutocompleteOptions,
    words: &str,
    beside: Beside,
    typed: &TypedPlaces<'_>,
) -> Result<Option<[f64; 2]>> {
    let towns = state
        .searcher
        .place_point(words, options.focus, None, typed)?;
    if towns.around {
        return Ok(options.focus);
    }
    let without_a_caller = towns.called_so.filter(|_| options.focus.is_none());
    if let Some(point) = towns.near.or(towns.known_abroad).or(without_a_caller) {
        return Ok(Some(point));
    }
    let pois = match beside {
        Beside::Anywhere => OfPois::Any,
        Beside::TownOrKnown if long_enough_for_a_kind(words) => OfPois::Linked,
        Beside::TownOrKnown | Beside::Town => return Ok(None),
    };
    let pois = state
        .places
        .place_point(words, options.focus, Some(pois), typed)?;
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
                        ISO 3166-1 alpha-2 codes. A place in a territory with a \
                        code of its own is in both: `PR` and `US` each find San \
                        Juan. A code that is not two letters returns `400`. A \
                        code the Pack does not cover returns no results.",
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

    async fn listed(router: &Router, typed: &str) -> serde_json::Value {
        let query = serde_urlencoded::to_string([("q", typed)]).expect("query");
        get_ok(router, &format!("/places?{query}&limit=5")).await["features"].take()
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
    fn a_street_typed_with_its_town_spends_no_reads_on_a_chain_called_so() {
        let dir = TempDir::new("autocomplete-street-no-chain");
        let pack = dir.join("pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        let scenes = write_scenes(&mut writer);
        writer.finish().expect("finish");
        let state = state_for(&pack, true);
        let spent = |query: &str, focus| {
            let options = TextAutocompleteOptions {
                focus,
                ..TextAutocompleteOptions::new(query, 5)
            };
            let request = state.searcher.request();
            let typed = state
                .searcher
                .typed_places(query, &[], &request)
                .expect("typed places");
            let named = named_as_typed(&state, &options, &typed).expect("named");
            let before = request.read();
            let (beside_a_town, beside_the_unknown) =
                of_a_brand_beside(&state, &options, &Said::default(), &named, &typed)
                    .expect("chains");
            assert!(beside_a_town.is_none(), "{query:?} from {focus:?}");
            assert!(beside_the_unknown.is_empty(), "{query:?} from {focus:?}");
            request.read() - before
        };
        for Scene {
            street, town, at, ..
        } in scenes
        {
            for focus in [None, Some(at)] {
                for query in [format!("{street}, {town}"), format!("{town} {street}")] {
                    assert_eq!(spent(&query, focus), 0, "{query:?} from {focus:?}");
                }
                let unknown = format!("Quill Bee, {town}");
                assert!(spent(&unknown, focus) > 0, "{unknown:?} from {focus:?}");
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
                        let answer = places_answer(state, asked, &api::Languages::default())
                            .expect("answer");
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
    async fn a_place_typed_in_full_leads_a_house_whose_street_is_still_being_typed() {
        let named = [
            ("Vorkel", "in Street"),
            ("Воркел", "инская улица"),
            ("Βορκελ", "ίνου"),
            ("فوركل", "ين"),
            ("Vörkel", "straße"),
        ];
        let dir = TempDir::new("autocomplete-name-or-house");
        let pack = dir.join("pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        for (at, (begun, rest)) in (0_i64..).zip(named) {
            let lon = at as f64 * 10.0;
            let home = |id, street: &str, east| house(id, [lon + east, 20.0], address("7", street));
            for record in [
                home(at * 10 + 1, &format!("{begun}{rest}"), 0.001),
                home(at * 10 + 2, &format!("{begun} Quimb"), 0.002),
            ] {
                writer.add(&record.into(), None).expect("house");
            }
            for (id, near) in [(3, 0.03), (4, 0.01), (5, 0.02)] {
                let shop = poi(
                    at * 10 + id,
                    &format!("7-{begun}"),
                    "shop:convenience",
                    [lon + near, 20.0],
                );
                writer.add(&shop.into(), None).expect("shop");
            }
        }
        writer.finish().expect("finish");
        let router = build_router(state_for(&pack, true), None, None);
        for (at, (begun, rest)) in named.into_iter().enumerate() {
            let ask = async |typed: &str| {
                let focus = format!("{},20", at as f64 * 10.0);
                let query = serde_urlencoded::to_string([("q", typed), ("focus", &focus)]);
                let uri = format!("/autocomplete?{}", query.expect("query"));
                get_ok(&router, &uri).await["features"].take()
            };
            for typed in [format!("7-{begun}"), format!("7 {begun}").to_lowercase()] {
                let found = ask(&typed).await;
                let layers = (found.as_array().expect("features").iter())
                    .map(|row| row["properties"]["layer"].as_str().expect("layer"))
                    .collect::<Vec<_>>();
                assert_eq!(layers[..3], ["poi"; 3], "{typed}: {found}");
            }
            for typed in [format!("7 {begun}{rest}"), format!("7 {begun} Quimb")] {
                let found = ask(&typed).await;
                assert_eq!(
                    found[0]["properties"]["layer"], "address",
                    "{typed}: {found}"
                );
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
    async fn a_street_called_by_the_word_for_a_kind_is_listed_after_places_whose_names_begin_so() {
        const EVERY: usize = 211;
        let words = categories::strong_words_starting("")
            .filter(|word| (4..=12).contains(&word.chars().count()))
            .step_by(EVERY)
            .flat_map(|word| [word.to_string(), format!("Vosmaer {word}")])
            .collect::<Vec<_>>();
        let dir = TempDir::new("autocomplete-street-called-by-a-kind");
        let pack = dir.join("pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        let mut ids = 1..;
        let spot = |at: usize| [(at % 12) as f64 * 10.0, (at / 12) as f64 * 5.0];
        for (at, word) in words.iter().enumerate() {
            let [lon, lat] = spot(at);
            let mut id = || ids.next().expect("an id");
            let mut records = vec![street_called(id(), word, [lon + 0.02, lat])];
            for step in 1..=9 {
                let name = format!("{word} Quimb {step}");
                let beside = [lon + f64::from(step) * 0.001, lat];
                records.push(poi(id(), &name, "office:association", beside).into());
            }
            for record in records {
                writer.add(&record, None).expect("record");
            }
        }
        writer.finish().expect("finish");
        let router = build_router(state_for(&pack, true), None, None);
        let (mut kinds, mut names) = (0, 0);
        for (at, word) in words.iter().enumerate() {
            let [lon, lat] = spot(at);
            let focus = format!("{lon},{lat}");
            let query = serde_urlencoded::to_string([("q", word), ("focus", &focus)]);
            let path = format!("/autocomplete?{}&limit=8", query.expect("query"));
            let found = get_ok(&router, &path).await["features"].take();
            let rows = found.as_array().expect("features");
            let street = rows
                .iter()
                .position(|row| row["properties"]["layer"] == "street");
            let (row, seen) = if categories::is_listed_here(word, &Said::default()) {
                (7, &mut kinds)
            } else {
                (0, &mut names)
            };
            *seen += 1;
            assert_eq!(street, Some(row), "{word:?}: {rows:?}");
        }
        assert!(kinds > 5 && names > 5, "{kinds} kinds and {names} names");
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
        assert!(kind_typo("parklaan", |_| true).is_some());
        for Scene { town, at, .. } in scenes {
            let query = serde_urlencoded::to_string([
                ("q", format!("parkng, {town}")),
                ("focus", format!("{},{}", at[0], at[1])),
            ])
            .expect("query");
            let path = format!("/places?{query}");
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
                let found = listed(&router, &typed).await;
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
        assert!(kind_typo("parklaan", |_| true).is_some());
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

    fn known_in(languages: u8, settled: crate::record::PlaceRecord) -> crate::record::PlaceRecord {
        crate::record::PlaceRecord {
            prominence: crate::record::Prominence {
                importance: 0,
                linked: true,
                languages,
            },
            ..settled
        }
    }

    #[tokio::test]
    async fn a_place_called_so_in_the_next_town_yields_to_the_street_in_the_town_typed() {
        use crate::record::{PlaceLayer, Record};
        use crate::search::test_corpus::{address_record, write_located};

        let named = [
            ("Venuslaan", "Eindhoven", "Helmond", "Geldrop"),
            ("Grand-Rue", "Mondercange", "Differdange", "Dudelange"),
            ("Storgata", "Ørsta", "Volda", "Ålesund"),
            ("Садовая", "Калуга", "Обнинск", "Таруса"),
            ("Ερμού", "Αθήνα", "Πειραιάς", "Μαρούσι"),
            ("Phố Huế", "Hà Nội", "Hải Dương", "Bắc Ninh"),
        ];
        let dir = TempDir::new("autocomplete-street-before-the-next-town");
        let pack = dir.join("pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        let mut ids = 1..;
        for (east, (called, town, next, bare)) in named.into_iter().enumerate() {
            let at = [east as f64 * 10.0, 20.0 + east as f64];
            let mut id = || ids.next().expect("an id");
            let [held, beside, _] = [(town, 0.0), (next, 0.2), (bare, 0.1)].map(|(name, off)| {
                let settled = place(id(), name, "town", [at[0] + off, at[1]]);
                let settled = known_in(60, settled);
                writer
                    .add(&Record::Place(PlaceLayer::Locality, settled), None)
                    .expect("town")
            });
            for number in ["2", "30"] {
                let node = format!("osm:node:{}", id());
                let house = address_record(&node, number, called, Some(town), None);
                let context = within(&[(PlaceLayer::Locality, held)]);
                write_located(&mut writer, house, [at[0] + 0.001, at[1]], context);
            }
            let shop = poi(id(), called, "shop:clothes", [at[0] + 0.2, at[1]]);
            let context = within(&[(PlaceLayer::Locality, beside)]);
            writer.add(&Record::Poi(shop), context).expect("shop");
        }
        writer.finish().expect("finish");
        let router = build_router(state_for(&pack, true), None, None);
        for (called, town, next, bare) in named {
            for (asked, is_a_street) in [(town, true), (next, false), (bare, false)] {
                for typed in [format!("{called}, {asked}"), format!("{called} {asked}")] {
                    let found = suggested(&router, &typed, 5).await;
                    let first = &found[0]["properties"];
                    let layer = if is_a_street { "address" } else { "poi" };
                    assert_eq!(first["layer"], layer, "{typed:?}");
                }
            }
        }
    }

    #[tokio::test]
    async fn a_town_spelt_exactly_is_no_misspelt_kind_however_little_known_it_is() {
        use crate::record::{PlaceLayer, Record};

        let towns = [
            "Capellen",
            "Hotela",
            "Muzeul",
            "Ресторана",
            "Αρτοποιείος",
            "Reusel",
        ];
        let dir = TempDir::new("autocomplete-town-like-a-kind");
        let pack = dir.join("pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        let mut ids = 1..;
        for (east, town) in towns.into_iter().enumerate() {
            let at = [east as f64 * 10.0, 20.0 + east as f64];
            let mut id = || ids.next().expect("an id");
            let settled = known_in(1, place(id(), town, "village", at));
            writer
                .add(&Record::Place(PlaceLayer::Locality, settled), None)
                .expect("town");
            for (name, category) in [
                ("Chez Nous", "amenity:restaurant"),
                ("Tents", "tourism:camp_site"),
            ] {
                let there = poi(id(), name, category, [at[0] + 0.01, at[1]]);
                writer.add(&Record::Poi(there), None).expect("place");
            }
        }
        writer.finish().expect("finish");
        assert!(kind_typo("capellen", |_| true).is_some());
        let router = build_router(state_for(&pack, true), None, None);
        for town in towns {
            for typed in [
                format!("restaurant {town}"),
                format!("{town} restaurant"),
                format!("restaurnt {town}"),
            ] {
                let found = listed(&router, &typed).await;
                assert_eq!(found[0]["properties"]["name"], "Chez Nous", "{typed:?}");
            }
        }
    }

    async fn a_supermarket_is_listed_in_each(
        towns: impl IntoIterator<Item = (&'static str, crate::record::Prominence)>,
    ) {
        use crate::record::{PlaceLayer, PlaceRecord, Record};

        let dir = TempDir::new("autocomplete-kind-in-each-town");
        let pack = dir.join("pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        let mut ids = 1..;
        let mut typed = Vec::new();
        for (east, (town, prominence)) in towns.into_iter().enumerate() {
            let (lon, lat) = (east as f64 * 10.0, 20.0 + east as f64);
            for (called, off, shop) in [(town, 0.0, "Here"), ("Mill", 0.5, "Elsewhere")] {
                let mut id = || ids.next().expect("an id");
                let settled = PlaceRecord {
                    prominence,
                    ..place(id(), called, "town", [lon + off, lat])
                };
                writer
                    .add(&Record::Place(PlaceLayer::Locality, settled), None)
                    .expect("town");
                let there = poi(id(), shop, "shop:supermarket", [lon + off + 0.01, lat]);
                writer.add(&Record::Poi(there), None).expect("shop");
            }
            for text in [
                format!("supermarket {town}"),
                format!("supermarket in {town}"),
                format!("{town} supermarket"),
            ] {
                let query = serde_urlencoded::to_string([("q", &text)]).expect("query");
                typed.push((text.clone(), query.clone()));
                for off in [0.2, 0.5] {
                    typed.push((text.clone(), format!("{query}&focus={},{lat}", lon + off)));
                }
            }
        }
        writer.finish().expect("finish");
        let router = build_router(state_for(&pack, true), None, None);
        for (text, typed) in typed {
            let boxed = get_ok(&router, &format!("/autocomplete?{typed}&limit=5")).await;
            assert_eq!(boxed["searches"][0]["text"], text, "{typed}");
            assert!(!boxed["features"].to_string().contains("Here"), "{typed}");
            let found = get_ok(&router, &format!("/places?{typed}&limit=5")).await;
            let first = &found["features"][0]["properties"]["name"];
            assert_eq!(first, "Here", "{typed}");
        }
    }

    #[tokio::test]
    async fn a_kind_is_listed_in_a_town_that_no_source_tells_of() {
        let unknown = Default::default();
        let towns = [
            "Reusel",
            "Gwadabawa",
            "Ørsta",
            "Таруса",
            "Μαρούσι",
            "Hà Giang",
        ];
        a_supermarket_is_listed_in_each(towns.map(|town| (town, unknown))).await;
    }

    #[tokio::test]
    async fn a_kind_is_listed_in_a_town_whose_name_holds_a_word_that_may_be_short_for_another() {
        let known = crate::record::Prominence {
            importance: 0,
            linked: true,
            languages: 60,
        };
        let towns = ["Bury St Edmunds", "Fort St John", "Dr Phillips", "Ter Apel"];
        a_supermarket_is_listed_in_each(towns.map(|town| (town, known))).await;
    }

    #[tokio::test]
    async fn a_town_with_an_and_in_its_name_is_not_read_as_a_shop_with_the_sign() {
        use crate::record::{PlaceLayer, Record};

        let towns = [
            ("Berkel en Rodenrijs", "Energy Berkel & Rodenrijs"),
            ("Berg en Dal", "Gasterij Berg & Dal"),
            ("Hof und Tal", "Bäckerei Hof & Tal"),
            ("Pola y Campos", "Bodega Pola & Campos"),
            ("Hill and Dale", "Hill & Dale Books"),
        ];
        let dir = TempDir::new("autocomplete-and-in-a-town");
        let pack = dir.join("pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        let mut ids = 1..;
        for (east, (town, shop)) in towns.into_iter().enumerate() {
            let at = [east as f64 * 10.0, 20.0 + east as f64];
            let mut id = || ids.next().expect("an id");
            let settled = known_in(1, place(id(), town, "village", at));
            writer
                .add(&Record::Place(PlaceLayer::Locality, settled), None)
                .expect("town");
            for (name, category) in [(shop, "shop:books"), ("Chez Nous", "amenity:restaurant")] {
                let there = poi(id(), name, category, [at[0] + 0.01, at[1]]);
                writer.add(&Record::Poi(there), None).expect("place");
            }
        }
        writer.finish().expect("finish");
        let router = build_router(state_for(&pack, true), None, None);
        for (town, shop) in towns {
            let found = suggested(&router, town, 5).await;
            assert_eq!(found[0]["properties"]["name"], town, "{town:?}");
            let found = listed(&router, &format!("restaurant {town}")).await;
            assert_eq!(found[0]["properties"]["name"], "Chez Nous", "{town:?}");
            let found = suggested(&router, shop, 5).await;
            assert_eq!(found[0]["properties"]["name"], shop, "{shop:?}");
        }
    }

    #[tokio::test]
    async fn a_misspelt_name_with_its_town_is_kept_where_its_words_may_mean_a_kind() {
        use crate::record::{PlaceLayer, Record};
        use crate::search::test_corpus::{address_record, write_located};

        let dir = TempDir::new("autocomplete-misspelt-name-with-town");
        let pack = dir.join("pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        let settled = known_in(1, place(1, "Ellecom", "village", [6.09, 52.03]));
        let held = writer
            .add(&Record::Place(PlaceLayer::Locality, settled), None)
            .expect("town");
        let context = || within(&[(PlaceLayer::Locality, held)]);
        for (id, name, category) in [
            (2, "Anne Frankschool", "amenity:school"),
            (3, "Weekmarkt", "amenity:marketplace"),
        ] {
            let there = poi(id, name, category, [6.1, 52.03]);
            writer.add(&Record::Poi(there), context()).expect("place");
        }
        let house = address_record("osm:node:4", "1", "Mariaplein", Some("Ellecom"), None);
        write_located(&mut writer, house, [6.09, 52.031], context());
        writer.finish().expect("finish");
        let router = build_router(state_for(&pack, true), None, None);
        let found = suggested(&router, "Anne Frakschool Ellecom", 5).await;
        assert_eq!(found[0]["properties"]["name"], "Anne Frankschool");
        assert!(kind_typo("maraplein", |_| true).is_some());
        let found = suggested(&router, "Maraplein Ellecom", 5).await;
        assert_eq!(
            found[0]["properties"]["address"]["street"], "Mariaplein",
            "{found}"
        );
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
                let found = listed(&router, &typed).await;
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
                "/places?q=coffee%20shop&focus=-79.4,53.0",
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
    async fn a_dish_or_a_kind_answers_the_places_that_have_it_nearest_first() {
        let pack = TempDir::new("sought-pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        for (id, name, category, tags, east) in [
            (1, "Alpha", "amenity:restaurant", "cuisine=vietnamese", 0.02),
            (2, "Beta", "amenity:fast_food", "cuisine=sandwich", 0.001),
            (3, "Gamma", "shop:bakery", "", 0.004),
            (4, "Delta", "amenity:restaurant", "cuisine=american", 0.0005),
            (5, "Banh Mi Corner", "amenity:cafe", "", 0.03),
            (6, "Banh Mi Preschool", "amenity:kindergarten", "", 0.0003),
            (
                7,
                "Epsilon",
                "amenity:place_of_worship",
                "religion=muslim",
                0.03,
            ),
            (
                8,
                "Zeta",
                "amenity:place_of_worship",
                "religion=christian",
                0.001,
            ),
            (
                9,
                "Eta",
                "public_transport:station",
                "railway=station",
                0.05,
            ),
        ] {
            let mut record = poi(id, name, category, [east, 0.0]);
            record.details = crate::record::PoiDetails {
                tags: tags
                    .split(';')
                    .filter(|tag| !tag.is_empty())
                    .map(str::to_string)
                    .collect(),
                ..Default::default()
            }
            .kept();
            writer.add(&record.into(), None).expect("place");
        }
        writer.finish().expect("finish");
        let jobs = TempDir::new("sought-jobs");
        let router = build_router(open(&pack, &jobs, Limits::PATIENT), None, None);
        for (query, expected) in [
            ("banh%20mi", vec!["Alpha", "Banh Mi Corner", "Beta"]),
            (
                "b%C3%A1nh%20m%C3%AC",
                vec!["Alpha", "Banh Mi Corner", "Beta"],
            ),
            ("cookies", vec!["Gamma"]),
            ("vietnamese%20restaurant", vec!["Alpha"]),
            ("mosque", vec!["Epsilon"]),
            ("bahnhof", vec!["Eta"]),
            ("%E9%A7%85", vec!["Eta"]),
        ] {
            let boxed = get_ok(&router, &format!("/autocomplete?q={query}&focus=0,0")).await;
            let offered = boxed["searches"][0]["text"].as_str().expect("a search");
            let offered = serde_urlencoded::to_string([("q", offered)]).expect("query");
            for query in [&format!("q={query}"), &offered] {
                let answer = get_ok(&router, &format!("/places?{query}&focus=0,0")).await;
                let names = answer["features"]
                    .as_array()
                    .expect("features")
                    .iter()
                    .filter_map(|feature| feature["properties"]["name"].as_str())
                    .take(expected.len())
                    .collect::<Vec<_>>();
                assert_eq!(names, expected, "{query}");
                let all = answer.to_string();
                assert!(!all.contains("Delta") && !all.contains("Zeta"), "{all}");
            }
        }
    }

    #[tokio::test]
    async fn the_closer_kind_leads_in_town_and_a_near_one_that_will_do_leads_before_it_far_away() {
        for (gallery_lat, expected) in [(0.03, ["Gallery", "Museum"]), (0.3, ["Museum", "Gallery"])]
        {
            let pack = TempDir::new("town-reach-pack");
            let mut writer = PackFixture::create(&pack).expect("writer");
            for (id, name, category, lat) in [
                (1, "Gallery", "tourism:gallery", gallery_lat),
                (2, "Museum", "tourism:museum", 0.001),
            ] {
                let record = poi(id, name, category, [0.0, lat]);
                writer.add(&record.into(), None).expect("place");
            }
            writer.finish().expect("finish");
            let jobs = TempDir::new("town-reach-jobs");
            let router = build_router(open(&pack, &jobs, Limits::PATIENT), None, None);
            let answer = get_ok(&router, "/places?q=art%20gallery&focus=0,0").await;
            let names = answer["features"]
                .as_array()
                .expect("features")
                .iter()
                .filter_map(|feature| feature["properties"]["name"].as_str())
                .collect::<Vec<_>>();
            assert_eq!(names, expected, "{gallery_lat}");
        }
    }

    #[tokio::test]
    async fn a_list_of_a_kind_holds_the_nearest_however_rare_it_is_and_whatever_it_is_called() {
        let mut seed = 7_u64;
        let mut within = |span: f64| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((seed >> 40) as f64 / f64::from(1_u32 << 24) - 0.5) * span
        };
        let pack = TempDir::new("nearest-pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        let mut held = Vec::new();
        for (kind, category, count) in [
            ("cafe", "amenity:cafe", 900),
            ("toilets", "amenity:toilets", 60),
            ("restaurant", "amenity:restaurant", 90),
            ("museum", "tourism:museum", 12),
        ] {
            for number in 0..count {
                let point = [within(0.4), within(0.4)];
                let name = match (kind, number % 3) {
                    ("toilets", _) => String::new(),
                    (_, 0) => format!("{kind} {number}"),
                    _ => format!("Place {number}"),
                };
                let id = held.len() as i64 + 1;
                writer
                    .add(&poi(id, &name, category, point).into(), None)
                    .expect("place");
                held.push((kind, point));
            }
        }
        writer.finish().expect("finish");
        let jobs = TempDir::new("nearest-jobs");
        let router = build_router(open(&pack, &jobs, Limits::PATIENT), None, None);
        for _ in 0..6 {
            let [lon, lat] = [within(0.2), within(0.2)];
            for kind in ["cafe", "toilets", "restaurant", "museum"] {
                let mut away = held
                    .iter()
                    .filter(|(held, _)| *held == kind)
                    .map(|(_, point)| {
                        crate::util::geo::haversine_m(lon, lat, point[0], point[1]).round()
                    })
                    .collect::<Vec<_>>();
                away.sort_by(f64::total_cmp);
                for limit in [1, 5, 10, 40] {
                    let path = format!("/places?q={kind}&focus={lon},{lat}&limit={limit}");
                    let answer = get_ok(&router, &path).await;
                    let listed = answer["features"]
                        .as_array()
                        .expect("features")
                        .iter()
                        .filter_map(|place| place["properties"]["distance_m"].as_f64())
                        .map(f64::round)
                        .collect::<Vec<_>>();
                    let nearest = &away[..limit.min(away.len())];
                    assert_eq!(listed.len(), nearest.len(), "{path}");
                    assert!(
                        listed
                            .iter()
                            .zip(nearest)
                            .all(|(listed, nearest)| (listed - nearest).abs() <= 1.0),
                        "{path}: {listed:?} are not {nearest:?}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn a_place_that_says_the_kind_in_its_name_is_of_it_when_its_category_can_be() {
        let pack = TempDir::new("said-in-name-pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        for (id, name, category, tags, lat) in [
            (1, "Lingerie Lucia", "shop:clothes", vec![], 0.01),
            (2, "Etam", "shop:clothes", vec!["clothes=underwear"], 0.3),
            (3, "Lingerie Parking", "amenity:parking", vec![], 0.001),
            (4, "Mode Paul", "shop:clothes", vec![], 0.002),
        ] {
            let mut record = poi(id, name, category, [0.0, lat]);
            record.details = crate::record::PoiDetails {
                tags: tags.into_iter().map(str::to_owned).collect(),
                ..crate::record::PoiDetails::default()
            }
            .kept();
            writer.add(&record.into(), None).expect("place");
        }
        writer.finish().expect("finish");
        let jobs = TempDir::new("said-in-name-jobs");
        let router = build_router(open(&pack, &jobs, Limits::PATIENT), None, None);
        let answer = get_ok(&router, "/places?q=lingerie&focus=0,0&lang=fr").await;
        let names = answer["features"]
            .as_array()
            .expect("features")
            .iter()
            .filter_map(|feature| feature["properties"]["name"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(names[..2], ["Lingerie Lucia", "Etam"], "{names:?}");
        assert!(!names.contains(&"Mode Paul"), "{names:?}");
    }

    fn known_town(
        id: i64,
        names: &[&str],
        sort: &str,
        at: [f64; 2],
        importance: u8,
    ) -> crate::record::Record {
        let mut town = crate::http::test_records::place(id, names[0], sort, at);
        town.alt_names = names[1..].iter().map(ToString::to_string).collect();
        town.prominence = crate::record::Prominence {
            linked: true,
            languages: 40,
            importance,
        };
        let layer = match sort {
            "country" => crate::record::PlaceLayer::Country,
            _ => crate::record::PlaceLayer::Locality,
        };
        crate::record::Record::Place(layer, town)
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
    async fn an_area_found_by_any_of_its_names_never_yields_to_a_guessed_kind() {
        let areas: [(&[&str], &str); 10] = [
            (&["Köln", "Cologne", "Colonia", "Keulen"], "city"),
            (&["日本", "Japan", "Japon", "Giappone"], "country"),
            (&["Italia", "Italy", "Italie", "Italien"], "country"),
            (&["中国", "China", "Chine", "Cina"], "country"),
            (&["Sheffield"], "admin_level:8"),
            (&["กรุงเทพมหานคร", "Bangkok"], "city"),
            (&["Montréal", "Montreal"], "city"),
            (&["Portland"], "city"),
            (&["Toronto"], "city"),
            (&["Collegno"], "town"),
        ];
        let misspelt = [
            ("sheffeild", 5),
            ("sheffild", 5),
            ("bankok", 6),
            ("colegno", 10),
            ("colog", 1),
            ("cologe", 1),
            ("sheffi", 5),
            ("monteal", 7),
            ("portand", 8),
            ("torono", 9),
        ];
        let kinds = [
            "amenity:cafe",
            "amenity:restaurant",
            "amenity:animal_shelter",
            "amenity:school",
            "amenity:doctors",
            "amenity:post_office",
            "man_made:tower",
            "tourism:motel",
            "shop:clothes",
            "shop:perfumery",
        ];
        for (importance, streets) in [(0, false), (165, false), (165, true)] {
            let pack = TempDir::new("named-area-pack");
            let mut writer = PackFixture::create(&pack).expect("writer");
            let mut cities = Vec::new();
            for (id, (names, sort)) in (1..).zip(areas) {
                let at = match sort {
                    "town" => [0.2, 0.0],
                    _ => [40.0 + id as f64, 40.0],
                };
                let area = known_town(id, names, sort, at, importance);
                let area = writer.add(&area, None).expect("area");
                let size = crate::record::place_rank("city").expect("a rank");
                if sort.starts_with(crate::record::ADMIN_LEVEL) {
                    cities.push((area, size));
                }
            }
            writer.set_town_ranks(cities);
            for (id, category) in (100..).zip(kinds) {
                let mut place = poi(id, "", category, [0.001 * (id - 99) as f64, 0.0]);
                place.name = format!("Quill {id}");
                place.details = crate::record::PoiDetails {
                    tags: ["japanese", "italian", "chinese"]
                        .map(|food| format!("cuisine={food}"))
                        .to_vec(),
                    ..crate::record::PoiDetails::default()
                }
                .kept();
                writer.add(&place.into(), None).expect("place");
            }
            let named_after = areas.iter().flat_map(|(names, _)| names.iter());
            for (id, name) in (200..).zip(named_after.filter(|_| streets)) {
                let street = street_called(id, &format!("{name} Road"), [0.01, 0.01]);
                writer.add(&street, None).expect("street");
            }
            writer.finish().expect("finish");
            let jobs = TempDir::new("named-area-jobs");
            let router = build_router(open(&pack, &jobs, Limits::PATIENT), None, None);
            let names = (1..).zip(areas).flat_map(|(id, (names, _))| {
                let names = names.iter();
                names.map(move |name| (*name, id))
            });
            for (typed, id) in names.chain(misspelt) {
                for focus in ["", "&focus=0,0"] {
                    let query = serde_urlencoded::to_string([("q", typed)]).expect("query");
                    let answer = get_ok(&router, &format!("/autocomplete?{query}{focus}")).await;
                    let rows = answer["features"].as_array().expect("features");
                    let row = |row: &serde_json::Value| {
                        row["properties"]["id"].as_str().map(str::to_owned)
                    };
                    let ids = rows.iter().filter_map(row).collect::<Vec<_>>();
                    let area = format!("osm:relation:{id}");
                    let told = format!("{typed:?} {focus} at {importance} {streets}: {ids:?}");
                    let at = ids.iter().position(|id| *id == area).expect(&told);
                    assert!(streets || at == 0, "{told}");
                    let is_a_place = |id: &String| id.starts_with("osm:node:");
                    assert!(!ids[..at].iter().any(is_a_place), "{told}");
                }
            }
        }
    }

    #[tokio::test]
    async fn a_town_that_shares_its_name_with_a_listed_kind_leads_where_it_is_the_likelier_one() {
        use crate::country::CountryCode;

        let pack = TempDir::new("town-or-kind-pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        let mut countries = Vec::new();
        let mut codes = std::collections::HashMap::new();
        for (id, name, code) in [(1, "Quilland", "FR"), (2, "Brimland", "AT")] {
            let country = crate::http::test_records::place(id, name, "country", [60.0, 60.0]);
            let mut areas = Vec::new();
            let country = writer
                .add_area(crate::record::PlaceLayer::Country, country, &mut areas)
                .expect("country");
            codes.insert(country, CountryCode::parse(code).expect("code"));
            countries.push(crate::pack::RecordContext {
                admin_context: crate::record::context::AdminContextTuple::from_tiers(areas),
                ..Default::default()
            });
        }
        let mut sizes = Vec::new();
        for (id, name, (sort, size), at, importance, country) in [
            (11, "Tours", ("admin_level:8", "city"), [4.0, 0.0], 145, 0),
            (12, "Zug", ("town", ""), [6.0, 0.0], 139, 1),
            (13, "Police", ("town", ""), [5.0, 0.0], 105, 1),
            (14, "Bar", ("town", ""), [5.0, 1.0], 132, 1),
            (
                15,
                "Sandwich",
                ("admin_level:8", "town"),
                [0.1, 0.0],
                126,
                0,
            ),
            (
                16,
                "Hospital",
                ("admin_level:8", "village"),
                [0.05, 0.0],
                95,
                0,
            ),
            (17, "Station", ("admin_level:8", ""), [0.06, 0.0], 95, 0),
            (18, "Bank", ("village", ""), [0.07, 0.0], 95, 0),
        ] {
            let town = known_town(id, &[name], sort, at, importance);
            let within = countries[country].clone();
            let town = writer.add(&town, Some(within)).expect("town");
            sizes.extend(crate::record::place_rank(size).map(|size| (town, size)));
        }
        writer.set_town_ranks(sizes);
        let kinds = [
            ("Travel", "shop:travel_agency"),
            ("Bread", "amenity:fast_food"),
            ("Clinic", "amenity:hospital"),
            ("Halt", "railway:station"),
            ("Guard", "amenity:police"),
            ("Drinks", "amenity:bar"),
            ("Rooms", "tourism:hotel"),
            ("Money", "amenity:bank"),
        ];
        let mut ids = 100..;
        for (name, category) in kinds {
            for at in 1..=3 {
                let id = ids.next().expect("an id");
                let name = format!("Quill {name}");
                let mut place = poi(id, &name, category, [0.01 * f64::from(at), 0.01]);
                if category == "amenity:fast_food" {
                    place.details = crate::record::PoiDetails {
                        tags: vec!["cuisine=sandwich".to_owned()],
                        ..crate::record::PoiDetails::default()
                    }
                    .kept();
                }
                let within = countries[0].clone();
                writer.add(&place.into(), Some(within)).expect("place");
            }
        }
        let home = house(91, [0.0, 0.0], address("1", "Quill Row"));
        let within = countries[0].clone();
        writer.add(&home.into(), Some(within)).expect("house");
        let far_hotel = poi(90, "Brim Rooms", "tourism:hotel", [4.01, 0.0]);
        writer.add(&far_hotel.into(), None).expect("hotel");
        for (id, name) in (300..).zip(["Rue de Tours", "Police Lane", "Bar Hill", "Zug Road"]) {
            let street = street_called(id, name, [0.01, 0.02]);
            let within = countries[0].clone();
            writer.add(&street, Some(within)).expect("street");
        }
        writer.set_country_codes(codes);
        writer.finish().expect("finish");
        let jobs = TempDir::new("town-or-kind-jobs");
        let router = build_router(open(&pack, &jobs, Limits::PATIENT), None, None);
        let told = async |path: &str, typed: &str| {
            let query = serde_urlencoded::to_string([("q", typed)]).expect("query");
            let answer = get_ok(&router, &format!("/{path}?{query}&focus=0,0")).await;
            let rows = answer["features"].as_array().cloned().unwrap_or_default();
            rows.iter()
                .filter_map(|row| row["properties"]["name"].as_str().map(str::to_owned))
                .collect::<Vec<_>>()
        };
        for (typed, leads) in [
            ("tours", ["Tours", "Quill Travel", "Quill Travel"]),
            ("sandwich", ["Sandwich", "Quill Bread", "Quill Bread"]),
            ("zug", ["Quill Halt", "Quill Halt", "Zug"]),
            ("bar", ["Quill Drinks", "Quill Drinks", "Bar"]),
            ("police", ["Quill Guard", "Quill Guard", "Quill Guard"]),
            ("hospital", ["Quill Clinic", "Quill Clinic", "Quill Clinic"]),
            ("station", ["Quill Halt", "Quill Halt", "Quill Halt"]),
            ("bank", ["Quill Money", "Quill Money", "Quill Money"]),
        ] {
            let names = told("places", typed).await;
            let shown = names.iter().take(3).map(String::as_str);
            assert_eq!(shown.collect::<Vec<_>>(), leads, "{typed}: {names:?}");
            let boxed = told("autocomplete", typed).await;
            assert!(
                !boxed.iter().any(|name| name.starts_with("Quill")),
                "{typed}: {boxed:?}"
            );
        }
        for (typed, first) in [
            ("hotel tours", "Brim Rooms"),
            ("tours hotel", "Brim Rooms"),
            ("hotel bar", "Quill Rooms"),
        ] {
            let names = told("places", typed).await;
            assert_eq!(names[0], first, "{typed}: {names:?}");
        }
    }

    #[tokio::test]
    async fn searches_are_offered_in_the_language_asked_for_and_only_for_kinds_within_reach() {
        let pack = TempDir::new("offered-pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        let mut areas = Vec::new();
        let country = crate::http::test_records::place(1, "Deutschland", "country", [0.0, 0.0]);
        let country = writer
            .add_area(crate::record::PlaceLayer::Country, country, &mut areas)
            .expect("country");
        let context = || crate::pack::RecordContext {
            admin_context: crate::record::context::AdminContextTuple::from_tiers(areas.clone()),
            ..Default::default()
        };
        for (id, category, at) in [
            (2, "shop:jewelry", [0.001, 0.0]),
            (3, "craft:tailor", [3.0, 0.0]),
        ] {
            let place = poi(id, "Quill", category, at);
            writer.add(&place.into(), Some(context())).expect("place");
        }
        let home = house(4, [0.0, 0.0], address("1", "Quill Row"));
        writer.add(&home.into(), Some(context())).expect("house");
        writer.set_default_languages([(country, "de".to_string())].into_iter().collect());
        writer.finish().expect("finish");
        let jobs = TempDir::new("offered-jobs");
        let router = build_router(open(&pack, &jobs, Limits::PATIENT), None, None);
        let offered = async |params: &[(&str, &str)]| {
            let params = serde_urlencoded::to_string(params).expect("query");
            let answer = get_ok(&router, &format!("/autocomplete?{params}")).await;
            let rows = answer["searches"].as_array().cloned().unwrap_or_default();
            rows.iter()
                .filter_map(|row| row["text"].as_str().map(str::to_owned))
                .collect::<Vec<_>>()
        };
        let watches = "replace watch battery";
        let tailoring = "tailoring services";
        let here = ("focus", "0,0");
        let german = offered(&[("q", watches), here]).await;
        let french = offered(&[("q", watches), here, ("lang", "fr")]).await;
        let french_anywhere = offered(&[("q", watches), ("lang", "fr")]).await;
        assert_eq!(german, ["Juwelier"]);
        assert_eq!(french, ["Bijouterie"]);
        assert_eq!(french_anywhere, french);
        for (regional, language) in [("fr-CA", &french), ("de-AT", &german)] {
            let told = offered(&[("q", watches), ("lang", regional)]).await;
            assert_eq!(&told, language, "{regional}");
        }
        assert!(!offered(&[("q", tailoring)]).await.is_empty());
        assert_eq!(
            offered(&[("q", tailoring), here]).await,
            Vec::<String>::new()
        );
    }

    #[tokio::test]
    async fn a_misspelt_kind_yields_only_to_a_name_told_in_a_language_spoken_there() {
        let pack = TempDir::new("told-there-pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        let mut areas = Vec::new();
        let named = |code: &str, name: &str| vec![(code.to_string(), name.to_string())];
        let mut told = std::collections::HashMap::new();
        for (id, own, sort, at, code, name) in [
            (1, "Quilland", "country", [0.0, 0.0], "it", "Stati Uniti"),
            (2, "กรุงเทพมหานคร", "city", [40.0, 40.0], "en", "Bangkok"),
            (3, "Brimville", "city", [41.0, 40.0], "it", "Hotlandia"),
        ] {
            let crate::record::Record::Place(layer, area) =
                known_town(id, &[own, name], sort, at, 165)
            else {
                unreachable!("a town is a place");
            };
            let area = writer.add_area(layer, area, &mut areas).expect("area");
            told.insert(area, named(code, name));
        }
        let (_, country) = areas[0];
        let context = || within(&areas[..1]);
        for (id, category) in (4..).zip(["railway:station", "tourism:hotel"]) {
            let place = poi(id, "Quill", category, [0.001, 0.0]);
            writer.add(&place.into(), context()).expect("place");
        }
        let home = house(9, [0.0, 0.0], address("1", "Quill Row"));
        writer.add(&home.into(), context()).expect("house");
        writer.set_language_names(told);
        writer.set_default_languages([(country, "en".to_string())].into_iter().collect());
        writer.finish().expect("finish");
        let jobs = TempDir::new("told-there-jobs");
        let router = build_router(open(&pack, &jobs, Limits::PATIENT), None, None);
        for (path, typed, lang, first) in [
            ("places", "statin", "", "Quill"),
            ("autocomplete", "statin", "&lang=it", "Stati Uniti"),
            ("places", "hotl", "", "Quill"),
            ("autocomplete", "hotl", "&lang=it", "Hotlandia"),
            ("autocomplete", "bankok", "", "Bangkok"),
        ] {
            let path = format!("/{path}?q={typed}&focus=0,0{lang}");
            let answer = get_ok(&router, &path).await;
            let name = &answer["features"][0]["properties"]["name"];
            assert_eq!(name, first, "{path}");
        }
    }

    #[tokio::test]
    async fn a_place_without_a_name_is_found_by_its_kind_and_called_by_it() {
        let pack = TempDir::new("nameless-pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        for (id, name, category, lat) in [
            (1, "", "amenity:toilets", 0.001),
            (2, "Museum", "tourism:museum", 0.002),
            (3, "", "leisure:playground", 0.003),
            (4, "", "amenity:charging_station", 0.004),
        ] {
            let mut record = poi(id, name, category, [0.0, lat]);
            record.address = (id == 4).then(|| AddressComponents {
                locality: Some("Springfield".to_owned()),
                ..address("7", "Quill Street")
            });
            writer.add(&record.into(), None).expect("place");
        }
        writer.finish().expect("finish");
        let jobs = TempDir::new("nameless-jobs");
        let router = build_router(open(&pack, &jobs, Limits::PATIENT), None, None);
        for (path, name) in [
            ("/places?q=toilets&focus=0,0", "Restroom"),
            ("/places?q=charging+station&focus=0,0", "Charging Station"),
            ("/places?q=toilets&focus=0,0&lang=en-GB", "Toilets"),
            ("/places?q=Spielplatz&focus=0,0&lang=de", "Spielplatz"),
            (
                "/places?q=playground&focus=0,0&lang=fr",
                "Aire de jeux pour enfants",
            ),
            ("/reverse?lon=0&lat=0&layer=poi&radius=300", "Museum"),
        ] {
            let answer = get_ok(&router, path).await;
            let place = &answer["features"][0]["properties"];
            assert_eq!(place["name"].as_str(), Some(name), "{path}: {place}");
            assert!(
                place["label"]
                    .as_str()
                    .is_some_and(|label| label.starts_with(name)),
                "{path}: {place}"
            );
        }
    }

    #[tokio::test]
    async fn words_that_only_say_how_leave_what_is_asked_and_where() {
        let pack = TempDir::new("phrase-pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        for (id, name, at) in [(1, "Springfield", [0.0, 0.4]), (2, "Best", [0.3, 0.0])] {
            let town = crate::http::test_records::place(id, name, "city", at);
            writer
                .add(
                    &crate::record::Record::Place(crate::record::PlaceLayer::Locality, town),
                    None,
                )
                .expect("town");
        }
        for (id, name, category, tags, at) in [
            (
                2,
                "Alpha",
                "amenity:restaurant",
                "cuisine=sushi",
                [0.01, 0.0],
            ),
            (3, "Beta", "tourism:hotel", "", [0.02, 0.0]),
            (
                4,
                "Gamma",
                "amenity:restaurant",
                "cuisine=sushi",
                [0.01, 0.4],
            ),
            (5, "Delta", "tourism:hotel", "", [0.02, 0.4]),
            (6, "Zeta", "shop:hardware", "", [0.001, 0.0]),
            (7, "Best Vending", "shop:convenience", "", [0.02, 0.41]),
            (8, "Open Hotels Trust", "office:charity", "", [0.02, 0.42]),
            (9, "Epsilon", "tourism:hotel", "", [0.3, 0.01]),
            (
                10,
                "Omega Restaurant",
                "amenity:restaurant",
                "",
                [0.03, 0.0],
            ),
            (11, "Quillby", "amenity:cafe", "", [0.04, 0.0]),
            (12, "Kestrel", "amenity:cafe", "", [0.035, 0.0]),
        ] {
            let mut record = poi(id, name, category, at);
            record.details = crate::record::PoiDetails {
                tags: (!tags.is_empty())
                    .then(|| tags.to_string())
                    .into_iter()
                    .collect(),
                ..Default::default()
            }
            .kept();
            record.brand = (name == "Quillby").then(|| crate::record::Brand {
                name: name.to_string(),
                wikidata: None,
            });
            writer.add(&record.into(), None).expect("place");
        }
        writer.finish().expect("finish");
        let jobs = TempDir::new("phrase-jobs");
        let router = build_router(open(&pack, &jobs, Limits::PATIENT), None, None);
        for (query, expected) in [
            ("best cheap sushi", Some("Alpha")),
            ("authentic sushi near me", Some("Alpha")),
            ("ホテル 現在地付近", Some("Beta")),
            ("cheap hotels", Some("Beta")),
            ("günstige hotels", Some("Beta")),
            ("hoteles baratos", Some("Beta")),
            ("best sushi in springfield", Some("Gamma")),
            ("cheap hotels springfield", Some("Delta")),
            ("cheap hotels in Barcelona", None),
            ("somewhere to stay in Ulaanbaatar", None),
            ("best cheap", None),
            ("best hotels", Some("Beta")),
            ("hotels open now", Some("Beta")),
            ("hotels near me", Some("Beta")),
            ("hotels best", Some("Epsilon")),
            ("restaurants near me", Some("Alpha")),
            ("nice restaurants", Some("Alpha")),
            ("open 24 hours hotels", Some("Beta")),
            ("takeaway sushi", Some("Alpha")),
            ("quillby near me", Some("Quillby")),
            ("nearest quillby", Some("Quillby")),
            ("near quillby", Some("Quillby")),
            ("quillby open now", Some("Quillby")),
            ("quillby cafe", Some("Quillby")),
            ("cheap quillby cafe near me", Some("Quillby")),
            ("cafe near me", Some("Kestrel")),
            ("quillby restaurant near me", Some("Quillby")),
            ("quillby hotel near me", Some("Quillby")),
            ("quill bys", None),
            ("best vending near me", Some("Best Vending")),
            ("truck hotels nearby", Some("Beta")),
            ("saltwater sushi near me", Some("Alpha")),
            ("ulaanbaatar hotels near me", Some("Beta")),
            ("ulaanbaatar hotels", None),
            ("hotels springfield near me", Some("Delta")),
        ] {
            let params =
                serde_urlencoded::to_string([("q", query), ("focus", "0,0")]).expect("query");
            let answer = get_ok(&router, &format!("/places?{params}")).await;
            let first = answer["features"][0]["properties"]["name"].as_str();
            assert_eq!(first, expected, "{query}");
            let answer = get_ok(&router, &format!("/autocomplete?{params}")).await;
            let first = answer["features"][0]["properties"]["name"].as_str();
            let named = expected.filter(|name| ["Quillby", "Best Vending"].contains(name));
            assert!(named.is_none() || first == named, "{query}: {first:?}");
            let nameless = ["Alpha", "Beta", "Gamma", "Delta", "Epsilon", "Kestrel"];
            assert!(
                first.is_none_or(|first| !nameless.contains(&first)),
                "{query}: {first:?}"
            );
        }

        let ask = async |endpoint: &str, params: &[(&str, &str)]| {
            let params = serde_urlencoded::to_string(params).expect("query");
            get_ok(&router, &format!("/{endpoint}?{params}")).await
        };
        for typed in ["sushi near me", "quillby open now"] {
            let (subject, _) = typed.split_once(' ').expect("a word behind it");
            for end in subject.len()..=typed.len() {
                let query = &typed[..end];
                let answer = ask("autocomplete", &[("q", query), ("focus", "0,0")]).await;
                let first = answer["features"][0]["properties"]["name"].as_str();
                let search = answer["searches"][0]["text"].as_str();
                if subject == "sushi" {
                    assert_eq!((first, search), (None, Some("sushi")), "{query}: {answer}");
                } else {
                    assert_eq!(first, Some("Quillby"), "{query}");
                }
            }
        }
        for (bbox, name) in [
            ("-0.1,-0.1,0.1,0.1", Some("Alpha")),
            ("-0.05,0.35,0.05,0.45", Some("Gamma")),
            ("-9,-9,9,9", None),
        ] {
            let answer = ask("places", &[("q", "sushi"), ("bbox", bbox)]).await;
            let first = &answer["features"][0]["properties"];
            assert_eq!(first["name"].as_str(), name, "{bbox}");
            assert!(first["distance_m"].is_null(), "{bbox}");
        }
        for (query, search) in [
            ("sush", Some("sushi")),
            ("hotel", Some("hotel")),
            ("springfield", None),
        ] {
            let answer = ask("autocomplete", &[("q", query)]).await;
            assert_eq!(answer["searches"][0]["text"].as_str(), search, "{query}");
        }
    }

    #[tokio::test]
    async fn a_brand_beside_a_place_is_the_nearest_of_that_brand_to_it() {
        let pack = TempDir::new("brand-place-pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        for (id, name, at) in [
            (1, "Springfield", [0.0, 0.4]),
            (2, "Shelbyville", [0.3, 0.0]),
        ] {
            let town = crate::http::test_records::place(id, name, "city", at);
            let layer = crate::record::PlaceLayer::Locality;
            let town = crate::record::Record::Place(layer, town);
            writer.add(&town, None).expect("town");
        }
        for (id, name, brand, category, tags, at) in [
            (3, "Quill & Bee", true, "amenity:cafe", "", [0.01, 0.0]),
            (4, "Quill & Bee", true, "amenity:cafe", "", [0.02, 0.43]),
            (5, "Kestrel", false, "amenity:cafe", "", [0.0, 0.41]),
            (
                6,
                "Lark",
                false,
                "amenity:restaurant",
                "diet:vegan=only",
                [0.005, 0.0],
            ),
            (
                7,
                "Wren",
                false,
                "amenity:cafe",
                "diet:vegan=only",
                [0.03, 0.0],
            ),
            (8, "Finch", false, "shop:hairdresser", "", [0.02, 0.0]),
            (9, "Swift", false, "shop:bakery", "", [0.02, 0.01]),
            (
                10,
                "Shelbyville Bee",
                false,
                "shop:florist",
                "",
                [0.3, 0.001],
            ),
        ] {
            let mut record = poi(id, name, category, at);
            record.details = crate::record::PoiDetails {
                tags: (!tags.is_empty())
                    .then(|| tags.to_string())
                    .into_iter()
                    .collect(),
                ..Default::default()
            }
            .kept();
            record.brand = brand.then(|| crate::record::Brand {
                name: name.to_string(),
                wikidata: None,
            });
            writer.add(&record.into(), None).expect("place");
        }
        writer.finish().expect("finish");
        let jobs = TempDir::new("brand-place-jobs");
        let router = build_router(open(&pack, &jobs, Limits::PATIENT), None, None);
        for (query, name, at) in [
            ("quill & bee", "Quill & Bee", [0.01, 0.0]),
            ("quill & bee springfield", "Quill & Bee", [0.02, 0.43]),
            ("springfield quill and bee", "Quill & Bee", [0.02, 0.43]),
            ("quill & bee in springfield", "Quill & Bee", [0.02, 0.43]),
            ("quill & bee shelbyville", "Quill & Bee", [0.01, 0.0]),
            ("cafe springfield", "Kestrel", [0.0, 0.41]),
            ("vegan cafe", "Wren", [0.03, 0.0]),
            ("cafe vegan", "Wren", [0.03, 0.0]),
            ("vegan bakery", "Swift", [0.02, 0.01]),
            ("haircut nearby", "Finch", [0.02, 0.0]),
            ("haircut for men", "Finch", [0.02, 0.0]),
        ] {
            let params =
                serde_urlencoded::to_string([("q", query), ("focus", "0,0")]).expect("query");
            let is_named = query.contains("quill");
            for endpoint in ["places", "autocomplete"] {
                if endpoint == "autocomplete" && !is_named {
                    continue;
                }
                let answer = get_ok(&router, &format!("/{endpoint}?{params}")).await;
                let first = &answer["features"][0];
                let found = first["properties"]["name"].as_str();
                assert_eq!(found, Some(name), "{endpoint} {query}");
                let point = &first["geometry"]["coordinates"];
                assert_eq!(*point, serde_json::json!(at), "{endpoint} {query}");
            }
        }
    }

    #[tokio::test]
    async fn a_name_that_opens_with_a_number_is_found_while_it_is_typed() {
        let pack = TempDir::new("number-name-pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        for (id, name, category) in [
            (1, "7-Eleven", "shop:convenience"),
            (2, "Eleven Market", "shop:supermarket"),
        ] {
            let record = poi(id, name, category, [0.01, 0.0]);
            writer.add(&record.into(), None).expect("place");
        }
        writer.finish().expect("finish");
        let jobs = TempDir::new("number-name-jobs");
        let router = build_router(open(&pack, &jobs, Limits::PATIENT), None, None);
        for query in ["7-eleven", "7 eleven", "7-ele", "7-eleven near me"] {
            let params =
                serde_urlencoded::to_string([("q", query), ("focus", "0,0")]).expect("query");
            let answer = get_ok(&router, &format!("/autocomplete?{params}")).await;
            let first = answer["features"][0]["properties"]["name"].as_str();
            assert_eq!(first, Some("7-Eleven"), "{query}");
        }
    }

    #[tokio::test]
    async fn a_name_or_a_street_half_typed_is_not_read_as_a_kind() {
        let pack = TempDir::new("half-typed-pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        for (id, name, category) in [
            (1, "De Driehoek", "amenity:restaurant"),
            (2, "Driemond", "tourism:hotel"),
            (3, "Haasdijk", "amenity:doctors"),
            (4, "Kaap", "shop:spices"),
        ] {
            let record = poi(id, name, category, [0.01, 0.0]);
            writer.add(&record.into(), None).expect("place");
        }
        let street = crate::http::test_records::address("1", "Peperstraat");
        let house = crate::http::test_records::house(5, [0.02, 0.0], street);
        writer.add(&house.into(), None).expect("house");
        let mut street = crate::http::test_records::address("2", "Kattebos");
        street.locality = Some("Veen".to_string());
        let house = crate::http::test_records::house(6, [0.02, 0.01], street);
        writer.add(&house.into(), None).expect("house");
        for (id, name, at) in [
            (7, "Veen", [0.02, 0.01]),
            (8, "Blerick", [0.1, 0.0]),
            (9, "Hout Blerick", [1.0, 1.0]),
        ] {
            let town = crate::http::test_records::place(id, name, "town", at);
            let layer = crate::record::PlaceLayer::Locality;
            writer
                .add(&crate::record::Record::Place(layer, town), None)
                .expect("town");
        }
        for (id, category) in [(10, "shop:pet"), (11, "shop:trade")] {
            let record = poi(id, "Gamma", category, [0.02, 0.0]);
            writer.add(&record.into(), None).expect("place");
        }
        writer.finish().expect("finish");
        let jobs = TempDir::new("half-typed-jobs");
        let router = build_router(open(&pack, &jobs, Limits::PATIENT), None, None);
        for (query, expected) in [
            ("de dri", "De Driehoek"),
            ("peperst", "Peperstraat"),
            ("kattebos veen", "Kattebos"),
            ("hout blerick", "Hout Blerick"),
        ] {
            let params =
                serde_urlencoded::to_string([("q", query), ("focus", "0,0")]).expect("query");
            let answer = get_ok(&router, &format!("/autocomplete?{params}")).await;
            let first = answer["features"][0]["properties"]["name"].as_str();
            assert!(
                first.is_some_and(|first| first.contains(expected)),
                "{query}: {first:?}"
            );
        }
        let answer = get_ok(&router, "/places?q=goedkope+hotel&focus=0,0").await;
        assert_eq!(answer["features"][0]["properties"]["name"], "Driemond");
    }

    fn write_streets_that_spell_kinds(pack: &Path) -> Vec<(&'static str, [f64; 2])> {
        const EVERY: usize = 307;
        let words = categories::strong_words_starting("")
            .filter(|word| !word.contains(' ') && (4..=12).contains(&word.chars().count()))
            .step_by(EVERY)
            .filter_map(|word| {
                let wanted = categories::wanted(word, &Said::default())?;
                Some((word, *wanted.steps.first()?.first()?))
            })
            .filter(|(_, kind)| !kind.is_cuisine())
            .collect::<Vec<_>>();
        assert!(words.len() > 20, "{} words", words.len());
        let mut writer = PackFixture::create(pack).expect("writer");
        let spot = |at: usize| [(at % 12) as f64 * 10.0, (at / 12) as f64 * 5.0];
        for (at, (word, kind)) in words.iter().enumerate() {
            let [lon, lat] = spot(at);
            let id = at as i64 * 2 + 1;
            let category = kind.category.replacen(' ', ":", 1);
            let mut there = poi(id, "Vosmaer", &category, [lon + 0.001, lat]);
            there.details = crate::record::PoiDetails {
                tags: kind.tags.iter().map(ToString::to_string).collect(),
                ..Default::default()
            }
            .kept();
            writer.add(&there.into(), None).expect("a place");
            let home = house(
                id + 1,
                [lon + 0.02, lat],
                address("1", &format!("{word}squast")),
            );
            writer.add(&home.into(), None).expect("a house");
        }
        writer.finish().expect("finish");
        let spots = words.into_iter().enumerate();
        spots.map(|(at, (word, _))| (word, spot(at))).collect()
    }

    #[tokio::test]
    async fn a_street_keeps_its_row_while_its_letters_spell_a_kind_of_place() {
        let pack = TempDir::new("street-or-kind-pack");
        let words = write_streets_that_spell_kinds(&pack);
        let jobs = TempDir::new("street-or-kind-jobs");
        let router = build_router(open(&pack, &jobs, Limits::PATIENT), None, None);
        let mut streets = 0;
        for &(word, [lon, lat]) in &words {
            let focus = format!("{lon},{lat}");
            for ending in ["", "s", "sq", "squ", "squast"] {
                let typed = format!("{word}{ending}");
                let query = serde_urlencoded::to_string([("q", &typed), ("focus", &focus)]);
                let query = query.expect("query");
                let answer = get_ok(&router, &format!("/autocomplete?{query}")).await;
                let boxed = answer["features"].to_string();
                assert!(!boxed.contains("Vosmaer"), "{typed}: {boxed}");
                let alone = get_ok(&router, &format!("/autocomplete?{query}&layer=address")).await;
                let street = format!("{word}squast");
                if alone["features"].to_string().contains(&street) {
                    streets += 1;
                    assert!(boxed.contains(&street), "{typed}: {boxed}");
                }
                if !categories::is_listed_here(&typed, &Said::default()) {
                    let rows = answer["searches"].to_string();
                    assert!(!rows.contains(&format!("{typed:?}")), "{typed}: {rows}");
                }
                if ending.is_empty() {
                    let offered = answer["searches"][0]["text"].as_str();
                    let offered = offered.unwrap_or_else(|| panic!("no search for {typed}"));
                    let query = serde_urlencoded::to_string([("q", offered), ("focus", &focus)]);
                    let query = query.expect("query");
                    let picked = get_ok(&router, &format!("/places?{query}")).await;
                    let first = &picked["features"][0]["properties"]["name"];
                    assert_eq!(first, "Vosmaer", "{typed}, then {offered}");
                }
            }
        }
        assert!(streets > 4 * words.len(), "{streets} streets");
    }

    const CHAINS: [&str; 10] = [
        "Vorkel Donuts",
        "7-Vorkel",
        "Vorkel's",
        "Vorkel & Quimb",
        "Воркель Кава",
        "Φόρκελ Αγορά",
        "بانک فورکل",
        "फोरकल बाज़ार",
        "보르켈 커피",
        "ヴォルケルマート",
    ];

    fn write_chains(pack: &Path) -> Vec<Vec<String>> {
        let mut writer = PackFixture::create(pack).expect("writer");
        let mut ids = 1..;
        let mut branches = Vec::new();
        for (at, name) in (0_u32..).zip(CHAINS) {
            let mut add = |name: &str,
                           category: &str,
                           north: f64,
                           brand: Option<crate::record::Brand>,
                           old: &str| {
                let id = ids.next().expect("an id");
                let spot = [f64::from(at) * 10.0, 20.0 + north];
                let mut shop = poi(id, name, category, spot);
                shop.brand = brand;
                shop.alt_names = Vec::from_iter((!old.is_empty()).then(|| old.to_string()));
                writer.add(&shop.into(), None).expect("a shop");
                format!("osm:node:{id}")
            };
            let brand = |wikidata: Option<u32>| crate::record::Brand {
                name: name.to_string(),
                wikidata,
            };
            let item = Some(100 + at);
            let kind = "shop:convenience";
            let mut near = vec![
                (0.09, add(name, kind, 0.09, Some(brand(item)), "")),
                (0.01, add(name, kind, 0.01, Some(brand(item)), "")),
                (0.05, add(name, kind, 0.05, Some(brand(None)), "")),
                (0.03, add(name, kind, 0.03, None, "")),
                (0.07, add(name, "amenity:fuel", 0.07, Some(brand(item)), "")),
            ];
            add("Quimb Chicken", "amenity:fast_food", 0.001, None, name);
            add(name, "railway:station", 0.002, None, "");
            near.sort_by(|(one, _), (other, _)| f64::total_cmp(one, other));
            branches.push(near.into_iter().map(|(_, id)| id).collect());
        }
        writer.finish().expect("finish");
        branches
    }

    #[tokio::test]
    async fn a_chain_is_offered_by_its_name_and_its_row_lists_its_branches_nearest_first() {
        let dir = TempDir::new("chains");
        let pack = dir.join("pack");
        let branches = write_chains(&pack);
        let router = build_router(state_for(&pack, true), None, None);
        let ask = async |path: &str, q: &str, at: usize, limit: usize| {
            let focus = format!("{},20", at as f64 * 10.0);
            let limit = limit.to_string();
            let query = [("q", q), ("focus", &focus), ("limit", &limit)];
            let query = serde_urlencoded::to_string(query).expect("query");
            get_ok(&router, &format!("{path}?{query}")).await
        };
        let mut offered = 0;
        for (at, (name, branches)) in CHAINS.into_iter().zip(&branches).enumerate() {
            let row = serde_json::json!({ "type": "chain", "text": name });
            let letters = name.chars().collect::<Vec<_>>();
            for typed in 4..=letters.len() {
                let is_whole = typed == letters.len();
                let typed = letters[..typed].iter().collect::<String>();
                let answer = ask("/autocomplete", &typed, at, 8).await;
                let rows = answer["features"].as_array().expect("features");
                let is_a_branch =
                    |row: &serde_json::Value| row["properties"]["brand"]["name"] == name;
                let is_listed = rows.iter().any(is_a_branch);
                assert!(is_listed || !is_whole, "{typed}: {answer}");
                assert_eq!(answer["searches"][0] == row, is_listed, "{typed}: {answer}");
                offered += usize::from(is_listed);
            }
            for limit in [1, 3, 20] {
                let answer = ask("/places", name, at, limit).await;
                let found = answer["features"].as_array().expect("features");
                let found = (found.iter().map(|row| &row["properties"]))
                    .filter(|shop| shop["category"] != "railway:station")
                    .map(|shop| shop["id"].as_str().expect("an id").to_string())
                    .collect::<Vec<_>>();
                let nearest = branches.iter().take(limit).cloned().collect::<Vec<_>>();
                assert_eq!(found, nearest, "{name} at {limit}");
            }
        }
        assert!(offered > 50, "{offered}");
    }

    #[tokio::test]
    async fn a_brand_with_one_place_in_reach_is_no_chain_to_list() {
        let dir = TempDir::new("no-chain");
        let pack = dir.join("pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        for (id, north) in [(1, 0.01), (2, 3.0)] {
            let mut shop = poi(id, "Vorkel Donuts", "shop:convenience", [0.0, north]);
            shop.brand = Some(crate::record::Brand {
                name: "Vorkel Donuts".to_string(),
                wikidata: Some(7),
            });
            writer.add(&shop.into(), None).expect("a shop");
        }
        for (id, north) in [(3, 0.01), (4, 0.02), (5, 0.03)] {
            let church = poi(id, "Quimb Chapel", "amenity:place_of_worship", [0.0, north]);
            writer.add(&church.into(), None).expect("a church");
        }
        writer.finish().expect("finish");
        let router = build_router(state_for(&pack, true), None, None);
        for typed in ["vorkel", "vorkel+donuts", "quimb", "quimb+chapel"] {
            let answer = get_ok(&router, &format!("/autocomplete?q={typed}&focus=0,0")).await;
            assert!(!answer["features"].as_array().expect("features").is_empty());
            assert!(
                !answer["searches"].to_string().contains("chain"),
                "{typed}: {answer}"
            );
        }
    }

    #[tokio::test]
    async fn a_text_answered_with_a_house_number_offers_no_searches() {
        let pack = TempDir::new("house-or-kind-pack");
        let words = write_streets_that_spell_kinds(&pack);
        let jobs = TempDir::new("house-or-kind-jobs");
        let router = build_router(open(&pack, &jobs, Limits::PATIENT), None, None);
        let mut houses = 0;
        for &(word, [lon, lat]) in &words {
            let letters = word.chars().collect::<Vec<_>>();
            for typed in 1..=letters.len() {
                let begun = letters[..typed].iter().collect::<String>();
                for typed in [format!("1 {begun}"), format!("{begun} 1")] {
                    let focus = format!("{lon},{lat}");
                    let query = serde_urlencoded::to_string([("q", &typed), ("focus", &focus)]);
                    let query = query.expect("query");
                    let answer = get_ok(&router, &format!("/autocomplete?{query}")).await;
                    if answer["features"][0]["properties"]["layer"] == "address" {
                        houses += 1;
                        let offered = answer["searches"].as_array();
                        assert!(offered.is_none_or(Vec::is_empty), "{typed}: {offered:?}");
                    }
                }
            }
        }
        assert!(houses > 4 * words.len(), "{houses} houses");
    }

    #[tokio::test]
    async fn a_place_is_found_by_the_words_of_its_name_though_they_read_as_a_kind_and_a_town() {
        use crate::record::{PlaceLayer, Record};

        let pack = TempDir::new("kind-and-town-pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        let town = place(1, "Vosmaer", "city", [0.1, 0.1]);
        let town = Record::Place(PlaceLayer::Locality, town);
        writer.add(&town, None).expect("a town");
        for (id, name, at) in [
            (2, "Vosmaer Coffee", [0.0, 0.0]),
            (3, "Orchwick", [0.1, 0.1]),
        ] {
            let cafe = poi(id, name, "amenity:cafe", at);
            writer.add(&cafe.into(), None).expect("a cafe");
        }
        writer.finish().expect("finish");
        let jobs = TempDir::new("kind-and-town-jobs");
        let router = build_router(open(&pack, &jobs, Limits::PATIENT), None, None);
        let typed = "/autocomplete?q=vosmaer+coffee+shop&focus=0,0";
        let answer = get_ok(&router, typed).await;
        let boxed = answer["features"].to_string();
        assert!(boxed.contains("Vosmaer Coffee"), "{boxed}");
        assert!(!boxed.contains("Orchwick"), "{boxed}");
    }

    #[tokio::test]
    async fn a_place_called_what_was_typed_comes_before_places_of_the_kind_beside_it() {
        let pack = TempDir::new("name-before-kind-pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        let kinds = [
            ("restaurant", "amenity:restaurant"),
            ("hotel", "tourism:hotel"),
            ("pharmacy", "amenity:pharmacy"),
            ("bakery", "shop:bakery"),
            ("museum", "tourism:museum"),
        ];
        let names = ["Quillby", "Vosmaer Zanten", "Old Brimdale", "The Orchwick"];
        let mut id = 0;
        for (at, (_, category)) in kinds.iter().enumerate() {
            for near in 1..=8 {
                id += 1;
                let point = [f64::from(near) * 0.001, 0.0];
                let record = poi(id, &format!("Plain {at} {near}"), category, point);
                writer.add(&record.into(), None).expect("a plain place");
            }
            for name in names {
                id += 1;
                let name = format!("{name} {at}x");
                let record = poi(id, &name, category, [0.04, 0.01]);
                writer.add(&record.into(), None).expect("a named place");
            }
        }
        writer.finish().expect("finish");
        let jobs = TempDir::new("name-before-kind-jobs");
        let router = build_router(open(&pack, &jobs, Limits::PATIENT), None, None);
        for (at, (kind, _)) in kinds.iter().enumerate() {
            for name in names {
                let name = format!("{name} {at}x");
                for query in [
                    name.clone(),
                    format!("{name} {kind}"),
                    format!("{kind} {name}"),
                    format!("{name} near me"),
                    format!("{name} opening hours"),
                    format!("{name} {kind} near me"),
                ] {
                    let params =
                        serde_urlencoded::to_string([("q", query.as_str()), ("focus", "0,0")])
                            .expect("query");
                    let answer = get_ok(&router, &format!("/autocomplete?{params}")).await;
                    let first = answer["features"][0]["properties"]["name"].as_str();
                    assert_eq!(first, Some(name.as_str()), "{query}");
                }
            }
        }
    }

    #[tokio::test]
    async fn a_kind_beside_an_area_or_a_street_is_near_it_and_a_name_there_leads() {
        use crate::record::{PlaceLayer, Record};

        let pack = TempDir::new("beside-an-area-pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        for (id, name, layer, kind, at) in [
            (1, "Springfield", PlaceLayer::Locality, "city", [0.0, 0.4]),
            (
                2,
                "De Quill",
                PlaceLayer::Neighbourhood,
                "suburb",
                [0.05, 0.0],
            ),
        ] {
            let area = crate::http::test_records::place(id, name, kind, at);
            writer
                .add(&Record::Place(layer, area), None)
                .expect("an area");
        }
        for (id, number) in [(3, "1"), (4, "3")] {
            let address = crate::http::test_records::address(number, "Kestrelstraat");
            let house = crate::http::test_records::house(id, [0.09, 0.0], address);
            writer
                .add(&Record::Address(house), None)
                .expect("a house on the street");
        }
        for (id, name, category, at) in [
            (10, "Alpha", "amenity:restaurant", [0.001, 0.0]),
            (11, "Beta", "amenity:restaurant", [0.052, 0.0]),
            (12, "Gamma", "amenity:restaurant", [0.091, 0.0]),
            (13, "Market De Quill", "shop:supermarket", [0.051, 0.0]),
            (14, "McQuill's", "amenity:fast_food", [0.002, 0.0]),
            (15, "McQuill's", "amenity:fast_food", [0.0, 0.41]),
            (16, "Delta", "amenity:fast_food", [0.0, 0.401]),
            (17, "Hotel d'Orangerie", "tourism:hotel", [0.0, 0.405]),
            (18, "Epsilon", "shop:bakery", [0.0, 0.402]),
            (19, "Zeta", "amenity:hospital", [0.003, 0.0]),
            (20, "Weel-Bethesda Hospital", "amenity:hospital", [1.2, 0.0]),
            (21, "Eta", "shop:hairdresser", [0.001, 0.001]),
            (22, "Peels Haarmode", "shop:hairdresser", [0.02, 0.0]),
            (23, "Twintig", "amenity:restaurant", [0.8, 0.0]),
            (24, "De Boerenschuur", "amenity:restaurant", [1.1, 0.0]),
            (25, "Theta", "amenity:boat_rental", [0.02, 0.01]),
            (26, "Public", "amenity:parking", [0.001, 0.001]),
            (27, "Iota", "leisure:swimming_pool", [0.03, 0.0]),
        ] {
            let mut record = poi(id, name, category, at);
            record.brand = (name == "McQuill's").then(|| crate::record::Brand {
                name: name.to_string(),
                wikidata: None,
            });
            if at[1] >= 0.4 {
                record.address = Some(crate::record::AddressComponents {
                    locality: Some("Springfield".to_string()),
                    ..crate::http::test_records::address("1", "Main Street")
                });
            }
            writer.add(&record.into(), None).expect("place");
        }
        writer.finish().expect("finish");
        let jobs = TempDir::new("beside-an-area-jobs");
        let router = build_router(open(&pack, &jobs, Limits::PATIENT), None, None);
        for (query, id) in [
            ("restaurants", 10),
            ("restaurants de quill", 11),
            ("restaurants in de quill", 11),
            ("restaurants kestrelstraat", 12),
            ("restaurants near kestrelstraat", 12),
            ("mcquills", 14),
            ("mcquills springfield", 15),
            ("mcquills in springfield", 15),
            ("mcquill's springfield", 15),
            ("springfield orangerie", 17),
            ("orangerie springfield", 17),
            ("bethesda hospital", 20),
            ("hospital bethesda", 20),
            ("peels hairdresser", 22),
            ("hairdresser peels", 22),
            ("public swimming pools", 27),
            ("restaurant twintig", 23),
            ("twintig restaurant", 23),
            ("boerenschuur", 24),
            ("de boerenschuur", 24),
        ] {
            let params =
                serde_urlencoded::to_string([("q", query), ("focus", "0,0")]).expect("query");
            let is_named = !matches!(id, 10 | 11 | 12 | 27);
            let endpoint = if is_named { "autocomplete" } else { "places" };
            let answer = get_ok(&router, &format!("/{endpoint}?{params}")).await;
            let first = answer["features"][0]["properties"]["id"].as_str();
            let id = format!("osm:node:{id}");
            assert_eq!(first, Some(id.as_str()), "{endpoint} {query}");
        }
    }

    #[tokio::test]
    async fn what_is_asked_for_near_a_landmark_or_a_street_stands_near_it() {
        use crate::record::{ObjectType, Record, RoadClass, StreetRecord};

        const LANDMARKS: [(&str, &str); 6] = [
            ("Zanten Tower", "tourism:attraction"),
            ("Farrow Station", "railway:station"),
            ("Brimdale Museum", "tourism:museum"),
            ("Vosmaer Stadion", "leisure:stadium"),
            ("Башня Жемчуг", "tourism:attraction"),
            ("Πύργος Ζάντεν", "tourism:attraction"),
        ];
        const STREET: &str = "Kestrelstraat";
        const LONG: &str = "Sons of the Quillby Larder";
        const AWAY: f64 = 0.03;
        let pack = TempDir::new("beside-a-landmark-pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        let mut ids = 1..;
        let mut add = |name: &str, category: &str, at: [f64; 2]| {
            let mut record = poi(ids.next().expect("an id"), name, category, at);
            let brand = match category {
                "amenity:fast_food" | "shop:deli" => Some(name),
                "amenity:bicycle_rental" => Some("Quill Bikes"),
                _ => None,
            };
            record.brand = brand.map(|brand| crate::record::Brand {
                name: brand.to_string(),
                wikidata: None,
            });
            if LANDMARKS.contains(&(name, category)) {
                record.prominence = KNOWN;
            }
            writer.add(&record.into(), None).expect("a place");
        };
        let scenes = (0..).map(f64::from).zip(LANDMARKS);
        let scenes = scenes
            .map(|(east, (name, category))| (name, category, [east, 10.0]))
            .collect::<Vec<_>>();
        for (name, category, [lon, lat]) in &scenes {
            add(name, category, [lon + AWAY, *lat]);
            for (step, category) in ["highway:bus_stop", "shop:ticket", "amenity:bicycle_rental"]
                .into_iter()
                .enumerate()
            {
                add(
                    name,
                    category,
                    [lon + AWAY, lat + 0.0001 * (step + 1) as f64],
                );
            }
            for (spot, at) in [("here", *lon), ("there", lon + AWAY)] {
                for (kind, category) in [
                    ("Hotel", "tourism:hotel"),
                    ("Diner", "amenity:restaurant"),
                    ("Quillby", "amenity:fast_food"),
                    (LONG, "shop:deli"),
                ] {
                    let name = if kind.contains("Quillby") {
                        kind.to_string()
                    } else {
                        format!("{kind} {spot}")
                    };
                    add(&name, category, [at + 0.0005, *lat]);
                }
            }
        }
        for (name, category, at) in [
            ("Hotel here", "tourism:hotel", [50.0, 10.0005]),
            ("Hotel there", "tourism:hotel", [50.0 + AWAY, 10.0005]),
        ] {
            add(name, category, at);
        }
        let around_the_corner = vec![
            vec![50.0 - AWAY, 10.0 - AWAY].into(),
            vec![50.0 + AWAY, 10.0 - AWAY].into(),
            vec![50.0 + AWAY, 10.0 + AWAY].into(),
        ];
        let street = StreetRecord {
            other_ways: Default::default(),
            language_names: Vec::new(),
            road_class: RoadClass::Residential,
            alt_names: Vec::new(),
            locality: None,
            name: STREET.to_string(),
            geometry: geojson::Geometry::new(geojson::GeometryValue::LineString {
                coordinates: around_the_corner,
            }),
            representative_point: [50.0 + AWAY, 10.0],
            source: SourceProvenance::osm(ObjectType::Way, 9_000),
        };
        writer.add(&Record::Street(street), None).expect("a street");
        writer.finish().expect("finish");
        let jobs = TempDir::new("beside-a-landmark-jobs");
        let router = build_router(open(&pack, &jobs, Limits::PATIENT), None, None);
        let first_of = async |path: &str, query: String, [lon, lat]: [f64; 2]| {
            let focus = format!("{lon},{lat}");
            let params = [("q", query.as_str()), ("focus", focus.as_str())];
            let params = serde_urlencoded::to_string(params).expect("query");
            let answer = get_ok(&router, &format!("{path}?{params}")).await;
            let place = &answer["features"][0];
            let east = place["geometry"]["coordinates"][0].as_f64();
            let name = place["properties"]["name"].as_str();
            let name = name.unwrap_or_default().to_string();
            (name, east.map(|east| east - lon))
        };
        let first = async |query: String, at| first_of("/places", query, at).await;
        for (landmark, _, at) in scenes {
            for (asked, name) in [
                ("hotel near", "Hotel there"),
                ("restaurants near", "Diner there"),
                ("hotel nahe", "Hotel there"),
                ("restaurant près de", "Diner there"),
                ("hotel cerca de", "Hotel there"),
                ("quillby near", "Quillby"),
                ("sons of the quillby larder near", LONG),
                ("hotel", "Hotel there"),
                ("restaurants", "Diner there"),
            ] {
                let query = format!("{asked} {landmark}");
                let (found, east) = first(query.clone(), at).await;
                assert_eq!(found, name, "{query}");
                assert!(
                    east.is_some_and(|east| east > AWAY / 2.0),
                    "{query} {east:?}"
                );
                let is_a_chain = asked.contains("quillby");
                let suggested = if is_a_chain { name } else { landmark };
                let (found, _) = first_of("/autocomplete", query.clone(), at).await;
                assert_eq!(found, suggested, "{query}");
            }
            assert_eq!(first(landmark.to_string(), at).await.0, landmark);
        }
        for query in ["hotel near kestrelstraat", "hotel kestrelstraat"] {
            assert_eq!(
                first(query.to_string(), [50.0, 10.0]).await.0,
                "Hotel there"
            );
        }
    }

    #[tokio::test]
    async fn the_nearest_branch_of_a_chain_comes_first() {
        let pack = TempDir::new("branches-pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        for (id, east) in (1..).zip([0.09, 0.02, 0.07, 0.03, 0.05]) {
            let record = poi(id, "Quillmart", "shop:supermarket", [east, 0.0]);
            writer.add(&record.into(), None).expect("a branch");
        }
        writer.finish().expect("finish");
        let jobs = TempDir::new("branches-jobs");
        let router = build_router(open(&pack, &jobs, Limits::PATIENT), None, None);
        for focus in ["0,0", "0.1,0", "0.06,0"] {
            let from = focus.split_once(',').expect("focus").0;
            let from = from.parse::<f64>().expect("longitude");
            for query in [
                "quillmart",
                "quillmart near me",
                "quillmart supermarket",
                "quillma",
            ] {
                let params =
                    serde_urlencoded::to_string([("q", query), ("focus", focus)]).expect("query");
                let answer = get_ok(&router, &format!("/autocomplete?{params}")).await;
                let away = answer["features"].as_array().expect("features").iter();
                let away = away
                    .map(|place| {
                        let east = place["geometry"]["coordinates"][0].as_f64();
                        (east.expect("longitude") - from).abs()
                    })
                    .collect::<Vec<_>>();
                assert!(away.len() > 1, "{query} {focus}: {away:?}");
                assert!(away.is_sorted(), "{query} {focus}: {away:?}");
            }
        }
    }

    const KNOWN: crate::record::Prominence = crate::record::Prominence {
        importance: 1,
        linked: true,
        languages: 1,
    };

    #[tokio::test]
    async fn a_name_beside_its_kind_leads_whatever_else_is_near() {
        let pack = TempDir::new("name-beside-kind-pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        for (id, name, category, at) in [
            (1, "Quill East", "railway:station", [0.001, 0.0]),
            (2, "Farrow", "railway:station", [0.05, 0.0]),
            (3, "Lake", "railway:station", [0.06, 0.0]),
            (4, "Lake", "amenity:restaurant", [0.002, 0.0]),
            (5, "Orchwick", "shop:bakery", [0.01, 0.0]),
            (6, "Orchwick", "office:company", [0.03, 0.0]),
            (7, "Plain Offices", "office:company", [0.001, 0.001]),
            (8, "The Brimdale", "amenity:restaurant", [0.001, 0.002]),
            (9, "Brimdale Bagels", "amenity:restaurant", [0.004, 0.0]),
            (
                10,
                "Le Vosmaer g\u{e9}n\u{e9}ral",
                "amenity:bar",
                [0.02, 0.0],
            ),
            (11, "Plain Rings", "shop:jewelry", [0.001, 0.003]),
            (12, "Zanten Armory", "tourism:museum", [0.01, 0.01]),
            (13, "Hair Cuttery", "shop:hairdresser", [0.03, 0.01]),
            (14, "Plain Cuts", "shop:hairdresser", [0.001, 0.004]),
            (15, "Bakeries", "amenity:restaurant", [0.03, 0.02]),
            (19, "Plain Foods", "shop:supermarket", [0.002, 0.004]),
            (16, "Supermarkets", "shop:supermarket", [0.03, 0.03]),
        ] {
            let mut record = poi(id, name, category, at);
            if id == 3 {
                record.prominence = KNOWN;
            }
            record.brand = [5, 6, 13].contains(&id).then(|| crate::record::Brand {
                name: name.to_string(),
                wikidata: None,
            });
            writer.add(&record.into(), None).expect("a place");
        }
        let district = crate::record::PlaceRecord {
            alt_names: Vec::new(),
            name: "Barns".to_string(),
            place_type: "suburb".to_string(),
            geometry: point_geometry(0.04, 0.04),
            source: SourceProvenance::osm(crate::record::ObjectType::Node, 17),
            prominence: crate::record::Prominence::default(),
            wikidata: None,
        };
        let neighbourhood = crate::record::PlaceLayer::Neighbourhood;
        writer
            .add(&crate::record::Record::Place(neighbourhood, district), None)
            .expect("a district");
        writer
            .add(
                &poi(18, "Plain Barn", "building:barn", [0.001, 0.005]).into(),
                None,
            )
            .expect("a barn");
        writer.finish().expect("finish");
        let jobs = TempDir::new("name-beside-kind-jobs");
        let router = build_router(open(&pack, &jobs, Limits::PATIENT), None, None);
        for (query, first) in [
            ("train station farrow", vec!["Farrow"]),
            ("farrow train station", vec!["Farrow"]),
            ("train station lake", vec!["Lake"]),
            ("orchwick office", vec!["Orchwick", "Orchwick"]),
            ("brimdale bagels restaurant", vec!["Brimdale Bagels"]),
            ("vosmaer ge", vec!["Le Vosmaer g\u{e9}n\u{e9}ral"]),
            ("zanten armoury near me", vec!["Zanten Armory"]),
            ("hair cuttery", vec!["Hair Cuttery", "Plain Cuts"]),
            ("hair cuttery near me", vec!["Hair Cuttery", "Plain Cuts"]),
            ("bakeries", vec!["Bakeries", "Orchwick"]),
            ("bakery", vec!["Orchwick"]),
            ("supermarkets near me", vec!["Plain Foods"]),
            ("barns", vec!["Barns"]),
        ] {
            let params = [("q", query), ("focus", "0,0"), ("lang", "en")];
            let params = serde_urlencoded::to_string(params).expect("query");
            for endpoint in ["places", "autocomplete"] {
                let answer = get_ok(&router, &format!("/{endpoint}?{params}")).await;
                let names = answer["features"].as_array().expect("features").iter();
                let names = names.map(|place| place["properties"]["name"].as_str());
                let names = names.take(first.len()).flatten().collect::<Vec<_>>();
                if endpoint == "places" {
                    assert!(
                        query == "vosmaer ge" || names == first,
                        "{query}: {names:?}"
                    );
                } else if !["bakery", "supermarkets near me"].contains(&query) {
                    assert_eq!(names[0], first[0], "{query}");
                }
            }
        }
    }

    #[tokio::test]
    async fn a_place_comes_before_the_stop_or_the_dock_that_carries_its_name() {
        let pack = TempDir::new("stops-pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        for (id, name, category, at) in [
            (1, "Farrow Park", "highway:bus_stop", [0.01, 0.0]),
            (
                2,
                "Botany - Farrow Park",
                "amenity:bicycle_rental",
                [0.011, 0.0],
            ),
            (3, "Farrow Park", "leisure:park", [0.012, 0.0]),
            (4, "Quillby", "highway:bus_stop", [0.01, 0.01]),
            (5, "Quillby", "shop:bakery", [0.09, 0.0]),
            (6, "Orchwick Tower", "highway:bus_stop", [0.02, 0.0]),
            (
                7,
                "Tower of the Orchwick",
                "tourism:attraction",
                [0.021, 0.0],
            ),
        ] {
            let mut record = poi(id, name, category, at);
            if id == 7 {
                record.prominence = KNOWN;
            }
            writer.add(&record.into(), None).expect("a place");
        }
        writer.finish().expect("finish");
        let jobs = TempDir::new("stops-jobs");
        let router = build_router(open(&pack, &jobs, Limits::PATIENT), None, None);
        for (query, first) in [
            ("farrow park", "leisure:park"),
            ("quillby", "highway:bus_stop"),
            ("orchwick tower", "tourism:attraction"),
        ] {
            let params = serde_urlencoded::to_string([("q", query), ("focus", "0,0")]);
            let params = params.expect("query");
            let answer = get_ok(&router, &format!("/autocomplete?{params}")).await;
            let place = &answer["features"][0]["properties"];
            assert_eq!(place["category"].as_str(), Some(first), "{query}: {place}");
        }
    }

    #[tokio::test]
    async fn a_name_of_two_letters_is_found_beside_words_that_say_how_or_what() {
        let pack = TempDir::new("two-letters-pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        for (id, name, category) in [
            (1, "H&M", "shop:clothes"),
            (2, "Q8", "amenity:fuel"),
            (3, "Alpha", "shop:clothes"),
            (4, "Beta", "amenity:fuel"),
            (5, "M. H. Gamma", "shop:clothes"),
            (6, "C&A", "shop:clothes"),
            (7, "De Quill", "shop:clothes"),
            (8, "Farquill", "shop:furniture"),
        ] {
            let at = match id {
                1 | 2 | 6 | 7 => [0.01, 0.0],
                8 => [2.0, 0.0],
                _ => [0.001, 0.0],
            };
            let mut record = poi(id, name, category, at);
            record.brand = [1, 2, 6, 7, 8].contains(&id).then(|| crate::record::Brand {
                name: name.to_string(),
                wikidata: None,
            });
            writer.add(&record.into(), None).expect("place");
        }
        writer.finish().expect("finish");
        let jobs = TempDir::new("two-letters-jobs");
        let router = build_router(open(&pack, &jobs, Limits::PATIENT), None, None);
        for (query, expected) in [
            ("h&m", "H&M"),
            ("h&m near me", "H&M"),
            ("nearest h&m", "H&M"),
            ("h&m clothes shop", "H&M"),
            ("nearest c&a", "C&A"),
            ("h and m", "H&M"),
            ("h and m near me", "H&M"),
            ("h and m clothes shop", "H&M"),
            ("c&a near me", "C&A"),
            ("c&a clothes shop", "C&A"),
            ("de quill clothes shop", "De Quill"),
            ("de quill clothes shop near me", "De Quill"),
            ("nearest farquill", "Farquill"),
            ("farquill near me", "Farquill"),
            ("q8", "Q8"),
            ("q8 near me", "Q8"),
            ("q8 petrol station", "Q8"),
        ] {
            let params =
                serde_urlencoded::to_string([("q", query), ("focus", "0,0")]).expect("query");
            for layer in ["", "&layer=poi"] {
                if layer.is_empty() || !query.contains(' ') {
                    let answer = get_ok(&router, &format!("/autocomplete?{params}{layer}")).await;
                    let first = answer["features"][0]["properties"]["name"].as_str();
                    assert_eq!(first, Some(expected), "{query}{layer}");
                }
            }
        }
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

        let answer = get_ok(&router, "/places?q=%E7%A9%BA%E6%B8%AF&focus=139.7,35.6").await;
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
            ("/autocomplete?q=tori&focus=-79.0,53.0&lang=fi", "Torino"),
            (
                "/places?q=tori&focus=-79.0,53.0&lang=fi",
                "Lamplight Market",
            ),
            (
                "/places?q=tori&focus=-79.0,53.0&lang=FI",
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
    async fn a_lookup_the_client_still_holds_is_answered_without_its_body() {
        let (_jobs, router) = king_router("revalidate");
        for uri in [
            "/geocode?q=10%20King%20Street",
            "/places?q=King%20Street",
            "/autocomplete?q=King",
            "/reverse?lon=-79&lat=43",
        ] {
            let first = send(&router, request("GET", uri)).await;
            assert_eq!(first.status, StatusCode::OK, "{uri}");
            assert_eq!(first.header("cache-control"), Some("no-cache"));
            let etag = first.header("etag").expect("an etag");

            for held in [etag.to_string(), format!("W/\"0\", {etag}")] {
                let again = send(
                    &router,
                    with_headers(
                        "GET",
                        uri,
                        &[("if-none-match", &held), ("accept-encoding", "gzip")],
                    ),
                )
                .await;
                assert_eq!(again.status, StatusCode::NOT_MODIFIED, "{uri}");
                assert!(again.body.is_empty());
                assert_eq!(again.header("etag"), Some(etag));
                assert_eq!(again.header("cache-control"), Some("no-cache"));
                assert_eq!(again.header("vary"), Some("accept-encoding"));
            }

            let another = send(
                &router,
                with_headers("GET", &format!("{uri}&limit=1"), &[("if-none-match", etag)]),
            )
            .await;
            assert_eq!(another.status, StatusCode::OK, "{uri}");
            assert_ne!(another.header("etag"), Some(etag));
        }
    }

    #[tokio::test]
    async fn only_the_answer_to_a_lookup_carries_an_etag() {
        let (_jobs, router) = king_router("revalidate-others");
        for (method, uri, status) in [
            ("GET", "/geocode?q=", StatusCode::BAD_REQUEST),
            ("GET", "/reverse?lon=999&lat=0", StatusCode::BAD_REQUEST),
            ("POST", "/geocode", StatusCode::UNSUPPORTED_MEDIA_TYPE),
            ("GET", "/jobs/none", StatusCode::NOT_FOUND),
            ("GET", "/readyz", StatusCode::OK),
            ("GET", "/version", StatusCode::OK),
        ] {
            let reply = send(
                &router,
                with_headers(method, uri, &[("if-none-match", "*")]),
            )
            .await;
            assert_eq!(reply.status, status, "{method} {uri}");
            assert_eq!(reply.header("etag"), None, "{method} {uri}");
            assert_eq!(reply.header("cache-control"), None, "{method} {uri}");
        }
    }

    #[tokio::test]
    async fn an_answer_held_from_another_pack_is_searched_again() {
        let uri = "/geocode?q=10%20King%20Street";
        let (_jobs, king) = king_router("revalidate-king");
        let (_restarted_jobs, restarted) = king_router("revalidate-restarted");
        let (_other_jobs, other) = features_router("revalidate-other");
        let first = send(&king, request("GET", uri)).await;
        let held = [("if-none-match", first.header("etag").expect("an etag"))];
        for (router, status) in [
            (restarted, StatusCode::NOT_MODIFIED),
            (other, StatusCode::OK),
        ] {
            let again = send(&router, with_headers("GET", uri, &held)).await;
            assert_eq!(again.status, status);
        }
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
