use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File},
    io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use axum::{
    body::{Body, Bytes},
    extract::{Path as UrlPath, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use csv::{ByteRecord, ReaderBuilder, WriterBuilder};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use tokio::{
    sync::{OwnedSemaphorePermit, mpsc as channel, oneshot, watch},
    task,
};
use tokio_util::sync::CancellationToken;

use crate::{
    api::{self, ForwardCollection, ReverseCollection},
    batch::{
        BYTE_ORDER_MARK, SNIFF_BYTES, audit_columns, cell, column_values, compose_query,
        delimiter_of, text,
    },
    http::server::{AppState, GEOCODE, REVERSE},
    http::{
        batch::{self, Item, Lookup, Prepared, RawItem},
        bounds::UPLOAD_STALL_SECONDS,
        openapi::{self, PROBLEM_JSON},
        problem::{InvalidParam, Problem},
        request_id::RequestId,
    },
};

const CSV: &str = "text/csv";
const JSONL: &str = "application/jsonl";
const NDJSON: &str = "application/x-ndjson";

pub(crate) const WINDOW_ROWS: usize = 256;

const IN_FLIGHT_PER_THREAD: usize = 2;

const REPEAT_CACHE_ENTRIES: usize = 100_000;

const STORE_FULL_RETRY_AFTER_SECONDS: u32 = 60;

pub(crate) const STREAM_CHUNK_BYTES: usize = 64 << 10;

/// The lookup every row of a job runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = JobEndpoint)]
pub(crate) enum Endpoint {
    Geocode,
    Reverse,
}

impl Endpoint {
    fn parse(value: &str) -> Option<Self> {
        match value.trim().trim_start_matches('/') {
            "geocode" => Some(Self::Geocode),
            "reverse" => Some(Self::Reverse),
            _ => None,
        }
    }
}

/// A job's file format: CSV, or one JSON object a line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = JobFormat)]
pub(crate) enum Format {
    Csv,
    Jsonl,
}

impl Format {
    fn media_type(self) -> &'static str {
        match self {
            Self::Csv => CSV,
            Self::Jsonl => JSONL,
        }
    }

    fn of(media_type: &str) -> Option<Self> {
        let media_type = media_type.trim();
        if media_type.eq_ignore_ascii_case(CSV) {
            Some(Self::Csv)
        } else if media_type.eq_ignore_ascii_case(JSONL) || media_type.eq_ignore_ascii_case(NDJSON)
        {
            Some(Self::Jsonl)
        } else {
            None
        }
    }

    fn accepted(headers: &HeaderMap) -> Option<Self> {
        headers
            .get(header::ACCEPT)?
            .to_str()
            .ok()?
            .split(',')
            .find_map(|range| Self::of(range.split(';').next().unwrap_or_default()))
    }
}

/// Where a job is: running, or stopped and how.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = JobState)]
pub(crate) enum Status {
    Running,
    Completed,
    Cancelled,
    Failed,
}

/// How a job's rows went.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, utoipa::ToSchema)]
#[schema(as = JobSummary)]
pub(crate) struct Summary {
    pub(crate) total: usize,
    /// Rows answered with a 200.
    pub(crate) succeeded: usize,
    /// Rows answered with an error.
    pub(crate) failed: usize,
}

/// A job as `GET /jobs/{id}` shows it, and as it is kept on disk.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
#[schema(as = JobStatus)]
pub(crate) struct JobStatusJson {
    id: String,
    endpoint: Endpoint,
    status: Status,
    input_format: Format,
    output_format: Format,
    /// Rows answered so far.
    summary: Summary,
    /// Unix seconds.
    created_at: u64,
    /// Unix seconds, once the job stops.
    #[serde(skip_serializing_if = "Option::is_none")]
    completed_at: Option<u64>,
    /// When the results are deleted. Set once the job stops.
    #[serde(skip_serializing_if = "Option::is_none")]
    expires_at: Option<u64>,
    results_url: String,
    /// Why a failed job stopped.
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(into = "JobStatusJson", try_from = "JobStatusJson")]
pub(crate) struct JobStatus {
    pub(crate) id: String,
    pub(crate) endpoint: Endpoint,
    pub(crate) input_format: Format,
    pub(crate) output_format: Format,
    pub(crate) summary: Summary,
    pub(crate) created_at: u64,
    pub(crate) results_url: String,
    pub(crate) lifecycle: Lifecycle,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Lifecycle {
    Running,
    Stopped {
        at: u64,
        expires_at: u64,
        outcome: Outcome,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    Completed,
    Cancelled,
    Failed { error: String },
}

impl Lifecycle {
    fn stopped(now: u64, retention: Duration, outcome: Outcome) -> Self {
        Self::Stopped {
            at: now,
            expires_at: now + retention.as_secs(),
            outcome,
        }
    }

    pub(crate) fn status(&self) -> Status {
        match self {
            Self::Running => Status::Running,
            Self::Stopped { outcome, .. } => match outcome {
                Outcome::Completed => Status::Completed,
                Outcome::Cancelled => Status::Cancelled,
                Outcome::Failed { .. } => Status::Failed,
            },
        }
    }

    pub(crate) fn stopped_at(&self) -> Option<u64> {
        match self {
            Self::Running => None,
            Self::Stopped { at, .. } => Some(*at),
        }
    }

    pub(crate) fn error(&self) -> Option<&str> {
        match self {
            Self::Stopped {
                outcome: Outcome::Failed { error },
                ..
            } => Some(error),
            _ => None,
        }
    }

    fn expired(&self, now: u64) -> bool {
        matches!(self, Self::Stopped { expires_at, .. } if *expires_at <= now)
    }
}

impl From<JobStatus> for JobStatusJson {
    fn from(job: JobStatus) -> Self {
        let status = job.lifecycle.status();
        let (completed_at, expires_at, error) = match job.lifecycle {
            Lifecycle::Running => (None, None, None),
            Lifecycle::Stopped {
                at,
                expires_at,
                outcome,
            } => {
                let error = match outcome {
                    Outcome::Failed { error } => Some(error),
                    Outcome::Completed | Outcome::Cancelled => None,
                };
                (Some(at), Some(expires_at), error)
            }
        };
        Self {
            id: job.id,
            endpoint: job.endpoint,
            status,
            input_format: job.input_format,
            output_format: job.output_format,
            summary: job.summary,
            created_at: job.created_at,
            completed_at,
            expires_at,
            results_url: job.results_url,
            error,
        }
    }
}

impl TryFrom<JobStatusJson> for JobStatus {
    type Error = &'static str;

    fn try_from(json: JobStatusJson) -> Result<Self, Self::Error> {
        let outcome = match (json.status, json.error) {
            (Status::Running, None) => None,
            (Status::Completed, None) => Some(Outcome::Completed),
            (Status::Cancelled, None) => Some(Outcome::Cancelled),
            (Status::Failed, Some(error)) => Some(Outcome::Failed { error }),
            (Status::Failed, None) => return Err("a failed job states its error"),
            (Status::Running | Status::Completed | Status::Cancelled, Some(_)) => {
                return Err("only a failed job states an error");
            }
        };
        let lifecycle = match (outcome, json.completed_at, json.expires_at) {
            (None, None, None) => Lifecycle::Running,
            (Some(outcome), Some(at), Some(expires_at)) => Lifecycle::Stopped {
                at,
                expires_at,
                outcome,
            },
            _ => return Err("a job states its stop time and expiry once it stops, and not before"),
        };
        Ok(Self {
            id: json.id,
            endpoint: json.endpoint,
            input_format: json.input_format,
            output_format: json.output_format,
            summary: json.summary,
            created_at: json.created_at,
            results_url: json.results_url,
            lifecycle,
        })
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct Progress {
    bytes: u64,
    done: bool,
}

pub(crate) struct Job {
    status: Mutex<JobStatus>,
    progress: watch::Sender<Progress>,
    cancel: Arc<AtomicBool>,
    deleted: AtomicBool,
    results: PathBuf,
    record: PathBuf,
}

impl Job {
    pub(crate) fn snapshot(&self) -> JobStatus {
        self.status.lock().expect("job status").clone()
    }

    pub(crate) fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    fn expired(&self, now: u64) -> bool {
        self.status
            .lock()
            .expect("job status")
            .lifecycle
            .expired(now)
    }

    pub(crate) async fn ended(&self) {
        let mut progress = self.progress.subscribe();
        let _ = progress.wait_for(|progress| progress.done).await;
    }

    #[cfg(test)]
    pub(crate) async fn answered_rows(&self, rows: usize) {
        let mut progress = self.progress.subscribe();
        loop {
            let status = self.snapshot();
            if status.summary.total >= rows || status.lifecycle != Lifecycle::Running {
                return;
            }
            progress
                .changed()
                .await
                .expect("the job owns the progress sender");
        }
    }

    pub(crate) fn open_results(&self) -> io::Result<File> {
        File::open(&self.results)
    }

    #[cfg(test)]
    pub(crate) fn results_path(&self) -> &std::path::Path {
        &self.results
    }

    fn save(&self, status: &JobStatus) {
        if let Ok(json) = serde_json::to_vec(status) {
            let _ = fs::write(&self.record, json);
        }
    }

    fn remove_files(&self) {
        let _ = fs::remove_file(&self.record);
        let _ = fs::remove_file(&self.results);
    }
}

pub(crate) struct JobStore {
    dir: PathBuf,
    jobs: Mutex<HashMap<String, Arc<Job>>>,
}

impl JobStore {
    pub(crate) fn open(dir: PathBuf, retention: Duration) -> io::Result<Self> {
        fs::create_dir_all(&dir)?;
        let store = Self {
            dir,
            jobs: Mutex::new(HashMap::new()),
        };
        let now = unix_now();
        let mut kept = Vec::new();
        for entry in fs::read_dir(&store.dir)?.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Some(mut status) = fs::read(&path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<JobStatus>(&bytes).ok())
            else {
                let _ = fs::remove_file(&path);
                continue;
            };
            if status.lifecycle == Lifecycle::Running {
                status.lifecycle = Lifecycle::stopped(
                    now,
                    retention,
                    Outcome::Failed {
                        error: "the server restarted while the job ran".to_string(),
                    },
                );
            }
            let job = store.job(status);
            if job.expired(now) {
                job.remove_files();
                continue;
            }
            job.save(&job.snapshot());
            let bytes = fs::metadata(&job.results).map_or(0, |meta| meta.len());
            job.progress.send_replace(Progress { bytes, done: true });
            kept.push(job);
        }
        let mut jobs = store.jobs.lock().expect("jobs");
        for job in kept {
            let id = job.snapshot().id;
            jobs.insert(id, job);
        }
        drop(jobs);
        store.remove_orphans();
        Ok(store)
    }

    fn job(&self, status: JobStatus) -> Arc<Job> {
        let results = self.dir.join(format!("{}.results", status.id));
        let record = self.dir.join(format!("{}.json", status.id));
        Arc::new(Job {
            status: Mutex::new(status),
            progress: watch::Sender::new(Progress::default()),
            cancel: Arc::new(AtomicBool::new(false)),
            deleted: AtomicBool::new(false),
            results,
            record,
        })
    }

    fn remove_orphans(&self) {
        let jobs = self.jobs.lock().expect("jobs");
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let orphan = path.extension().and_then(|ext| ext.to_str()) == Some("results")
                && path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .is_none_or(|id| !jobs.contains_key(id));
            if orphan {
                let _ = fs::remove_file(path);
            }
        }
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    pub(crate) fn status(&self, id: &str) -> Option<JobStatus> {
        self.get(id).map(|job| job.snapshot())
    }

    pub(crate) fn cancel(&self, id: &str) -> Option<JobStatus> {
        let job = self.get(id)?;
        job.cancel();
        Some(job.snapshot())
    }

    pub(crate) fn results_path(&self, id: &str) -> Option<PathBuf> {
        self.get(id).map(|job| job.results.clone())
    }

    pub(crate) fn get(&self, id: &str) -> Option<Arc<Job>> {
        let job = self.jobs.lock().expect("jobs").get(id).cloned()?;
        if job.expired(unix_now()) {
            self.remove(id);
            return None;
        }
        Some(job)
    }

    fn used_bytes(&self) -> u64 {
        self.jobs
            .lock()
            .expect("jobs")
            .values()
            .map(|job| job.progress.borrow().bytes)
            .sum()
    }

    fn insert(&self, job: Arc<Job>) {
        let id = job.snapshot().id;
        self.jobs.lock().expect("jobs").insert(id, job);
    }

    pub(crate) fn remove(&self, id: &str) -> Option<Arc<Job>> {
        let job = self.jobs.lock().expect("jobs").remove(id)?;
        {
            let _status = job.status.lock().expect("job status");
            job.deleted.store(true, Ordering::Relaxed);
            job.cancel.store(true, Ordering::Relaxed);
            if job.progress.borrow().done {
                job.remove_files();
            }
        }
        Some(job)
    }

    pub(crate) fn sweep(&self) {
        let now = unix_now();
        let expired = self
            .jobs
            .lock()
            .expect("jobs")
            .iter()
            .filter(|(_, job)| job.expired(now))
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        for id in expired {
            self.remove(&id);
        }
    }

    pub(crate) fn cancel_running(&self) {
        for job in self.running() {
            job.cancel();
        }
    }

    pub(crate) async fn stopped(&self) {
        for job in self.running() {
            job.ended().await;
        }
    }

    fn running(&self) -> Vec<Arc<Job>> {
        self.jobs
            .lock()
            .expect("jobs")
            .values()
            .filter(|job| !job.progress.borrow().done)
            .cloned()
            .collect()
    }
}

pub(crate) trait Answer: Serialize + Clone + Send + Sync + 'static {
    fn columns(&self) -> (&'static str, String, Vec<String>);
}

impl Answer for ForwardCollection {
    fn columns(&self) -> (&'static str, String, Vec<String>) {
        let feature = self.features.first();
        let status = match feature {
            Some(feature) if feature.properties.fallback => "fallback",
            Some(_) => "resolved",
            None => "unresolved",
        };
        let values = column_values(feature);
        (status, self.geocoding.query.clone(), values)
    }
}

impl Answer for ReverseCollection {
    fn columns(&self) -> (&'static str, String, Vec<String>) {
        let feature = self.features.first();
        let status = if feature.is_some() {
            "resolved"
        } else {
            "unresolved"
        };
        let point = self.geocoding.point;
        let values = api::reverse_flat_columns(feature)
            .into_iter()
            .map(|(_, value)| value)
            .collect();
        (status, format!("{},{}", point.lon, point.lat), values)
    }
}

#[derive(Debug, Default)]
struct Columns {
    address: Vec<usize>,
    locality: Option<usize>,
    region: Option<usize>,
    postcode: Option<usize>,
    lat: Option<usize>,
    lon: Option<usize>,
}

const COLUMN_PARAMETERS: [&str; 6] = ["address", "locality", "region", "postcode", "lat", "lon"];

const ADDRESS_HEADERS: [&str; 8] = [
    "address",
    "streetaddress",
    "address1",
    "addressline1",
    "street",
    "fulladdress",
    "addr",
    "location",
];
const LOCALITY_HEADERS: [&str; 5] = ["locality", "city", "town", "municipality", "village"];
const REGION_HEADERS: [&str; 4] = ["region", "state", "province", "stateprovince"];
const POSTCODE_HEADERS: [&str; 6] = [
    "postcode",
    "postalcode",
    "zip",
    "zipcode",
    "postal",
    "postcodezip",
];
const LAT_HEADERS: [&str; 2] = ["lat", "latitude"];
const LON_HEADERS: [&str; 4] = ["lon", "lng", "long", "longitude"];

fn header_key(name: &str) -> String {
    name.chars()
        .filter(|c| !matches!(c, ' ' | '-' | '_'))
        .flat_map(char::to_lowercase)
        .collect()
}

impl Columns {
    fn resolve(
        headers: &[String],
        named: &[(String, String)],
        endpoint: Option<Endpoint>,
    ) -> Result<(Endpoint, Self), Problem> {
        let keys = headers
            .iter()
            .map(|name| header_key(name))
            .collect::<Vec<_>>();
        let find = |name: &str| -> Result<usize, Problem> {
            let wanted = header_key(name);
            keys.iter().position(|key| *key == wanted).ok_or_else(|| {
                Problem::malformed_parameter(format!(
                    "the CSV has no column {name:?}; its columns are {}",
                    headers.join(", ")
                ))
                .with_invalid_params(vec![InvalidParam::new(name, "no such column")])
            })
        };
        let guess = |names: &[&str]| keys.iter().position(|key| names.contains(&key.as_str()));

        let mut columns = Self::default();
        for (parameter, value) in named {
            let slot = match parameter.as_str() {
                "address" => {
                    for name in value.split(',').filter(|name| !name.trim().is_empty()) {
                        columns.address.push(find(name.trim())?);
                    }
                    continue;
                }
                "locality" => &mut columns.locality,
                "region" => &mut columns.region,
                "postcode" => &mut columns.postcode,
                "lat" => &mut columns.lat,
                _ => &mut columns.lon,
            };
            *slot = Some(find(value)?);
        }
        if named.is_empty() {
            columns.address.extend(guess(&ADDRESS_HEADERS));
            columns.locality = guess(&LOCALITY_HEADERS);
            columns.region = guess(&REGION_HEADERS);
            columns.postcode = guess(&POSTCODE_HEADERS);
            columns.lat = guess(&LAT_HEADERS);
            columns.lon = guess(&LON_HEADERS);
        }

        let has_point = columns.lat.is_some() && columns.lon.is_some();
        let endpoint = match endpoint {
            Some(endpoint) => endpoint,
            None if !columns.address.is_empty() => Endpoint::Geocode,
            None if has_point => Endpoint::Reverse,
            None => {
                return Err(Problem::malformed_parameter(format!(
                    "no address or lat and lon columns found; name them with \
                     ?address=, ?lat= and ?lon=. The CSV's columns are {}",
                    headers.join(", ")
                )));
            }
        };
        match endpoint {
            Endpoint::Geocode if columns.address.is_empty() => Err(Problem::malformed_parameter(
                "a geocode job needs an address column; name it with ?address=",
            )),
            Endpoint::Reverse if !has_point => Err(Problem::malformed_parameter(
                "a reverse job needs lat and lon columns; name them with ?lat= and ?lon=",
            )),
            _ => Ok((endpoint, columns)),
        }
    }

    fn item(&self, endpoint: Endpoint, row: &ByteRecord) -> RawItem {
        let cell = |index: Option<usize>| cell(row, index?);
        let mut fields = Vec::new();
        let mut push = |name: &str, value: Option<String>| {
            if let Some(value) = value {
                fields.push((name.to_string(), Value::String(value)));
            }
        };
        match endpoint {
            Endpoint::Geocode => {
                push("address", compose_query(row, &self.address));
                push("locality", cell(self.locality));
                push("region", cell(self.region));
                push("postcode", cell(self.postcode));
            }
            Endpoint::Reverse => {
                push("lat", cell(self.lat));
                push("lon", cell(self.lon));
            }
        }
        RawItem::Fields(fields)
    }
}

struct Upload {
    chunks: channel::Receiver<Result<Bytes, String>>,
    chunk: Bytes,
}

impl Upload {
    fn peek(&mut self, bytes: usize) -> io::Result<Vec<u8>> {
        let mut head = self.chunk.to_vec();
        while head.len() < bytes {
            match self.chunks.blocking_recv() {
                Some(Ok(chunk)) => head.extend_from_slice(&chunk),
                Some(Err(error)) => return Err(io::Error::other(error)),
                None => break,
            }
        }
        self.chunk = Bytes::from(head.clone());
        Ok(head)
    }

    fn skip(&mut self, bytes: usize) {
        self.chunk = self.chunk.slice(bytes.min(self.chunk.len())..);
    }
}

impl Read for Upload {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.chunk.is_empty() {
            match self.chunks.blocking_recv() {
                Some(Ok(chunk)) => self.chunk = chunk,
                Some(Err(error)) => return Err(io::Error::other(error)),
                None => return Ok(0),
            }
        }
        let length = buf.len().min(self.chunk.len());
        buf[..length].copy_from_slice(&self.chunk[..length]);
        self.chunk = self.chunk.slice(length..);
        Ok(length)
    }
}

struct RowIn {
    index: usize,
    id: Option<String>,
    cells: Option<ByteRecord>,
}

struct Answered<A> {
    rows: Vec<RowIn>,
    item: Item<A>,
}

enum Layout {
    Csv {
        headers: ByteRecord,
        columns: Columns,
        delimiter: u8,
        endpoint: Endpoint,
    },
    Jsonl,
}

struct Plan {
    endpoint: Option<Endpoint>,
    named: Vec<(String, String)>,
    shared: Vec<(String, String)>,
}

impl Plan {
    fn read(query: Option<&str>, input: Format) -> Result<Self, Problem> {
        let mut plan = Self {
            endpoint: None,
            named: Vec::new(),
            shared: Vec::new(),
        };
        for (name, value) in batch::shared_parameters(query)? {
            if name == "endpoint" {
                plan.endpoint = Some(Endpoint::parse(&value).ok_or_else(|| {
                    Problem::malformed_parameter("endpoint must be geocode or reverse")
                        .with_invalid_params(vec![InvalidParam::new(
                            "endpoint",
                            "must be geocode or reverse",
                        )])
                })?);
            } else if input == Format::Csv && COLUMN_PARAMETERS.contains(&name.as_str()) {
                plan.named.push((name, value));
            } else {
                plan.shared.push((name, value));
            }
        }
        Ok(plan)
    }
}

/// The query string of `POST /jobs`, as the OpenAPI document lists it.
#[derive(utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[expect(dead_code, reason = "the type only shapes the OpenAPI document")]
pub(crate) struct JobQuery {
    /// The lookup every row runs. Required for JSONL; for CSV, inferred from the columns.
    endpoint: Option<Endpoint>,
    /// CSV only: the column, or comma-separated columns, holding the address.
    #[param(example = "street")]
    address: Option<String>,
    /// CSV only: the town column.
    locality: Option<String>,
    /// CSV only: the region column.
    region: Option<String>,
    /// CSV only: the postcode column.
    postcode: Option<String>,
    /// CSV only: the latitude column.
    lat: Option<String>,
    /// CSV only: the longitude column.
    lon: Option<String>,
    /// Comma-separated ISO 3166-1 alpha-2 codes every row is limited to.
    #[param(example = "CA")]
    country: Option<String>,
}

/// Geocode a file
///
/// Geocodes every row of a CSV or JSONL upload. Rows are looked up while the
/// file uploads, and their results stream back in this response: CSV in the
/// order rows were sent, JSONL in the order they finish, each line with its
/// `row`. The results are kept at `Content-Location` for the server's
/// retention, 72 hours by default.
///
/// - CSV: name the columns with `address` (several, comma-separated, are
///   joined), `locality`, `region` and `postcode`, or `lat` and `lon` for
///   reverse. Without them, the header row's names are matched to common
///   ones (`street`, `city`, `zip`, `latitude` and so on). The output is the
///   input with `geocode batch`'s `geocode_*` columns added.
/// - JSONL: each line is a `QUERY /geocode` or `QUERY /reverse` item, and
///   `endpoint` is required.
///
/// Every other query-string parameter, such as `country`, applies to every
/// row. Each row's answer is the one its `GET` returns. Send
/// `Prefer: respond-async` to be answered with the job's status once the
/// upload is in, instead of with the results.
#[utoipa::path(
    post,
    path = "/jobs",
    tag = "Jobs",
    params(
        JobQuery,
        ("Prefer" = Option<String>, Header,
         description = "`respond-async` to be answered with the job's status once \
                        the upload is in.",
         example = "respond-async"),
        ("Accept" = Option<String>, Header,
         description = "`text/csv` or `application/jsonl`. Defaults to the upload's \
                        own format."),
    ),
    request_body(
        description = "The rows: a CSV with a header row, or one JSON object a line.",
        content(
            (String = "text/csv"),
            (String = "application/jsonl"),
        ),
    ),
    responses(
        (status = 201, description = "The results, streamed as rows finish.",
         headers(
             ("Location" = String, description = "The job."),
             ("Content-Location" = String,
              description = "The results, kept for the server's retention."),
         ),
         content(
             (String = "text/csv"),
             (String = "application/jsonl"),
         )),
        (status = 202, description = "With `Prefer: respond-async`: the upload is in \
                                      and the job runs.",
         body = JobStatusJson,
         headers(("Location" = String, description = "The job."))),
        (status = 400, description = "The CSV has no header row or no column to look \
                                      up, or a parameter is malformed.",
         body = openapi::Problem, content_type = PROBLEM_JSON),
        (status = 413, description = "The declared body is over the server's upload limit.",
         body = openapi::Problem, content_type = PROBLEM_JSON),
        (status = 415, description = "The body is not `text/csv` or `application/jsonl`.",
         body = openapi::Problem, content_type = PROBLEM_JSON),
        (status = 503, description = "Every slot batches and jobs share is taken, or \
                                      the results kept fill the server's job store. \
                                      Retry after the `Retry-After` header's seconds.",
         body = openapi::Problem, content_type = PROBLEM_JSON),
    ),
)]
pub(crate) async fn create(State(state): State<AppState>, request: Request) -> Response {
    start(state, request).await.into_response()
}

pub(crate) async fn start(state: AppState, request: Request) -> Result<Response, Problem> {
    let started = Instant::now();
    let input = batch::media_type(request.headers())
        .and_then(Format::of)
        .ok_or_else(|| Problem::unsupported_media_type("text/csv or application/jsonl"))?;
    let output = Format::accepted(request.headers()).unwrap_or(input);
    let respond_async = prefers_async(request.headers());
    let declared = batch::declared_length(request.headers());
    let max_upload = state.limits().max_job_upload_bytes();
    if declared.is_some_and(|length| length > max_upload) {
        return Err(Problem::body_too_large(
            usize::try_from(max_upload).unwrap_or(usize::MAX),
        ));
    }
    let plan = Plan::read(request.uri().query(), input)?;
    let request_id = RequestId::of(&request);
    let id = uuid::Uuid::new_v4();
    let (job, uploaded_rx) = launch(
        &state,
        id,
        (input, output),
        plan,
        request.into_body(),
        request_id,
        started,
    )
    .await?;
    let id = job.snapshot().id;

    let location = HeaderValue::from_str(&format!("/jobs/{id}"))
        .map_err(|error| Problem::internal(error.into()))?;
    if respond_async {
        let _ = uploaded_rx.await;
        let mut response = (StatusCode::ACCEPTED, axum::Json(job.snapshot())).into_response();
        response.headers_mut().insert(header::LOCATION, location);
        return Ok(response);
    }
    let mut response = (
        StatusCode::CREATED,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static(output.media_type()),
        )],
        tail(job),
    )
        .into_response();
    let results = HeaderValue::from_str(&format!("/jobs/{id}/results"))
        .map_err(|error| Problem::internal(error.into()))?;
    response.headers_mut().insert(header::LOCATION, location);
    response
        .headers_mut()
        .insert(header::CONTENT_LOCATION, results);
    Ok(response)
}

async fn launch(
    state: &AppState,
    id: uuid::Uuid,
    (input, output): (Format, Format),
    plan: Plan,
    body: Body,
    request_id: Option<String>,
    started: Instant,
) -> Result<(Arc<Job>, oneshot::Receiver<()>), Problem> {
    if state.jobs().used_bytes() >= state.limits().max_job_store_bytes() {
        return Err(Problem::busy(STORE_FULL_RETRY_AFTER_SECONDS).with_detail(
            "the server keeps as many job results as it can hold; retry once older ones expire",
        ));
    }
    let Ok(permit) = Arc::clone(state.batch_slots()).try_acquire_owned() else {
        return Err(Problem::busy(1));
    };

    let (chunks_tx, chunks_rx) = channel::channel(32);
    let (uploaded_tx, uploaded_rx) = oneshot::channel();
    tokio::spawn(forward_upload(
        body,
        state.limits().max_job_upload_bytes(),
        state.stopping().clone(),
        chunks_tx,
        uploaded_tx,
    ));
    let mut upload = Upload {
        chunks: chunks_rx,
        chunk: Bytes::new(),
    };

    let (upload, layout, endpoint, plan) = task::spawn_blocking(move || {
        let (layout, endpoint) = read_layout(&mut upload, input, &plan)?;
        Ok::<_, Problem>((upload, layout, endpoint, plan))
    })
    .await??;

    let id = id.simple().to_string();
    let store = state.jobs();
    let job = store.job(JobStatus {
        id: id.clone(),
        endpoint,
        input_format: input,
        output_format: output,
        summary: Summary::default(),
        created_at: unix_now(),
        results_url: format!("/jobs/{id}/results"),
        lifecycle: Lifecycle::Running,
    });
    let file = File::create(&job.results).map_err(|error| Problem::internal(error.into()))?;
    job.save(&job.snapshot());
    store.insert(Arc::clone(&job));

    let run = Run {
        state: state.clone(),
        job: Arc::clone(&job),
        shared: plan.shared,
        output,
        request_id,
        started,
    };
    task::spawn_blocking(move || match endpoint {
        Endpoint::Geocode => run.go(GEOCODE, upload, layout, file, permit),
        Endpoint::Reverse => run.go(REVERSE, upload, layout, file, permit),
    });
    Ok((job, uploaded_rx))
}

pub(crate) async fn submit(
    state: &AppState,
    id: uuid::Uuid,
    endpoint: Endpoint,
    body: Body,
    request_id: Option<String>,
) -> Result<Arc<Job>, Problem> {
    let plan = Plan {
        endpoint: Some(endpoint),
        named: Vec::new(),
        shared: Vec::new(),
    };
    let formats = (Format::Jsonl, Format::Jsonl);
    let (job, _) = launch(state, id, formats, plan, body, request_id, Instant::now()).await?;
    Ok(job)
}

fn prefers_async(headers: &HeaderMap) -> bool {
    headers
        .get_all("prefer")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|preference| preference.trim().eq_ignore_ascii_case("respond-async"))
}

fn read_layout(
    upload: &mut Upload,
    input: Format,
    plan: &Plan,
) -> Result<(Layout, Endpoint), Problem> {
    let unreadable =
        |error: io::Error| Problem::malformed_body(format!("the upload failed: {error}"));
    if input == Format::Jsonl {
        let endpoint = plan.endpoint.ok_or_else(|| {
            Problem::malformed_parameter(
                "a JSONL job names its lookup: ?endpoint=geocode or ?endpoint=reverse",
            )
        })?;
        return Ok((Layout::Jsonl, endpoint));
    }
    let head = upload.peek(SNIFF_BYTES).map_err(unreadable)?;
    let bom = head.starts_with(BYTE_ORDER_MARK);
    if bom {
        upload.skip(BYTE_ORDER_MARK.len());
    }
    let sample = if bom {
        &head[BYTE_ORDER_MARK.len()..]
    } else {
        &head[..]
    };
    let delimiter = delimiter_of(sample);
    let header_line = sample
        .split(|byte| *byte == b'\n')
        .next()
        .unwrap_or_default();
    let mut reader = ReaderBuilder::new()
        .delimiter(delimiter)
        .has_headers(false)
        .from_reader(header_line);
    let mut headers = ByteRecord::new();
    if !reader.read_byte_record(&mut headers).unwrap_or(false) || headers.is_empty() {
        return Err(Problem::malformed_body(
            "the CSV must start with a header row",
        ));
    }
    let names = headers
        .iter()
        .map(|name| text(name).trim().to_string())
        .collect::<Vec<_>>();
    let (endpoint, columns) = Columns::resolve(&names, &plan.named, plan.endpoint)?;
    let layout = Layout::Csv {
        headers,
        columns,
        delimiter,
        endpoint,
    };
    Ok((layout, endpoint))
}

async fn forward_upload(
    body: Body,
    max_bytes: u64,
    stopping: CancellationToken,
    chunks: channel::Sender<Result<Bytes, String>>,
    uploaded: oneshot::Sender<()>,
) {
    let mut stream = body.into_data_stream();
    let mut received = 0u64;
    let stall = Duration::from_secs(UPLOAD_STALL_SECONDS);
    loop {
        let next = tokio::select! {
            next = tokio::time::timeout(stall, stream.next()) => next,
            () = stopping.cancelled() => break,
        };
        let Ok(next) = next else {
            let _ = chunks
                .send(Err(format!("no data for {UPLOAD_STALL_SECONDS} s")))
                .await;
            break;
        };
        let chunk = match next {
            Some(Ok(chunk)) => chunk,
            Some(Err(error)) => {
                let _ = chunks
                    .send(Err(format!("the body broke off: {error}")))
                    .await;
                break;
            }
            None => break,
        };
        received += chunk.len() as u64;
        if received > max_bytes {
            let _ = chunks
                .send(Err(format!("the upload is over {max_bytes} bytes")))
                .await;
            break;
        }
        if chunks.send(Ok(chunk)).await.is_err() {
            break;
        }
    }
    let _ = uploaded.send(());
}

struct Run {
    state: AppState,
    job: Arc<Job>,
    shared: Vec<(String, String)>,
    output: Format,
    request_id: Option<String>,
    started: Instant,
}

impl Run {
    fn go<P, Q, A, K>(
        self,
        lookup: Lookup<P, Q, A, K>,
        upload: Upload,
        layout: Layout,
        file: File,
        permit: OwnedSemaphorePermit,
    ) where
        P: DeserializeOwned + 'static,
        Q: Send + 'static,
        A: Answer,
        K: Ord + 'static,
    {
        let (answers_tx, answers_rx) = mpsc::channel::<Answered<A>>();
        let width = match &layout {
            Layout::Csv { headers, .. } => Some(headers.clone()),
            Layout::Jsonl => None,
        };
        let writer = {
            let job = Arc::clone(&self.job);
            let state = self.state.clone();
            let output = self.output;
            let request_id = self.request_id.clone();
            let started = self.started;
            std::thread::Builder::new()
                .name("job-writer".to_string())
                .spawn(move || {
                    write_results(
                        &job,
                        &state,
                        output,
                        width,
                        file,
                        &answers_rx,
                        request_id.as_deref(),
                        started,
                    )
                })
        };
        let writer = match writer {
            Ok(writer) => writer,
            Err(error) => {
                drop(permit);
                let outcome = Outcome::Failed {
                    error: format!("could not start the writer: {error}"),
                };
                return self.finish(outcome, Ok(()));
            }
        };
        let outcome = self.read(lookup, upload, layout, &answers_tx);
        drop(answers_tx);
        let written = writer
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("the writer panicked")));
        drop(permit);
        self.finish(outcome, written);
    }

    fn read<P, Q, A, K>(
        &self,
        lookup: Lookup<P, Q, A, K>,
        upload: Upload,
        layout: Layout,
        answers: &mpsc::Sender<Answered<A>>,
    ) -> Outcome
    where
        P: DeserializeOwned + 'static,
        Q: Send + 'static,
        A: Answer,
        K: Ord + 'static,
    {
        let in_flight = self.state.batch_pool().current_num_threads() * IN_FLIGHT_PER_THREAD;
        let (tokens_tx, tokens_rx) = mpsc::sync_channel::<()>(in_flight);
        for _ in 0..in_flight {
            let _ = tokens_tx.send(());
        }
        let repeats = Arc::new(Mutex::new(HashMap::<String, Item<A>>::new()));
        let max_rows = self.state.limits().max_job_rows();
        let mut rows = Rows::new(upload, layout);
        let mut index = 0;
        loop {
            if self.job.cancel.load(Ordering::Relaxed) {
                return Outcome::Cancelled;
            }
            let mut window = Vec::with_capacity(WINDOW_ROWS);
            let outcome = loop {
                if window.len() == WINDOW_ROWS {
                    break None;
                }
                if index == max_rows {
                    break Some(Outcome::Failed {
                        error: format!(
                            "a job holds at most {max_rows} rows; the rest were not read"
                        ),
                    });
                }
                match rows.next() {
                    Ok(Some((cells, item))) => {
                        window.push((index, cells, item));
                        index += 1;
                    }
                    Ok(None) => break Some(Outcome::Completed),
                    Err(error) => break Some(Outcome::Failed { error }),
                }
            };

            let mut groups = HashMap::<String, (K, Q, Vec<RowIn>)>::new();
            for (index, cells, item) in window {
                let prepared = match item {
                    Ok(item) => batch::prepare(&self.state, lookup, &self.shared, item),
                    Err(problem) => Prepared::Failed { id: None, problem },
                };
                match prepared {
                    Prepared::Failed { id, problem } => {
                        let row = RowIn {
                            index,
                            id: id.clone(),
                            cells,
                        };
                        let _ = answers.send(Answered {
                            rows: vec![row],
                            item: Item::failed(id, problem),
                        });
                    }
                    Prepared::Ready { id, key, query } => {
                        let row = RowIn { index, id, cells };
                        if let Some(item) = repeats.lock().expect("repeats").get(&key).cloned() {
                            let _ = answers.send(Answered {
                                rows: vec![row],
                                item,
                            });
                        } else if let Some((_, _, rows)) = groups.get_mut(&key) {
                            rows.push(row);
                        } else {
                            groups.insert(key, ((lookup.place)(&query), query, vec![row]));
                        }
                    }
                }
            }
            let mut groups = groups.into_iter().collect::<Vec<_>>();
            groups.sort_by(|(_, (left, ..)), (_, (right, ..))| left.cmp(right));
            for (key, (_, query, rows)) in groups {
                if tokens_rx.recv().is_err() {
                    break;
                }
                let state = self.state.clone();
                let answers = answers.clone();
                let tokens = tokens_tx.clone();
                let repeats = Arc::clone(&repeats);
                let job = Arc::clone(&self.job);
                self.state.batch_pool().spawn(move || {
                    if !job.cancel.load(Ordering::Relaxed) {
                        let item = batch::look_up(&state, lookup, None, query, &job.cancel);
                        if !job.cancel.load(Ordering::Relaxed) {
                            if item.status != StatusCode::SERVICE_UNAVAILABLE.as_u16() {
                                let mut repeats = repeats.lock().expect("repeats");
                                if repeats.len() >= REPEAT_CACHE_ENTRIES {
                                    repeats.clear();
                                }
                                repeats.insert(key, item.clone());
                            }
                            let _ = answers.send(Answered { rows, item });
                        }
                    }
                    let _ = tokens.send(());
                });
            }
            if let Some(outcome) = outcome {
                return outcome;
            }
        }
    }

    fn finish(self, outcome: Outcome, written: io::Result<()>) {
        let now = unix_now();
        let mut status = self.job.status.lock().expect("job status");
        let outcome = match (outcome, written) {
            (_, Err(error)) => Outcome::Failed {
                error: format!("writing results failed: {error}"),
            },
            (Outcome::Completed | Outcome::Failed { .. }, Ok(()))
                if self.job.cancel.load(Ordering::Relaxed) =>
            {
                Outcome::Cancelled
            }
            (outcome, Ok(())) => outcome,
        };
        status.lifecycle = Lifecycle::stopped(now, self.state.limits().job_retention(), outcome);
        if self.job.deleted.load(Ordering::Relaxed) {
            self.job.remove_files();
        } else {
            self.job.save(&status);
        }
        self.job
            .progress
            .send_modify(|progress| progress.done = true);
    }
}

struct Rows {
    csv: Option<(csv::Reader<Upload>, Columns, Endpoint)>,
    jsonl: Option<BufReader<Upload>>,
    line: String,
}

type Row = (Option<ByteRecord>, Result<RawItem, Problem>);

impl Rows {
    fn new(upload: Upload, layout: Layout) -> Self {
        match layout {
            Layout::Csv {
                columns,
                delimiter,
                endpoint,
                ..
            } => {
                let reader = ReaderBuilder::new()
                    .delimiter(delimiter)
                    .has_headers(true)
                    .flexible(true)
                    .from_reader(upload);
                Self {
                    csv: Some((reader, columns, endpoint)),
                    jsonl: None,
                    line: String::new(),
                }
            }
            Layout::Jsonl => Self {
                csv: None,
                jsonl: Some(BufReader::new(upload)),
                line: String::new(),
            },
        }
    }

    fn next(&mut self) -> Result<Option<Row>, String> {
        if let Some((reader, columns, endpoint)) = &mut self.csv {
            let mut record = ByteRecord::new();
            return match reader.read_byte_record(&mut record) {
                Ok(true) => {
                    let item = columns.item(*endpoint, &record);
                    Ok(Some((Some(record), Ok(item))))
                }
                Ok(false) => Ok(None),
                Err(error) => Err(format!("the CSV could not be read: {error}")),
            };
        }
        let Some(reader) = &mut self.jsonl else {
            return Ok(None);
        };
        loop {
            self.line.clear();
            match reader.read_line(&mut self.line) {
                Ok(0) => return Ok(None),
                Ok(_) if self.line.trim().is_empty() => {}
                Ok(_) => {
                    let item = serde_json::from_str::<RawItem>(&self.line)
                        .map_err(|_| Problem::malformed_body("the line is not JSON"));
                    return Ok(Some((None, item)));
                }
                Err(error) => return Err(format!("the upload failed: {error}")),
            }
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "each argument is a separate part of the job output"
)]
fn write_results<A: Answer>(
    job: &Job,
    state: &AppState,
    output: Format,
    headers: Option<ByteRecord>,
    file: File,
    answers: &mpsc::Receiver<Answered<A>>,
    request_id: Option<&str>,
    started: Instant,
) -> io::Result<()> {
    let mut sink = Sink::new(file);
    let width = headers.as_ref().map_or(0, ByteRecord::len);
    let mut csv = match output {
        Format::Csv => {
            let mut header = headers.unwrap_or_else(|| ByteRecord::from(vec!["row", "id"]));
            for column in audit_columns() {
                header.push_field(column.as_bytes());
            }
            sink.write(&csv_line(&header)?)?;
            Some(BTreeMap::<usize, Vec<u8>>::new())
        }
        Format::Jsonl => None,
    };
    let mut next_row = 0;
    let publish = |sink: &mut Sink| -> io::Result<()> {
        sink.flush()?;
        let bytes = sink.written;
        job.progress.send_modify(|progress| progress.bytes = bytes);
        Ok(())
    };

    let mut handle = |answered: Answered<A>, sink: &mut Sink| -> io::Result<()> {
        for row in answered.rows {
            let mut item = answered.item.clone();
            item.id.clone_from(&row.id);
            count(job, state, &mut item, row.index, request_id, started);
            if let Some(pending) = &mut csv {
                pending.insert(row.index, csv_row(&row, width, &item)?);
                while let Some(bytes) = pending.remove(&next_row) {
                    sink.write(&bytes)?;
                    next_row += 1;
                }
            } else {
                let mut line = serde_json::to_vec(&Line {
                    row: row.index,
                    item: &item,
                })?;
                line.push(b'\n');
                sink.write(&line)?;
            }
        }
        Ok(())
    };

    while let Ok(answered) = answers.recv() {
        handle(answered, &mut sink)?;
        while let Ok(answered) = answers.try_recv() {
            handle(answered, &mut sink)?;
        }
        publish(&mut sink)?;
    }
    if let Some(pending) = csv {
        for bytes in pending.into_values() {
            sink.write(&bytes)?;
        }
    }
    publish(&mut sink)
}

fn count<A>(
    job: &Job,
    state: &AppState,
    item: &mut Item<A>,
    index: usize,
    request_id: Option<&str>,
    started: Instant,
) {
    let mut status = job.status.lock().expect("job status");
    status.summary.total += 1;
    let Some(error) = item.error.take() else {
        status.summary.succeeded += 1;
        return;
    };
    status.summary.failed += 1;
    drop(status);
    item.error = Some(batch::failed_item(
        state, "/jobs", index, request_id, started, error,
    ));
}

#[derive(Serialize)]
struct Line<'a, A> {
    row: usize,
    #[serde(flatten)]
    item: &'a Item<A>,
}

fn csv_row<A: Answer>(row: &RowIn, width: usize, item: &Item<A>) -> io::Result<Vec<u8>> {
    let mut record = ByteRecord::new();
    if let Some(cells) = &row.cells {
        for index in 0..width.max(cells.len()) {
            record.push_field(cells.get(index).unwrap_or_default());
        }
    } else {
        record.push_field(row.index.to_string().as_bytes());
        record.push_field(row.id.as_deref().unwrap_or_default().as_bytes());
    }
    let (status, query, values, reason) = match (&item.response, &item.error) {
        (Some(answer), _) => {
            let (status, query, values) = answer.columns();
            let reason = if status == "unresolved" {
                "no match".to_string()
            } else {
                String::new()
            };
            (status, query, values, reason)
        }
        (None, error) => {
            let reason = error.as_ref().map_or_else(String::new, |error| {
                let code = error.error_code().as_str();
                match error.detail() {
                    Some(detail) => format!("{code}: {detail}"),
                    None => code.to_string(),
                }
            });
            let values = column_values(None);
            ("error", String::new(), values, reason)
        }
    };
    record.push_field(status.as_bytes());
    record.push_field(query.as_bytes());
    for value in &values {
        record.push_field(value.as_bytes());
    }
    record.push_field(reason.as_bytes());
    csv_line(&record)
}

fn csv_line(record: &ByteRecord) -> io::Result<Vec<u8>> {
    let mut writer = WriterBuilder::new().flexible(true).from_writer(Vec::new());
    writer.write_byte_record(record)?;
    writer.into_inner().map_err(csv::IntoInnerError::into_error)
}

struct Sink {
    file: BufWriter<File>,
    written: u64,
}

impl Sink {
    fn new(file: File) -> Self {
        Self {
            file: BufWriter::new(file),
            written: 0,
        }
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.file.write_all(bytes)?;
        self.written += bytes.len() as u64;
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

fn tail(job: Arc<Job>) -> Body {
    let progress = job.progress.subscribe();
    let stream = futures_util::stream::unfold(
        (job, progress, 0u64, None::<File>),
        |(job, mut progress, offset, file)| async move {
            loop {
                let now = *progress.borrow_and_update();
                if now.bytes > offset {
                    let path = job.results.clone();
                    let wanted = (now.bytes - offset).min(STREAM_CHUNK_BYTES as u64) as usize;
                    let read = task::spawn_blocking(move || -> io::Result<(File, Vec<u8>)> {
                        let mut file = match file {
                            Some(file) => file,
                            None => File::open(path)?,
                        };
                        file.seek(SeekFrom::Start(offset))?;
                        let mut chunk = vec![0; wanted];
                        file.read_exact(&mut chunk)?;
                        Ok((file, chunk))
                    })
                    .await
                    .unwrap_or_else(|error| Err(io::Error::other(error)));
                    return Some(match read {
                        Ok((file, chunk)) => {
                            let next = offset + chunk.len() as u64;
                            (Ok(Bytes::from(chunk)), (job, progress, next, Some(file)))
                        }
                        Err(error) => (Err(error), (job, progress, u64::MAX, None)),
                    });
                }
                if now.done || offset == u64::MAX {
                    return None;
                }
                if progress.changed().await.is_err() {
                    return None;
                }
            }
        },
    );
    Body::from_stream(stream.fuse())
}

pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

fn no_such_job() -> Problem {
    Problem::not_found().with_detail("no job with this id; it may have expired")
}

/// Get a job
///
/// Returns a job's status and how many rows it has answered.
#[utoipa::path(
    get,
    path = "/jobs/{id}",
    tag = "Jobs",
    params(("id" = String, Path, description = "The job's id.")),
    responses(
        (status = 200, description = "The job.", body = JobStatusJson),
        (status = 404, description = "No job has this id, or it expired.",
         body = openapi::Problem, content_type = PROBLEM_JSON),
    ),
)]
pub(crate) async fn status(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
) -> Result<Response, Problem> {
    let status = state.jobs().status(&id).ok_or_else(no_such_job)?;
    Ok(axum::Json(status).into_response())
}

/// Get a job's results
///
/// Returns everything the job has written so far, then the rest as it is
/// written, until the job stops.
#[utoipa::path(
    get,
    path = "/jobs/{id}/results",
    tag = "Jobs",
    params(("id" = String, Path, description = "The job's id.")),
    responses(
        (status = 200, description = "The results, in the job's output format.",
         content(
             (String = "text/csv"),
             (String = "application/jsonl"),
         )),
        (status = 404, description = "No job has this id, or it expired.",
         body = openapi::Problem, content_type = PROBLEM_JSON),
    ),
)]
pub(crate) async fn results(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
) -> Result<Response, Problem> {
    let job = state.jobs().get(&id).ok_or_else(no_such_job)?;
    let output = job.snapshot().output_format;
    Ok((
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static(output.media_type()),
        )],
        tail(job),
    )
        .into_response())
}

/// Cancel a job
///
/// Stops reading and looking up rows. The rows already answered are kept.
#[utoipa::path(
    post,
    path = "/jobs/{id}/cancel",
    tag = "Jobs",
    params(("id" = String, Path, description = "The job's id.")),
    responses(
        (status = 200, description = "The job, stopping.", body = JobStatusJson),
        (status = 404, description = "No job has this id, or it expired.",
         body = openapi::Problem, content_type = PROBLEM_JSON),
    ),
)]
pub(crate) async fn cancel(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
) -> Result<Response, Problem> {
    let status = state.jobs().cancel(&id).ok_or_else(no_such_job)?;
    Ok(axum::Json(status).into_response())
}

/// Delete a job
///
/// Cancels the job if it is running, and deletes its results.
#[utoipa::path(
    delete,
    path = "/jobs/{id}",
    tag = "Jobs",
    params(("id" = String, Path, description = "The job's id.")),
    responses(
        (status = 204, description = "Deleted."),
        (status = 404, description = "No job has this id, or it expired.",
         body = openapi::Problem, content_type = PROBLEM_JSON),
    ),
)]
pub(crate) async fn delete(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
) -> Result<Response, Problem> {
    state.jobs().remove(&id).ok_or_else(no_such_job)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

pub(crate) fn default_dir(port: u16) -> PathBuf {
    std::env::temp_dir().join(format!("open-geocode-jobs-{port}"))
}
