mod early;

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        Arc, LazyLock,
        mpsc::{self, RecvTimeoutError},
    },
    time::Duration,
};

use serde::Deserialize;
use serde_json::Value;

use crate::geo::point_geometry;
use crate::{
    builder::osm::containment,
    country::CountryCode,
    error::{Error, Result},
    geo::haversine_m,
    licences,
    memory::{MemoryBudget, Reservation},
    record::{
        AddressComponents, Brand, Contact, LocationPrecision, PoiDetails, PoiRecord,
        SourceProvenance,
    },
    util::{fold::search_key, ordered::map_in_order},
};

use super::{Identity, Place, normalized_phone, normalized_website};
pub(in crate::builder) use early::{EarlyAllowance, EarlyQuery};

const STAC: &str = "https://stac.overturemaps.org/";
const ASSETS: &str = "https://overturemaps-us-west-2.s3.us-west-2.amazonaws.com/";
const CALENDAR: &str = "https://docs.overturemaps.org/release-calendar.json";
pub(in crate::builder) const PUBLICATION_POLICY: u8 = 5;
const CACHE_VERSION: u8 = 4;
const SHARED_PIN_MIN_ROWS: u32 = 25;
const DUCKDB_MIB_PER_WORKER: usize = 64;
const DUCKDB_MIN_MIB: usize = 256;
const DUCKDB_MAX_MIB: usize = 2_048;
const DUCKDB_POLL_INTERVAL: Duration = Duration::from_millis(200);
const VERIFIED_PIN_TOLERANCE_M: f64 = 15.0;
const ROWS_PER_TASK: usize = 1 << 9;

#[derive(Debug, Clone, Default, serde::Serialize, Deserialize, PartialEq, Eq)]
pub struct Report {
    pub release: String,
    pub candidates: u64,
    #[serde(default)]
    pub admitted: u64,
    pub unknown_licence: u64,
    pub closed_or_low_confidence: u64,
    pub unsupported_category: u64,
    pub invalid: u64,
    #[serde(default)]
    pub uncorroborated: u64,
    #[serde(default)]
    pub shared_pin: u64,
    pub duplicates: u64,
    #[serde(default)]
    pub ambiguous_matches: u64,
    #[serde(default)]
    pub cached: bool,
    pub kept: u64,
}

impl Report {
    fn count(&mut self, rows: &Self) {
        self.candidates += rows.candidates;
        self.unknown_licence += rows.unknown_licence;
        self.closed_or_low_confidence += rows.closed_or_low_confidence;
        self.unsupported_category += rows.unsupported_category;
        self.invalid += rows.invalid;
        self.uncorroborated += rows.uncorroborated;
        self.shared_pin += rows.shared_pin;
    }
}

#[derive(Deserialize)]
struct Calendar {
    releases: Vec<Release>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Release {
    data_version: String,
    schema_version: Option<String>,
}

#[derive(Deserialize)]
struct Collection {
    links: Vec<Link>,
}

#[derive(Deserialize)]
struct Link {
    rel: String,
    href: String,
}

#[derive(Deserialize)]
struct Item {
    bbox: [f64; 4],
    assets: Assets,
}

#[derive(Deserialize)]
struct Assets {
    aws: Asset,
}

#[derive(Deserialize)]
struct Asset {
    href: String,
}

pub(crate) fn check_duckdb() -> Result<()> {
    let output = Command::new("duckdb")
        .args(["-no-agent", "-version"])
        .stdin(Stdio::null())
        .output()
        .map_err(|error| duckdb_start_error(&error))?;
    let version = String::from_utf8_lossy(&output.stdout);
    let major = version
        .split_whitespace()
        .next()
        .and_then(|version| version.strip_prefix('v'))
        .and_then(|version| version.split('.').next())
        .and_then(|major| major.parse::<u32>().ok());
    if output.status.success() && major.is_some_and(|major| major >= 2) {
        return Ok(());
    }
    Err(Error::BadInput(
        "--overture needs DuckDB CLI 2.0 or later on PATH".into(),
    ))
}

pub(in crate::builder) fn latest_release() -> Result<String> {
    check_duckdb()?;
    current_release(json(&agent(), CALENDAR)?)
}

fn current_release(calendar: Calendar) -> Result<String> {
    calendar
        .releases
        .into_iter()
        .filter(|release| {
            release.schema_version.as_deref() == Some("v2.0.0")
                && release.data_version.len() == 12
                && release
                    .data_version
                    .bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'-' | b'.'))
        })
        .map(|release| release.data_version)
        .max()
        .ok_or_else(|| {
            Error::BadInput(
                "Overture has no current Places release with supported schema v2.0.0".into(),
            )
        })
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(30)))
        .timeout_connect(Some(Duration::from_secs(15)))
        .build()
        .into()
}

fn json<T: serde::de::DeserializeOwned>(agent: &ureq::Agent, url: &str) -> Result<T> {
    serde_json::from_slice(&json_body(agent, url)?).map_err(|error| fetch_error(url, &error))
}

#[inline(never)]
fn json_body(agent: &ureq::Agent, url: &str) -> Result<Vec<u8>> {
    agent
        .get(url)
        .call()
        .and_then(|mut response| response.body_mut().read_to_vec())
        .map_err(|error| fetch_error(url, &error))
}

fn fetch_error(url: &str, error: &dyn std::fmt::Display) -> Error {
    Error::Fetch {
        url: url.into(),
        message: error.to_string(),
    }
}

fn intersects(a: &[f64; 4], b: &[f64; 4]) -> bool {
    a[0] <= b[2] && a[2] >= b[0] && a[1] <= b[3] && a[3] >= b[1]
}

fn assets(
    release: &str,
    bounds: &[[f64; 4]],
    check: &impl Fn() -> Result<()>,
) -> Result<Vec<String>> {
    let agent = agent();
    let prefix = format!("{STAC}{release}/places/place/");
    let asset_prefix = format!("{ASSETS}release/{release}/theme=places/type=place/");
    let collection: Collection = json(&agent, &format!("{prefix}collection.json"))?;
    let mut count = 0;
    let mut urls = Vec::new();
    for link in collection
        .links
        .into_iter()
        .filter(|link| link.rel == "item")
    {
        count += 1;
        check()?;
        if !link.href.starts_with(&prefix) {
            return Err(Error::BadInput(
                "Overture returned a Places item outside the release".into(),
            ));
        }
        let item: Item = json(&agent, &link.href)?;
        if !bounds.iter().any(|query| intersects(query, &item.bbox)) {
            continue;
        }
        let url = item.assets.aws.href;
        if !url.strip_prefix(&asset_prefix).is_some_and(|key| {
            key.ends_with(".parquet")
                && key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
        }) {
            return Err(Error::BadInput(
                "Overture returned an invalid Places asset".into(),
            ));
        }
        urls.push(url);
    }
    if count == 0 {
        return Err(Error::BadInput(format!(
            "Overture {release} has no Places assets"
        )));
    }
    urls.sort_unstable();
    urls.dedup();
    Ok(urls)
}

struct Engine {
    threads: usize,
    memory: Reservation,
}

impl Engine {
    fn size(workers: usize, available: usize) -> (usize, usize) {
        let workers = workers.max(1);
        let available_mib = available >> 20;
        let memory_mib = workers
            .saturating_mul(DUCKDB_MIB_PER_WORKER)
            .clamp(DUCKDB_MIN_MIB, DUCKDB_MAX_MIB)
            .min(available_mib.max(DUCKDB_MIN_MIB));
        (
            workers.min(memory_mib / DUCKDB_MIB_PER_WORKER),
            memory_mib << 20,
        )
    }

    fn reserve(workers: usize, budget: &Arc<MemoryBudget>) -> Self {
        let (threads, bytes) = Self::size(workers, budget.limit().saturating_sub(budget.used()));
        Self {
            threads,
            memory: Reservation::forced(budget, bytes),
        }
    }

    fn admit(workers: usize, budget: &Arc<MemoryBudget>, leave: usize) -> Option<Self> {
        let available = budget.limit().saturating_sub(budget.used().max(leave));
        let (threads, bytes) = Self::size(workers, available);
        let mut memory = Reservation::empty(budget);
        (bytes <= available && memory.try_grow(bytes)).then_some(Self { threads, memory })
    }
}

fn query(urls: &[String], bounds: &[[f64; 4]], engine: &Engine) -> String {
    let urls = urls
        .iter()
        .map(|url| format!("'{url}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let filter = bounds.iter().map(|[west, south, east, north]| {
        format!("(bbox.xmax >= {west} AND bbox.xmin <= {east} AND bbox.ymax >= {south} AND bbox.ymin <= {north})")
    }).collect::<Vec<_>>().join(" OR ");
    format!(
        "SET threads={threads};
         SET memory_limit='{memory_mib}MiB';
         SET enable_progress_bar=false;
         INSTALL httpfs;
         LOAD httpfs;
         SET http_timeout=30;
         INSTALL spatial;
         LOAD spatial;
         CREATE TEMP TABLE shared_pins AS
             SELECT bbox.xmin AS x, bbox.ymin AS y
             FROM read_parquet([{urls}])
             WHERE {filter}
             GROUP BY x, y
             HAVING count(*) >= {SHARED_PIN_MIN_ROWS}
                AND min(hash(lower(trim(names.primary)))) <> max(hash(lower(trim(names.primary))));
         SET threads=1;
         SET read_ahead_depth=0;
         COPY (
             SELECT id, ST_X(geometry) AS lon, ST_Y(geometry) AS lat, names, basic_category,
                    taxonomy.hierarchy AS taxonomy,
                    confidence, operating_status, shared_pins.x IS NOT NULL AS shared_pin,
                    list_transform(sources, lambda source: {{
                        'property': source.property, 'dataset': source.dataset, 'licence': source.license
                    }}) AS sources,
                    addresses[1] AS address, brand, phones[1] AS phone, websites[1] AS website, emails[1] AS email
             FROM read_parquet([{urls}]) AS places
             LEFT JOIN shared_pins ON places.bbox.xmin = shared_pins.x AND places.bbox.ymin = shared_pins.y
             WHERE {filter}
         ) TO STDOUT (FORMAT JSON);",
        threads = engine.threads,
        memory_mib = engine.memory.bytes() >> 20,
    )
}

fn duckdb_start_error(error: &std::io::Error) -> Error {
    Error::BadInput(format!(
        "--overture needs the DuckDB CLI (duckdb on PATH): {error}"
    ))
}

fn read_places(
    sql: &str,
    scratch: &Path,
    check: &impl Fn() -> Result<()>,
    mut row: impl FnMut(&str) -> Result<()>,
) -> Result<()> {
    let mut child = Command::new("duckdb")
        .args(["-batch", "-bail", "-no-init", "-jsonlines", "-c", sql])
        .current_dir(scratch)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|error| duckdb_start_error(&error))?;
    let output = child.stdout.take().expect("DuckDB output is piped");
    std::thread::scope(|scope| {
        let (send, received) = mpsc::sync_channel(64);
        scope.spawn(move || {
            for line in BufReader::new(output).lines() {
                if send.send(line).is_err() {
                    break;
                }
            }
        });
        let result: Result<()> = (|| {
            loop {
                check()?;
                match received.recv_timeout(DUCKDB_POLL_INTERVAL) {
                    Ok(line) => row(&line?)?,
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
            Ok(())
        })();
        drop(received);
        let status = wait_for_duckdb(&mut child, result, check)?;
        if !status.success() {
            return Err(Error::BadInput(format!(
                "DuckDB failed reading Overture Places ({status})"
            )));
        }
        Ok(())
    })
}

fn wait_for_duckdb(
    child: &mut Child,
    reading: Result<()>,
    check: &impl Fn() -> Result<()>,
) -> Result<ExitStatus> {
    let outcome = reading.and_then(|()| {
        loop {
            check()?;
            if let Some(status) = child.try_wait()? {
                return Ok(status);
            }
            std::thread::sleep(DUCKDB_POLL_INTERVAL);
        }
    });
    if outcome.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    outcome
}

pub(in crate::builder) fn cutline_polygons(json: &Value) -> Option<Vec<&Value>> {
    fn geometry_polygons<'a>(geometry: &'a Value, polygons: &mut Vec<&'a Value>) -> Option<()> {
        let coordinates = geometry.get("coordinates")?;
        match geometry.get("type")?.as_str()? {
            "Polygon" => polygons.push(coordinates),
            "MultiPolygon" => polygons.extend(coordinates.as_array()?),
            _ => return None,
        }
        Some(())
    }

    let mut polygons = Vec::new();
    match json.get("type")?.as_str()? {
        "FeatureCollection" => {
            for feature in json.get("features")?.as_array()? {
                geometry_polygons(feature.get("geometry")?, &mut polygons)?;
            }
        }
        "Feature" => geometry_polygons(json.get("geometry")?, &mut polygons)?,
        _ => geometry_polygons(json, &mut polygons)?,
    }
    Some(polygons)
}

pub(in crate::builder) fn encode_cutline(polygon: &Value) -> Option<([f64; 4], Vec<u8>)> {
    let rings = polygon.as_array()?.as_slice();
    let mut vertices = Vec::new();
    let mut ends = Vec::new();
    let mut bounds = [180.0_f64, 90.0_f64, -180.0_f64, -90.0_f64];
    for ring in rings {
        let ring = ring.as_array()?;
        let start = vertices.len();
        for point in ring {
            let lon = point.get(0)?.as_f64()?;
            let lat = point.get(1)?.as_f64()?;
            if !(-180.0..=180.0).contains(&lon) || !(-90.0..=90.0).contains(&lat) {
                return None;
            }
            bounds = [
                bounds[0].min(lon),
                bounds[1].min(lat),
                bounds[2].max(lon),
                bounds[3].max(lat),
            ];
            vertices.push([containment::fixed(lon), containment::fixed(lat)]);
        }
        if ring.len() < 4 || vertices.get(start) != vertices.last() {
            return None;
        }
        ends.push(u32::try_from(vertices.len()).ok()?);
    }
    if ends.is_empty() {
        return None;
    }
    let mut shape = Vec::new();
    containment::encode_rings(&vertices, &ends, &vec![0; ends.len()], &mut shape)?;
    Some((bounds, shape))
}

struct Coverage {
    bounds: [f64; 4],
    cutline: Option<usize>,
}

pub(in crate::builder) struct Footprint {
    bounds: Vec<[f64; 4]>,
    coverage: Vec<Coverage>,
    cutlines: Vec<Vec<u8>>,
    key: u128,
}

impl Footprint {
    pub(in crate::builder) fn load(inputs: &[(Vec<[f64; 4]>, Option<&Path>)]) -> Result<Self> {
        let mut cutlines = Vec::new();
        let mut coverage = Vec::new();
        for (bounds, path) in inputs {
            let Some(path) = path else {
                coverage.extend(bounds.iter().map(|&bounds| Coverage {
                    bounds,
                    cutline: None,
                }));
                continue;
            };
            let bytes = fs::read(path)?;
            let invalid = || {
                Error::BadInput(format!(
                    "Overture boundary {} must contain valid GeoJSON polygons",
                    path.display()
                ))
            };
            let json: Value = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
            let polygons = cutline_polygons(&json).ok_or_else(invalid)?;
            if polygons.is_empty() {
                return Err(invalid());
            }
            let before = coverage.len();
            for polygon in polygons {
                let (bbox, shape) = encode_cutline(polygon).ok_or_else(invalid)?;
                for pbf in bounds.iter().filter(|pbf| {
                    intersects(pbf, &bbox) && containment::intersects_box(&shape, **pbf)
                }) {
                    coverage.push(Coverage {
                        bounds: [
                            pbf[0].max(bbox[0]),
                            pbf[1].max(bbox[1]),
                            pbf[2].min(bbox[2]),
                            pbf[3].min(bbox[3]),
                        ],
                        cutline: Some(cutlines.len()),
                    });
                }
                cutlines.push(shape);
            }
            if coverage.len() == before {
                return Err(Error::BadInput(format!(
                    "Overture boundary {} does not overlap its OSM input",
                    path.display()
                )));
            }
        }
        let mut bounds = coverage.iter().map(|area| area.bounds).collect::<Vec<_>>();
        bounds.sort_unstable_by_key(|bounds| bounds.map(f64::to_bits));
        bounds.dedup();
        let hashes = cutlines
            .iter()
            .map(|shape| xxhash_rust::xxh3::xxh3_128(shape))
            .collect::<Vec<_>>();
        let mut keys = Vec::with_capacity(coverage.len());
        for area in &coverage {
            let mut bytes = [0u8; 49];
            let (words, _) = bytes[..32].as_chunks_mut::<8>();
            for (value, slot) in area.bounds.into_iter().zip(words) {
                *slot = value.to_le_bytes();
            }
            if let Some(index) = area.cutline {
                bytes[32] = 1;
                bytes[33..].copy_from_slice(&hashes[index].to_le_bytes());
            }
            keys.push(xxhash_rust::xxh3::xxh3_128(&bytes));
        }
        keys.sort_unstable();
        keys.dedup();
        let mut contents = vec![CACHE_VERSION];
        for key in keys {
            contents.extend_from_slice(&key.to_le_bytes());
        }
        let key = xxhash_rust::xxh3::xxh3_128(&contents);
        Ok(Self {
            bounds,
            coverage,
            cutlines,
            key,
        })
    }

    fn includes(&self, row: &RawPlace) -> bool {
        self.cutlines.is_empty()
            || row.lon.zip(row.lat).is_none_or(|(lon, lat)| {
                self.coverage.iter().any(|area| {
                    intersects(&area.bounds, &[lon, lat, lon, lat])
                        && area.cutline.is_none_or(|index| {
                            containment::covers(&self.cutlines[index], lon, lat)
                        })
                })
            })
    }

    fn cache_path(&self, root: &Path, release: &str) -> Option<PathBuf> {
        let worldwide = self.bounds.contains(&[-180.0, -90.0, 180.0, 90.0]);
        (!worldwide).then(|| root.join(format!("{release}-{:032x}.jsonl.zst", self.key)))
    }
}

pub(in crate::builder) struct ImportOptions<'a> {
    pub release: &'a str,
    pub footprint: &'a Footprint,
    pub scratch: &'a Path,
    pub cache: &'a Path,
    pub verified: &'a VerifiedPlaces,
    pub memory: &'a Arc<MemoryBudget>,
}

pub(in crate::builder) fn import(
    options: &ImportOptions<'_>,
    early: Option<EarlyQuery>,
    check: impl Fn() -> Result<()>,
    mut emit: impl FnMut(Place) -> Result<()>,
) -> Result<Report> {
    let ImportOptions {
        release,
        footprint,
        scratch,
        cache,
        verified,
        memory,
    } = *options;
    let mut report = Report {
        release: release.into(),
        ..Report::default()
    };
    let path = footprint.cache_path(cache, release);
    let place = |row: RawPlace, report: &mut Report| row.place(&footprint.bounds, verified, report);
    if let Some(path) = &path {
        match File::open(path) {
            Ok(file) => {
                drop(early);
                replay(file, &check, place, &mut report, &mut emit, || {
                    let _ = fs::remove_file(path);
                })?;
                report.cached = true;
                return Ok(report);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }

    if let Some(captured) = early.and_then(EarlyQuery::wait)
        && captured.footprint == footprint.key
    {
        if captured.rows.is_some() && path.is_some() {
            fs::create_dir_all(cache)?;
        }
        let pending = if let Some(rows) = captured.rows {
            let file = rows.file.reopen()?;
            replay(file, &check, place, &mut report, &mut emit, || {})?;
            path.map(|path| (rows, path))
        } else {
            None
        };
        captured.query?;
        if let Some((rows, path)) = pending {
            publish_cache(rows.file, path)?;
        }
        return Ok(report);
    }

    let urls = assets(release, &footprint.bounds, &check)?;
    let mut pending = path
        .as_ref()
        .map(|_| {
            fs::create_dir_all(cache)?;
            encode_rows(tempfile::NamedTempFile::new_in(cache)?)
        })
        .transpose()?;
    if !urls.is_empty() {
        let engine = Engine::reserve(rayon::current_num_threads(), memory);
        read_places(
            &query(&urls, &footprint.bounds, &engine),
            scratch,
            &check,
            |line| {
                let row = serde_json::from_str(line)?;
                if footprint.includes(&row) {
                    if let Some(encoder) = &mut pending {
                        writeln!(encoder, "{line}")?;
                    }
                    if let Some(place) = place(row, &mut report) {
                        emit(place)?;
                        report.admitted += 1;
                    }
                }
                Ok(())
            },
        )?;
    }
    if let Some((encoder, path)) = pending.zip(path) {
        publish_cache(encoder.finish()?, path)?;
    }
    Ok(report)
}

fn encode_rows<W: Write>(file: W) -> std::io::Result<zstd::stream::write::Encoder<'static, W>> {
    let mut encoder = zstd::stream::write::Encoder::new(file, 3)?;
    encoder.include_checksum(true)?;
    Ok(encoder)
}

fn publish_cache(file: tempfile::NamedTempFile, path: PathBuf) -> Result<()> {
    file.as_file().sync_all()?;
    file.persist(path).map_err(|error| error.error)?;
    Ok(())
}

fn replay(
    file: File,
    check: &impl Fn() -> Result<()>,
    place: impl Fn(RawPlace, &mut Report) -> Option<Place> + Sync,
    report: &mut Report,
    mut emit: impl FnMut(Place) -> Result<()>,
    corrupt: impl Fn() + Sync,
) -> Result<()> {
    let failed = |error: Error| {
        corrupt();
        error
    };
    let reader = zstd::stream::read::Decoder::new(file)
        .map_err(Error::from)
        .map_err(failed)?;
    let mut lines = BufReader::new(reader);
    let mut read = || {
        check()?;
        let mut rows = String::new();
        for _ in 0..ROWS_PER_TASK {
            let read = lines.read_line(&mut rows);
            if read.map_err(Error::from).map_err(failed)? == 0 {
                break;
            }
        }
        Ok(rows)
    };
    let tasks = std::iter::from_fn(|| {
        let rows: Result<String> = read();
        (!rows.as_ref().is_ok_and(String::is_empty)).then_some(rows)
    });
    map_in_order(
        tasks,
        |rows| {
            let mut counts = Report::default();
            let mut places = Vec::new();
            for row in rows?.lines() {
                let row = serde_json::from_str(row);
                let row = row.map_err(Error::from).map_err(failed)?;
                places.extend(place(row, &mut counts));
            }
            Ok((places, counts))
        },
        |(places, counts)| {
            report.count(&counts);
            for place in places {
                emit(place)?;
                report.admitted += 1;
            }
            Ok(())
        },
    )
}

#[derive(Default)]
pub(in crate::builder) struct VerifiedPlaces(BTreeMap<uuid::Uuid, Verification>);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VerificationFile {
    release: String,
    places: Vec<Verification>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Verification {
    id: uuid::Uuid,
    name: String,
    lon: f64,
    lat: f64,
    evidence: String,
}

impl VerifiedPlaces {
    pub(in crate::builder) fn load(path: &Path, release: &str) -> Result<Self> {
        let failed = |error: &dyn std::fmt::Display| {
            Error::BadInput(format!(
                "Overture verification file {}: {error}",
                path.display()
            ))
        };
        let file = File::open(path).map_err(|error| failed(&error))?;
        let input: VerificationFile =
            serde_json::from_reader(BufReader::new(file)).map_err(|error| failed(&error))?;
        if input.release != release {
            return Err(failed(&format!(
                "expected release {release}, found {}",
                input.release
            )));
        }
        let mut places = BTreeMap::new();
        for row in input.places {
            let id = row.id;
            let evidence = row.evidence.parse::<ureq::http::Uri>().ok();
            if !evidence.is_some_and(|uri| {
                matches!(uri.scheme_str(), Some("http" | "https")) && uri.host().is_some()
            }) || !(-180.0..=180.0).contains(&row.lon)
                || !(-90.0..=90.0).contains(&row.lat)
                || search_key(&row.name).is_none()
            {
                return Err(failed(&format!("invalid evidence for {id}")));
            }
            if places.insert(id, row).is_some() {
                return Err(failed(&format!("duplicate evidence for {id}")));
            }
        }
        Ok(Self(places))
    }

    fn confirms(&self, id: &uuid::Uuid, name: &str, lon: f64, lat: f64) -> bool {
        self.0.get(id).is_some_and(|review| {
            search_key(name) == search_key(&review.name)
                && haversine_m(lon, lat, review.lon, review.lat) <= VERIFIED_PIN_TOLERANCE_M
        })
    }
}

#[derive(Deserialize)]
struct RawPlace {
    id: String,
    lon: Option<f64>,
    lat: Option<f64>,
    names: Option<Names>,
    basic_category: Option<String>,
    taxonomy: Option<Vec<String>>,
    confidence: Option<f64>,
    operating_status: Option<String>,
    shared_pin: bool,
    sources: Option<Vec<Source>>,
    address: Option<RawAddress>,
    brand: Option<RawBrand>,
    phone: Option<String>,
    website: Option<String>,
    email: Option<String>,
}

#[derive(Deserialize)]
struct Source {
    property: Option<String>,
    dataset: Option<String>,
    licence: Option<String>,
}

impl Source {
    fn root_is(&self, dataset: &str) -> bool {
        self.property.as_deref() == Some("") && self.dataset.as_deref() == Some(dataset)
    }

    fn overrides_store_location(&self) -> bool {
        self.dataset.as_deref() != Some("AllThePlaces")
            && self.property.as_deref().is_some_and(|property| {
                [
                    "/geometry",
                    "/properties/addresses",
                    "/properties/names",
                    "/properties/brand",
                ]
                .iter()
                .any(|prefix| {
                    property == *prefix
                        || property
                            .strip_prefix(prefix)
                            .is_some_and(|suffix| suffix.starts_with('/'))
                })
            })
    }
}

#[derive(Deserialize)]
struct Names {
    primary: Option<String>,
    common: Option<BTreeMap<String, String>>,
}

#[derive(Deserialize)]
struct RawBrand {
    names: Option<Names>,
    wikidata: Option<String>,
}

fn names_brand(name: &str, brand: &RawBrand) -> bool {
    search_key(name)
        .zip(
            brand
                .names
                .as_ref()
                .and_then(|names| search_key(names.primary.as_deref()?)),
        )
        .is_some_and(|(name, brand)| {
            name.match_indices(&brand).any(|(start, _)| {
                let end = start + brand.len();
                (start == 0 || name.as_bytes()[start - 1] == b' ')
                    && (end == name.len() || name.as_bytes()[end] == b' ')
            })
        })
}

#[derive(Deserialize)]
struct RawAddress {
    country: Option<String>,
    freeform: Option<String>,
    locality: Option<String>,
    region: Option<String>,
    postcode: Option<String>,
}

fn dataset(sources: &[Source]) -> Option<String> {
    let mut names = Vec::new();
    let mut root = false;
    for source in sources {
        let dataset = source.dataset.as_deref()?;
        licences::overture_source(dataset, source.licence.as_deref()?)?;
        root |= source.property.as_deref() == Some("");
        names.push(dataset);
    }
    names.sort_unstable();
    names.dedup();
    root.then(|| format!("{}{}", licences::OVERTURE_PREFIX, names.join("+")))
}

fn address_with_unit(address: &str) -> (&str, Option<&str>) {
    fn unit(segment: &str) -> Option<&str> {
        let (label, value) = segment.trim().split_once(char::is_whitespace)?;
        let value = value.trim().trim_start_matches('#').trim_start();
        (["unit", "suite", "apt", "ste"]
            .iter()
            .any(|kind| label.trim_end_matches('.').eq_ignore_ascii_case(kind))
            && !value.is_empty()
            && value.chars().all(|c| c.is_alphanumeric() || c == '-'))
        .then_some(value)
    }
    if let Some((prefix, street)) = address.split_once(',')
        && let Some(value) = unit(prefix)
    {
        return (street.trim_start(), Some(value));
    }
    if let Some((street, suffix)) = address.rsplit_once(',')
        && let Some(value) = unit(suffix)
    {
        return (street.trim_end(), Some(value));
    }
    (address, None)
}

impl RawAddress {
    fn has_building_number(&self) -> bool {
        static NUMBERED: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(concat!(
                r"(?xi)",
                r"^\p{Nd}+(?:[-/]\p{Nd}+)*\p{L}?(?:\s+|\s*,\s*)\p{L}",
                r"|[\p{Han}\p{Hiragana}\p{Katakana}].*\p{Nd}+(?:[\p{Pd}ー]\p{Nd}+|丁目\s*\p{Nd}+|番(?:地|号|$))",
            ))
            .expect("building number patterns are valid")
        });
        static TRAILING: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(
                r"(?i)(\p{L}+)\.?(?:\s+|\s*,\s*)(?:(?:nro\.|no\.|n[°º]|#)\s*)?\p{Nd}+(?:[-/]\p{Nd}+)*\p{L}?$",
            )
                .expect("trailing building number pattern is valid")
        });
        let Some(address) = self.freeform.as_deref().map(str::trim) else {
            return false;
        };
        let (address, _) = address_with_unit(address);
        if !address.chars().any(char::is_alphabetic) {
            return false;
        }
        NUMBERED.is_match(address)
            || address
                .match_indices(',')
                .map(|(end, _)| &address[..end])
                .chain(std::iter::once(address))
                .take(2)
                .any(|prefix| {
                    TRAILING.captures(prefix.trim()).is_some_and(|number| {
                        ![
                            "airport", "terminal", "gate", "floor", "level", "unit", "suite", "box",
                        ]
                        .iter()
                        .any(|part| number[1].eq_ignore_ascii_case(part))
                    })
                })
    }

    fn components(self) -> Option<AddressComponents> {
        let country = match self.country.as_deref() {
            Some(value) => Some(CountryCode::parse(value)?.to_string()),
            None => None,
        };
        let freeform = self.freeform?;
        let (address, unit) = address_with_unit(freeform.trim());
        let (number, street) = address.split_once(char::is_whitespace)?;
        let street = street.trim();
        let mut digits = number.as_bytes();
        if digits.last().is_some_and(u8::is_ascii_alphabetic) {
            digits = &digits[..digits.len() - 1];
        }
        if digits.is_empty()
            || !digits.iter().all(u8::is_ascii_digit)
            || !street.starts_with(char::is_alphabetic)
            || street.contains([',', '#', '/'])
        {
            return None;
        }
        Some(AddressComponents {
            number: number.into(),
            street: Some(street.into()),
            place: None,
            unit: unit.map(str::to_owned),
            locality: self.locality,
            areas: Vec::new(),
            region: self.region,
            postcode: self.postcode,
            country,
            block_number_len: None,
        })
    }
}

impl Names {
    fn names(self) -> Option<(String, Vec<String>)> {
        let name = self.primary?;
        let name = name.trim();
        search_key(name)?;
        let mut alternate = self
            .common
            .into_iter()
            .flat_map(BTreeMap::into_values)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.eq_ignore_ascii_case(name) && search_key(value).is_some())
            .collect::<Vec<_>>();
        alternate.sort_unstable();
        alternate.dedup();
        Some((name.into(), alternate))
    }
}

impl RawPlace {
    fn place(
        self,
        bounds: &[[f64; 4]],
        verified: &VerifiedPlaces,
        report: &mut Report,
    ) -> Option<Place> {
        let Some((lon, lat)) = self.lon.zip(self.lat) else {
            report.candidates += 1;
            report.invalid += 1;
            return None;
        };
        if !bounds.iter().any(|b| intersects(b, &[lon, lat, lon, lat])) {
            return None;
        }
        report.candidates += 1;
        let sources = self.sources.as_deref().unwrap_or_default();
        let Some(dataset) = dataset(sources) else {
            report.unknown_licence += 1;
            return None;
        };
        if !self
            .confidence
            .is_some_and(|score| (0.77..=1.0).contains(&score))
            || !matches!(self.operating_status.as_deref(), None | Some("open"))
        {
            report.closed_or_low_confidence += 1;
            return None;
        }
        let Some(category) = self.basic_category.as_deref().and_then(category) else {
            report.unsupported_category += 1;
            return None;
        };
        let id = uuid::Uuid::parse_str(&self.id).ok();
        let pair = self.names.and_then(Names::names).zip(id);
        let Some(((name, alt_names), id)) = pair else {
            report.invalid += 1;
            return None;
        };
        let reviewed = verified.confirms(&id, &name, lon, lat);
        if self.confidence.is_some_and(|score| score < 0.80)
            && !(reviewed && sources.iter().any(|source| source.root_is("Foursquare")))
        {
            report.closed_or_low_confidence += 1;
            return None;
        }
        if !reviewed {
            if self.shared_pin {
                report.shared_pin += 1;
                return None;
            }
            let store_locator = sources.iter().any(|source| source.root_is("AllThePlaces"))
                && !sources.iter().any(Source::overrides_store_location)
                && self
                    .brand
                    .as_ref()
                    .is_some_and(|brand| names_brand(&name, brand))
                && self
                    .address
                    .as_ref()
                    .is_some_and(RawAddress::has_building_number);
            if !store_locator {
                report.uncorroborated += 1;
                return None;
            }
        }
        let identity = Identity {
            phones: self
                .phone
                .as_deref()
                .and_then(normalized_phone)
                .into_iter()
                .collect(),
            websites: self
                .website
                .as_deref()
                .and_then(normalized_website)
                .into_iter()
                .collect(),
            ..Identity::default()
        };
        let brand = self.brand.and_then(|brand| {
            let name = brand.names?.primary?;
            search_key(&name)?;
            let wikidata = brand
                .wikidata
                .as_deref()
                .and_then(|id| id.strip_prefix('Q')?.parse().ok());
            Some(Brand { name, wikidata })
        });
        let mut source = SourceProvenance::imported(dataset, crate::record::gers_object_id(&id));
        source.set_gers(id.to_string());
        Some(Place {
            identity,
            record: PoiRecord {
                name,
                alt_names,
                category: category.into(),
                address: self.address.and_then(RawAddress::components),
                geometry: point_geometry(lon, lat),
                location_precision: LocationPrecision::Point,
                source,
                prominence: Default::default(),
                wikidata: None,
                brand,
                details: PoiDetails {
                    contact: Contact::stated(self.phone, self.website, self.email),
                    tags: cuisine_tag(self.taxonomy.as_deref().unwrap_or_default())
                        .into_iter()
                        .collect(),
                    ..PoiDetails::default()
                }
                .kept(),
                gers_aliases: Vec::new(),
                aliases: Vec::new(),
            },
        })
    }
}

fn cuisine_tag(taxonomy: &[String]) -> Option<String> {
    taxonomy.iter().rev().find_map(|kind| {
        let tag = format!("cuisine={}", kind.strip_suffix("_restaurant")?);
        crate::categories::states(&tag).then_some(tag)
    })
}

fn category(value: &str) -> Option<&'static str> {
    Some(match value {
        "restaurant"
        | "casual_eatery"
        | "pizza_restaurant"
        | "american_restaurant"
        | "chinese_restaurant"
        | "indian_restaurant"
        | "italian_restaurant"
        | "japanese_restaurant"
        | "mexican_restaurant"
        | "thai_restaurant"
        | "vietnamese_restaurant"
        | "seafood_restaurant" => "amenity:restaurant",
        "cafe" | "coffee_shop" => "amenity:cafe",
        "fast_food" | "fast_food_restaurant" => "amenity:fast_food",
        "bar" | "cocktail_bar" | "wine_bar" => "amenity:bar",
        "pub" => "amenity:pub",
        "ice_cream_shop" => "amenity:ice_cream",
        "bakery" => "shop:bakery",
        "supermarket" | "grocery_store" | "food_and_beverage_store" => "shop:supermarket",
        "convenience_store" => "shop:convenience",
        "clothing_store" | "fashion_and_apparel_store" => "shop:clothes",
        "bookstore" | "book_store" => "shop:books",
        "florist" => "shop:florist",
        "hardware_store" => "shop:hardware",
        "department_store" => "shop:department_store",
        "shopping_mall" => "shop:mall",
        "hotel" => "tourism:hotel",
        "motel" => "tourism:motel",
        "hostel" => "tourism:hostel",
        "museum" => "tourism:museum",
        "art_gallery" => "tourism:gallery",
        "public_library" | "library" => "amenity:library",
        "hospital" => "amenity:hospital",
        "pharmacy" => "amenity:pharmacy",
        "dental_clinic" | "dentist" => "amenity:dentist",
        "urgent_care_clinic" | "medical_clinic" => "amenity:clinic",
        "school" | "elementary_school" | "high_school" => "amenity:school",
        "college_university" | "university" => "amenity:university",
        "bank" | "bank_or_credit_union" => "amenity:bank",
        "post_office" => "amenity:post_office",
        "gas_station" => "amenity:fuel",
        "cinema" | "movie_theater" => "amenity:cinema",
        "theater" | "performing_arts_theater" => "amenity:theatre",
        "park" => "leisure:park",
        "playground" => "leisure:playground",
        "fitness_center" | "gym" => "leisure:fitness_centre",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use crate::pack::fixture::PackFixture;

    use serde_json::{Value, json};

    use crate::{
        builder::osm::overture_matches,
        pack::{
            Reader,
            ids::{self, Catalogue},
        },
        record::{ObjectType, Record},
        test_support::TempDir,
    };

    use super::*;

    const BOUNDS: [[f64; 4]; 1] = [[-123.0, 47.0, -122.0, 48.0]];
    const GERS: &str = "99003ee6-e75b-4dd6-8a8a-53a5a716c50d";

    #[cfg(unix)]
    #[test]
    fn duckdb_is_reaped_when_cancelled_after_stdout_closes() {
        use std::{cell::Cell, io::Read};

        struct DirectChild(Child);

        impl Drop for DirectChild {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        let mut child = DirectChild(
            Command::new("sh")
                .args(["-c", "exec 1>&-; exec sleep 10"])
                .stdout(Stdio::piped())
                .spawn()
                .expect("direct child"),
        );
        let stdout = child.0.stdout.as_mut().expect("child stdout");
        assert_eq!(stdout.read(&mut [0]).expect("read until EOF"), 0);
        assert!(child.0.try_wait().expect("poll child").is_none());

        let waited = Cell::new(false);
        let result = wait_for_duckdb(&mut child.0, Ok(()), &|| {
            if waited.replace(true) {
                Err(Error::Cancelled)
            } else {
                Ok(())
            }
        });
        assert!(matches!(result, Err(Error::Cancelled)));
        let status = child.0.try_wait().expect("wait status").expect("reaped");
        assert!(!status.success());
    }

    fn feature() -> Value {
        json!({
            "id": GERS,
            "lon": -122.32,
            "lat": 47.6,
            "names": {"primary": "North Star Cafe", "common": {"fr": "Café North Star"}},
            "basic_category": "coffee_shop",
            "confidence": 0.95,
            "operating_status": "open",
            "shared_pin": false,
            "sources": [
                {"property": "", "dataset": "meta", "licence": "CDLA-Permissive-2.0"},
                {"property": "/properties/phones", "dataset": "Foursquare", "licence": "Apache-2.0"}
            ],
            "phone": "+12065550111"
        })
    }

    fn decode(row: Value, report: &mut Report) -> Option<Place> {
        decode_with(row, &reviewed(), report)
    }

    fn decode_with(row: Value, verified: &VerifiedPlaces, report: &mut Report) -> Option<Place> {
        serde_json::from_value::<RawPlace>(row)
            .unwrap()
            .place(&BOUNDS, verified, report)
    }

    fn reviewed() -> VerifiedPlaces {
        let id = uuid::Uuid::parse_str(GERS).unwrap();
        VerifiedPlaces(BTreeMap::from([(
            id,
            Verification {
                id,
                name: "North Star Cafe".into(),
                lon: -122.32,
                lat: 47.6,
                evidence: "https://example.org/locations/north-star".into(),
            },
        )]))
    }

    fn assert_disjoint(result: Result<Footprint>, path: &Path) {
        let Err(Error::BadInput(message)) = result else {
            panic!("expected a bad input error for the disjoint cutline");
        };
        assert_eq!(
            message,
            format!(
                "Overture boundary {} does not overlap its OSM input",
                path.display()
            )
        );
    }

    #[test]
    fn cutline_keeps_edges_excludes_holes_and_keys_the_cache() {
        let temp = TempDir::new("overture-cutline");
        let path = temp.join("cutline.geojson");
        let outer = json!([
            [-122.5, 47.5],
            [-122.1, 47.5],
            [-122.1, 47.8],
            [-122.5, 47.8],
            [-122.5, 47.5]
        ]);
        let hole = json!([
            [-122.35, 47.55],
            [-122.3, 47.55],
            [-122.3, 47.65],
            [-122.35, 47.65],
            [-122.35, 47.55]
        ]);
        std::fs::write(
            &path,
            json!({"type": "Polygon", "coordinates": [outer, hole]}).to_string(),
        )
        .unwrap();
        let polygon = Footprint::load(&[(BOUNDS.to_vec(), Some(path.as_path()))]).unwrap();
        let rectangle = Footprint::load(&[(BOUNDS.to_vec(), None)]).unwrap();
        let row: RawPlace = serde_json::from_value(feature()).unwrap();
        assert!(rectangle.includes(&row));
        assert!(!polygon.includes(&row));
        let mut row = row;
        row.lon = Some(-122.5);
        assert!(polygon.includes(&row));
        assert_ne!(polygon.key, rectangle.key);
        assert_eq!(polygon.bounds, [[-122.5, 47.5, -122.1, 47.8]]);
        assert_disjoint(
            Footprint::load(&[(vec![[-122.34, 47.56, -122.31, 47.64]], Some(&path))]),
            &path,
        );
        let bounds = [-122.35, 47.56, -122.31, 47.64];
        let touching = Footprint::load(&[(vec![bounds], Some(&path))]).unwrap();
        assert_eq!(touching.bounds, [bounds]);
    }

    #[test]
    fn each_input_is_clipped_to_its_own_cutline() {
        let temp = TempDir::new("overture-mixed-cutlines");
        let path = temp.join("cutline.geojson");
        std::fs::write(&path, json!({
            "type": "Polygon",
            "coordinates": [[[-122.4, 47.5], [-122.3, 47.5], [-122.3, 47.7], [-122.4, 47.7], [-122.4, 47.5]]]
        }).to_string()).unwrap();
        let clipped = (BOUNDS.to_vec(), Some(path.as_path()));
        let unbounded = (vec![[7.0, 43.0, 8.0, 44.0]], None);
        let mixed = Footprint::load(&[clipped.clone(), unbounded.clone()]).unwrap();
        assert_eq!(
            mixed.key,
            Footprint::load(&[unbounded.clone(), clipped.clone()])
                .unwrap()
                .key
        );
        assert_ne!(mixed.key, Footprint::load(&[clipped]).unwrap().key);
        assert_disjoint(Footprint::load(&[(unbounded.0, Some(&path))]), &path);
        let mut row: RawPlace = serde_json::from_value(feature()).unwrap();
        assert!(mixed.includes(&row));
        row.lon = Some(-122.45);
        assert!(!mixed.includes(&row));
        row.lon = Some(7.5);
        row.lat = Some(43.5);
        assert!(mixed.includes(&row));
    }

    #[test]
    fn a_cutline_can_span_all_longitudes() {
        let temp = TempDir::new("overture-polar-cutline");
        let path = temp.join("cutline.geojson");
        std::fs::write(&path, json!({
            "type": "Polygon",
            "coordinates": [[[-180.0, -90.0], [180.0, -90.0], [180.0, -60.0], [-180.0, -60.0], [-180.0, -90.0]]]
        }).to_string()).unwrap();
        let footprint =
            Footprint::load(&[(vec![[-180.0, -90.0, 180.0, -60.0]], Some(path.as_path()))])
                .unwrap();
        for lon in [-170.0, 0.0, 170.0] {
            let mut row: RawPlace = serde_json::from_value(feature()).unwrap();
            row.lon = Some(lon);
            row.lat = Some(-75.0);
            assert!(footprint.includes(&row));
        }
    }

    #[test]
    fn the_query_engine_uses_available_budget_and_releases_its_reservation() {
        let budget = MemoryBudget::new(512 << 20);
        let other_work = Reservation::forced(&budget, 128 << 20);
        {
            let engine = Engine::reserve(12, &budget);
            assert_eq!(budget.used(), 512 << 20);
            let sql = query(&["places.parquet".into()], &BOUNDS, &engine);
            assert_eq!(
                sql.lines()
                    .map(str::trim)
                    .filter(|line| {
                        line.starts_with("SET threads=")
                            || line.starts_with("SET memory_limit=")
                            || line.starts_with("SET read_ahead_depth=")
                            || line.starts_with("CREATE TEMP TABLE ")
                            || line.starts_with("GROUP BY ")
                            || line.starts_with("COPY (")
                            || line.starts_with("LEFT JOIN ")
                    })
                    .collect::<Vec<_>>(),
                [
                    "SET threads=6;",
                    "SET memory_limit='384MiB';",
                    "CREATE TEMP TABLE shared_pins AS",
                    "GROUP BY x, y",
                    "SET threads=1;",
                    "SET read_ahead_depth=0;",
                    "COPY (",
                    "LEFT JOIN shared_pins ON places.bbox.xmin = shared_pins.x AND places.bbox.ymin = shared_pins.y",
                ],
            );
        }
        assert_eq!(budget.used(), other_work.bytes());

        for (workers, budget_mib, threads, memory_mib) in [
            (1, 2_000, 1, 256),
            (12, 128, 4, 256),
            (64, 3_072, 32, 2_048),
        ] {
            let budget = MemoryBudget::new(budget_mib << 20);
            let engine = Engine::reserve(workers, &budget);
            assert_eq!((engine.threads, budget.used()), (threads, memory_mib << 20));
        }
    }

    #[test]
    fn reuse_replays_quality_policy_and_discards_a_corrupt_cache() {
        let temp = TempDir::new("overture-cache");
        let footprint = Footprint::load(&[(BOUNDS.to_vec(), None)]).unwrap();
        let root = temp.join("cache");
        let release = "2026-11-18.0";
        let path = footprint.cache_path(&root, release).unwrap();
        fs::create_dir(&root).unwrap();
        let mut writer = zstd::Encoder::new(File::create(&path).unwrap(), 1).unwrap();
        writeln!(writer, "{}", feature()).unwrap();
        writer.finish().unwrap();
        let memory = MemoryBudget::new(128 << 20);
        let run = |verification: &VerifiedPlaces, places: &mut Vec<Place>| {
            import(
                &ImportOptions {
                    release,
                    footprint: &footprint,
                    scratch: &root,
                    cache: &root,
                    verified: verification,
                    memory: &memory,
                },
                None,
                || Ok(()),
                |place| {
                    places.push(place);
                    Ok(())
                },
            )
        };
        let mut places = Vec::new();
        let rejected = run(&VerifiedPlaces::default(), &mut places).unwrap();
        assert!(rejected.cached);
        assert_eq!(rejected.admitted, 0);
        let accepted = run(&reviewed(), &mut places).unwrap();
        assert!(accepted.cached);
        assert_eq!(accepted.admitted, 1);
        assert_eq!(places.len(), 1);
        fs::write(&path, b"broken").unwrap();
        assert!(run(&reviewed(), &mut places).is_err());
        assert!(!path.exists());
        assert_eq!(memory.peak(), 0);
    }

    #[test]
    fn cached_rows_are_judged_on_every_core_and_kept_in_order() {
        let temp = TempDir::new("overture-order");
        let footprint = Footprint::load(&[(BOUNDS.to_vec(), None)]).unwrap();
        let release = "2026-11-18.0";
        let path = footprint.cache_path(&temp, release).unwrap();
        let rows = 3 * ROWS_PER_TASK + 1;
        let mut writer = encode_rows(File::create(&path).unwrap()).unwrap();
        for at in 0..rows {
            let mut row = feature();
            row["website"] = json!(format!("site{at}.example"));
            if at % 3 == 0 {
                row["confidence"] = json!(0.5);
            }
            writeln!(writer, "{row}").unwrap();
        }
        writer.finish().unwrap();
        let mut sites = Vec::new();
        let report = import(
            &ImportOptions {
                release,
                footprint: &footprint,
                scratch: &temp,
                cache: &temp,
                verified: &reviewed(),
                memory: &MemoryBudget::new(1 << 30),
            },
            None,
            || Ok(()),
            |place| {
                sites.extend(place.identity.websites);
                Ok(())
            },
        )
        .unwrap();
        let expected = (0..rows)
            .filter(|at| at % 3 != 0)
            .map(|at| format!("site{at}.example"))
            .collect::<Vec<_>>();
        assert_eq!(sites, expected);
        let refused = rows.div_ceil(3) as u64;
        assert_eq!(
            report,
            Report {
                release: release.into(),
                candidates: rows as u64,
                admitted: rows as u64 - refused,
                closed_or_low_confidence: refused,
                cached: true,
                ..Report::default()
            }
        );
    }

    #[test]
    fn early_overture_applies_candidates_in_query_order_and_publishes_the_cache() {
        let temp = TempDir::new("overture-early-cache");
        let scratch = crate::extsort::Scratch::create(temp.join("scratch")).unwrap();
        let footprint = Footprint::load(&[(BOUNDS.to_vec(), None)]).unwrap();
        let cache = temp.join("cache");
        let release = "2026-11-18.0";
        let path = footprint.cache_path(&cache, release).unwrap();
        let rows = ["second.example", "first.example"].map(|site| {
            let mut row = feature();
            row["website"] = json!(site);
            row.to_string()
        });
        let early =
            EarlyQuery::from_rows(&footprint, &scratch, Some(&cache), 1 << 20, &rows, Ok(()));
        assert!(!path.exists());
        assert_eq!(fs::read_dir(&cache).unwrap().count(), 1);
        assert_eq!(scratch.peak_bytes(), 0);
        let mut sites = Vec::new();
        let memory = MemoryBudget::new(1 << 30);
        let options = ImportOptions {
            release,
            footprint: &footprint,
            scratch: scratch.path(),
            cache: &cache,
            verified: &reviewed(),
            memory: &memory,
        };
        let result = import(
            &options,
            Some(early),
            || Ok(()),
            |place| {
                sites.extend(place.identity.websites);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(sites, ["second.example", "first.example"]);
        assert_eq!((result.cached, result.admitted), (false, 2));
        let file = File::open(&path).unwrap();
        let reader = zstd::stream::read::Decoder::new(file).unwrap();
        let found = BufReader::new(reader)
            .lines()
            .collect::<std::io::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(found, rows);
        let early = EarlyQuery::start(
            release.into(),
            cache.clone(),
            &scratch,
            &memory,
            EarlyAllowance {
                workers: 4,
                build_memory: 256 << 20,
                scratch_bytes: 1 << 20,
            },
            footprint,
        );
        assert!(early.is_none());
        assert_eq!(memory.peak(), 0);
        assert_eq!(scratch.live_bytes(), 0);
    }

    #[test]
    fn early_overture_reports_the_query_failure_after_its_rows() {
        let temp = TempDir::new("overture-early-error");
        let scratch = crate::extsort::Scratch::create(temp.join("scratch")).unwrap();
        let footprint = Footprint::load(&[(BOUNDS.to_vec(), None)]).unwrap();
        let cache = temp.join("cache");
        let release = "2026-11-18.0";
        let path = footprint.cache_path(&cache, release).unwrap();
        let rows = [feature().to_string()];
        let memory = MemoryBudget::new(1 << 30);
        let options = ImportOptions {
            release,
            footprint: &footprint,
            scratch: scratch.path(),
            cache: &cache,
            verified: &reviewed(),
            memory: &memory,
        };
        for consumer_error in [false, true] {
            let early = EarlyQuery::from_rows(
                &footprint,
                &scratch,
                Some(&cache),
                1 << 20,
                &rows,
                Err(Error::BadInput("test query failure".into())),
            );
            let mut seen = Vec::new();
            let error = import(
                &options,
                Some(early),
                || Ok(()),
                |place| {
                    seen.push(place.record.name);
                    if consumer_error {
                        return Err(Error::BadInput("test consumer failure".into()));
                    }
                    Ok(())
                },
            )
            .unwrap_err();
            let Error::BadInput(message) = error else {
                panic!("unexpected error {error}");
            };
            assert_eq!(
                message,
                if consumer_error {
                    "test consumer failure"
                } else {
                    "test query failure"
                }
            );
            assert_eq!(seen, ["North Star Cafe"]);
            assert!(!path.exists());
            assert_eq!(scratch.live_bytes(), 0);
        }
        let early = EarlyQuery::from_rows(&footprint, &scratch, Some(&cache), 1, &rows, Ok(()));
        assert!(early.wait().is_none());
        assert_eq!(fs::read_dir(&cache).unwrap().count(), 0);
        assert_eq!(scratch.live_bytes(), 0);
    }

    #[test]
    fn early_worldwide_rows_release_their_scratch_after_import() {
        let temp = TempDir::new("overture-early-worldwide");
        let scratch = crate::extsort::Scratch::create(temp.join("scratch")).unwrap();
        let cache = temp.join("cache");
        let memory = MemoryBudget::new(1 << 30);
        let footprint = Footprint::load(&[(vec![[-180.0, -90.0, 180.0, 90.0]], None)]).unwrap();
        let early = EarlyQuery::from_rows(
            &footprint,
            &scratch,
            None,
            1 << 20,
            &[feature().to_string()],
            Ok(()),
        );
        let owner = scratch.owner("overture-query");
        assert!(owner.traffic().live_bytes > 0);
        let mut seen = Vec::new();
        let report = import(
            &ImportOptions {
                release: "2026-11-18.0",
                footprint: &footprint,
                scratch: scratch.path(),
                cache: &cache,
                verified: &reviewed(),
                memory: &memory,
            },
            Some(early),
            || Ok(()),
            |place| {
                seen.push(place.record.name);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(seen, ["North Star Cafe"]);
        assert_eq!((report.cached, report.admitted), (false, 1));
        assert_eq!(owner.traffic().live_bytes, 0);
        assert_eq!(fs::read_dir(scratch.path()).unwrap().count(), 0);
        assert!(!cache.exists());
    }

    #[test]
    fn the_release_calendar_selects_the_latest_supported_release() {
        let calendar = serde_json::from_value(json!({"releases": [
            {"dataVersion": "2026-10-21.0", "schemaVersion": "v2.0.0"},
            {"dataVersion": "2026-11-18.0", "schemaVersion": "v2.0.0"},
            {"dataVersion": "2026-12-16.0", "schemaVersion": null},
            {"dataVersion": "2027-01-20.0", "schemaVersion": "v3.0.0"},
            {"dataVersion": "latest", "schemaVersion": "v2.0.0"}
        ]}))
        .unwrap();
        assert_eq!(current_release(calendar).unwrap(), "2026-11-18.0");
    }

    #[test]
    fn open_licence_is_required_for_every_contributor() {
        let mut report = Report::default();
        let accepted = decode(feature(), &mut report).unwrap();
        let dataset = &accepted.record.source.dataset;
        let licence = licences::of(dataset).unwrap();
        assert_eq!(licence.name, "Apache-2.0 AND CDLA-Permissive-2.0");
        assert_eq!(
            licence.attribution.as_deref(),
            Some("Overture Maps Foundation, Foursquare, Meta")
        );
        for source in [
            json!({"property": "/phones", "dataset": "Foursquare", "licence": "CC-BY-NC-4.0"}),
            json!({"property": "/phones", "dataset": "Foursquare"}),
            json!({"property": "/phones", "dataset": "Unknown", "licence": "Apache-2.0"}),
        ] {
            let mut row = feature();
            row["sources"][1] = source;
            assert!(decode(row, &mut report).is_none());
        }
        let mut row = feature();
        row["sources"][0]["property"] = json!("/names");
        assert!(decode(row, &mut report).is_none());
        assert_eq!(report.unknown_licence, 4);
    }

    #[test]
    fn places_filters_remove_closed_low_confidence_outside_and_unmapped_records() {
        let mut report = Report::default();
        for (key, value) in [
            ("operating_status", json!("permanently_closed")),
            ("confidence", json!(0.79)),
            ("lon", json!(-125.0)),
            ("basic_category", json!("professional_service")),
        ] {
            let mut row = feature();
            row[key] = value;
            assert!(decode(row, &mut report).is_none());
        }
        assert_eq!(report.closed_or_low_confidence, 2);
        assert_eq!(report.unsupported_category, 1);
        assert_eq!(report.candidates, 3);
    }

    #[test]
    fn a_restaurant_keeps_the_closest_cuisine_the_catalog_names() {
        let cuisine = |taxonomy: &[&str]| {
            let mut row = feature();
            row["basic_category"] = json!("restaurant");
            row["taxonomy"] = json!(taxonomy);
            let place = decode(row, &mut Report::default()).expect("a place");
            place.record.tags().to_vec()
        };
        let asian = ["food_and_drink", "restaurant", "asian_restaurant"];
        assert_eq!(
            cuisine(
                &[
                    &asian[..],
                    &["southeast_asian_restaurant", "thai_restaurant"]
                ]
                .concat()
            ),
            ["cuisine=thai"]
        );
        assert_eq!(
            cuisine(&[&asian[..], &["southeast_asian_restaurant"]].concat()),
            ["cuisine=asian"]
        );
        assert_eq!(
            cuisine(&["food_and_drink", "restaurant", "bar_and_grill_restaurant"]),
            ["cuisine=bar_and_grill"]
        );
        assert!(cuisine(&["food_and_drink", "restaurant", "theme_restaurant"]).is_empty());
        assert!(cuisine(&[]).is_empty());
    }

    #[test]
    fn confidence_and_secondary_contact_fields_do_not_corroborate_places() {
        let mut report = Report::default();
        let empty = VerifiedPlaces::default();
        let mut row = feature();
        row["confidence"] = json!(1.0);
        row["website"] = json!("https://example.org/locations/north-star");
        assert!(decode_with(row.clone(), &empty, &mut report).is_none());
        row["shared_pin"] = json!(true);
        assert!(decode_with(row.clone(), &empty, &mut report).is_none());
        assert!(decode(row, &mut report).is_some());
        assert_eq!(report.uncorroborated, 1);
        assert_eq!(report.shared_pin, 1);
    }

    #[test]
    fn foursquare_floor_requires_matching_reviewed_identity_and_location() {
        let mut row = feature();
        row["confidence"] = json!(0.77);
        let mut report = Report::default();
        assert!(decode(row.clone(), &mut report).is_none());
        row["sources"] = json!([
            {"property": "", "dataset": "Foursquare", "licence": "Apache-2.0"}
        ]);
        assert!(decode(row.clone(), &mut report).is_some());
        assert!(decode_with(row.clone(), &VerifiedPlaces::default(), &mut report).is_none());
        row["sources"]
            .as_array_mut()
            .unwrap()
            .push(json!({"property": "", "dataset": "AllThePlaces", "licence": "CC0-1.0"}));
        row["brand"] = json!({"names": {"primary": "North Star Cafe"}});
        row["address"] = json!({"country": "US", "freeform": "10 Pike Street"});
        assert!(decode_with(row.clone(), &VerifiedPlaces::default(), &mut report).is_none());
        assert!(decode(row.clone(), &mut report).is_some());
        for (key, value) in [
            ("confidence", json!(0.769)),
            ("names", json!({"primary": "Another Cafe"})),
            ("lon", json!(-122.31)),
        ] {
            let mut changed = row.clone();
            changed[key] = value;
            assert!(decode(changed, &mut report).is_none());
        }
    }

    #[test]
    fn first_party_store_locator_admission_requires_an_address_and_applies_the_pin_check() {
        let empty = VerifiedPlaces::default();
        let mut report = Report::default();
        let mut row = feature();
        row["confidence"] = json!(0.8);
        row["sources"][0] =
            json!({"property": "", "dataset": "AllThePlaces", "licence": "CC0-1.0"});
        assert!(decode_with(row.clone(), &empty, &mut report).is_none());
        row["address"] = json!({"freeform": "10 Pike Street", "country": "US"});
        assert!(decode_with(row.clone(), &empty, &mut report).is_none());
        row["brand"] = json!({"names": {"primary": "Star"}});
        assert!(decode_with(row.clone(), &empty, &mut report).is_some());
        for address in [
            "Seattle-Tacoma Airport",
            "Heathrow Airport Terminal 5",
            "Heathrow Airport, Gate #5",
        ] {
            let mut no_street = row.clone();
            no_street["address"]["freeform"] = json!(address);
            assert!(
                decode_with(no_street, &empty, &mut report).is_none(),
                "{address}"
            );
        }
        for (country, address) in [
            ("US", "Unit 5, 10 Pike Street"),
            ("BR", "Rua Gomes de Carvalho 1575"),
            ("IT", "Via della Valtiera, 5"),
            ("ID", "Jl. Ahmad Wahid No.235, RT.13"),
            ("JP", "東京都台東区浅草２－２８－１"),
        ] {
            let mut overseas = row.clone();
            overseas["address"] = json!({"country": country, "freeform": address});
            assert!(
                decode_with(overseas, &empty, &mut report).is_some(),
                "{address}"
            );
        }
        let mut unrelated = row.clone();
        unrelated["brand"] = json!({"names": {"primary": "Tar"}});
        assert!(decode_with(unrelated, &empty, &mut report).is_none());
        let mut overridden = row.clone();
        overridden["sources"][1]["property"] = json!("/properties/addresses/0");
        assert!(decode_with(overridden, &empty, &mut report).is_none());
        row["shared_pin"] = json!(true);
        assert!(decode_with(row, &empty, &mut report).is_none());
    }

    #[test]
    fn reviews_are_release_scoped_and_duplicate_ids_fail() {
        let temp = TempDir::new("overture-reviewed");
        let path = temp.join("review.json");
        let entry = json!({
            "id": GERS, "name": "North Star Cafe", "lon": -122.32, "lat": 47.6,
            "evidence": "https://example.org/locations/north-star"
        });
        let mut file = json!({"release": "2026-11-18.0", "places": [entry]});
        std::fs::write(&path, file.to_string()).unwrap();
        assert!(VerifiedPlaces::load(&path, "2026-11-18.0").is_ok());
        assert!(VerifiedPlaces::load(&path, "2026-10-21.0").is_err());
        file["places"].as_array_mut().unwrap().push(entry);
        std::fs::write(&path, file.to_string()).unwrap();
        assert!(VerifiedPlaces::load(&path, "2026-11-18.0").is_err());
    }

    #[test]
    fn same_named_branches_need_corroboration_and_osm_wins_a_match() {
        let imported = decode(feature(), &mut Report::default()).unwrap();
        let mut osm = imported.clone();
        osm.record.source = SourceProvenance::osm(ObjectType::Node, 42);
        osm.record.alt_names.clear();
        let point = [-122.32, 47.6];
        assert!(overture_matches(&osm, &imported, point));
        osm.identity.phones.clear();
        assert!(!overture_matches(&osm, &imported, point));
    }

    #[test]
    fn conflicting_contact_fields_keep_addressless_branches_separate() {
        let mut row = feature();
        row["brand"] = json!({"names": {"primary": "North Star Cafe"}, "wikidata": "Q123"});
        let imported = decode(row, &mut Report::default()).unwrap();
        let mut osm = imported.clone();
        osm.record.source = SourceProvenance::osm(ObjectType::Node, 42);
        for (leader, member) in [
            (
                Identity {
                    phones: vec!["123456789".into()],
                    ..Identity::default()
                },
                imported.identity.clone(),
            ),
            (
                Identity {
                    websites: vec!["example.org/branch-a".into()],
                    ..Identity::default()
                },
                Identity {
                    websites: vec!["example.org/branch-b".into()],
                    ..Identity::default()
                },
            ),
            (
                Identity {
                    refs: vec!["1234".into()],
                    ..Identity::default()
                },
                Identity {
                    refs: vec!["5678".into()],
                    ..Identity::default()
                },
            ),
        ] {
            osm.identity = leader;
            let mut imported = imported.clone();
            imported.identity = member;
            assert!(!overture_matches(&osm, &imported, [-122.32, 47.6]));
        }
        assert_eq!(normalized_phone("n/a"), None);
        assert_eq!(
            normalized_phone("+1 (206) 555-0111").as_deref(),
            Some("065550111")
        );
    }

    #[test]
    fn a_number_first_address_keeps_its_components_outside_english_speaking_countries() {
        let mut row = feature();
        row["address"] =
            json!({"country": "FR", "freeform": "3 BD GENERAL LECLERC", "locality": "Beausoleil"});
        let imported = decode(row, &mut Report::default()).unwrap();
        let address = imported.record.address.unwrap();
        assert_eq!(address.number, "3");
        assert_eq!(address.street.as_deref(), Some("BD GENERAL LECLERC"));
        assert_eq!(address.country.as_deref(), Some("FR"));
    }

    #[test]
    fn street_numbers_and_units_survive_address_parsing() {
        for (freeform, number, country) in [
            ("Suite #5B, 10 Pike Street", "10", Some("US")),
            ("10 Pike Street, Suite 5B", "10", Some("US")),
            ("10A Pike Street, Suite # 5B", "10A", None),
        ] {
            let mut row = feature();
            row["address"] = json!({"country": country, "freeform": freeform, "postcode": "98102"});
            let address = decode(row, &mut Report::default())
                .unwrap()
                .record
                .address
                .unwrap();
            assert_eq!(address.number, number);
            assert_eq!(address.street.as_deref(), Some("Pike Street"));
            assert_eq!(address.unit.as_deref(), Some("5B"));
            assert_eq!(address.postcode.as_deref(), Some("98102"));
            assert_eq!(address.country.as_deref(), country);
        }
    }

    #[test]
    fn empty_websites_do_not_block_osm_matches() {
        let mut osm = decode(feature(), &mut Report::default()).unwrap();
        osm.record.source = SourceProvenance::osm(ObjectType::Node, 42);
        osm.identity.websites.push("example.org/north".into());
        for website in ["", "http://", " https://www./// "] {
            let mut row = feature();
            row["website"] = json!(website);
            let imported = decode(row, &mut Report::default()).unwrap();
            assert!(imported.identity.websites.is_empty());
            assert!(overture_matches(&osm, &imported, [-122.32, 47.6]));
        }
    }

    #[test]
    fn colocated_branded_places_tolerate_street_spelling_but_not_different_units() {
        let mut row = feature();
        row["brand"] = json!({"names": {"primary": "North Star Cafe"}, "wikidata": "Q123"});
        row["address"] = json!({"country": "US", "freeform": "10 South Street"});
        let mut imported = decode(row, &mut Report::default()).unwrap();
        let mut osm = imported.clone();
        osm.record.source = SourceProvenance::osm(ObjectType::Node, 42);
        let address = osm.record.address.as_mut().unwrap();
        address.street = Some("South St".into());
        address.unit = Some("1".into());
        address.postcode = Some("98101".into());
        assert!(overture_matches(&osm, &imported, [-122.32, 47.6]));
        imported.record.address.as_mut().unwrap().postcode = Some(String::new());
        assert!(overture_matches(&osm, &imported, [-122.32, 47.6]));
        imported.record.address.as_mut().unwrap().postcode = Some("98102".into());
        assert!(!overture_matches(&osm, &imported, [-122.32, 47.6]));
        imported.record.address.as_mut().unwrap().postcode = Some("98101".into());
        assert!(overture_matches(&osm, &imported, [-122.32, 47.6]));
        imported.record.address.as_mut().unwrap().unit = Some("2".into());
        assert!(!overture_matches(&osm, &imported, [-122.32, 47.6]));
    }

    #[test]
    fn gers_id_and_licences_round_trip_through_pack_search_and_the_id_catalogue() {
        let mut feature = feature();
        feature["address"] =
            json!({"freeform": "987 Unique End Lane", "country": "US", "locality": "Seattle"});
        let place = decode(feature, &mut Report::default()).unwrap();
        let record = Record::Poi(place.record.clone());
        let mut sampler = crate::builder::training::Sampler::default();
        let before = sampler.to_bytes();
        sampler.offer(0, None, &record);
        assert_eq!(sampler.to_bytes(), before);
        let indexed = crate::pack::text_index::Document::from_record(
            0,
            &record,
            &[],
            &Default::default(),
            None,
        );
        assert!(indexed.address_numbers.is_empty());
        assert!(indexed.streets.is_empty());
        assert!(indexed.context_text.contains("seattle"));
        let id = format!("overture:places:{GERS}");
        let temp = TempDir::new("overture-poi");
        let root = temp.join("pack");
        let mut writer = PackFixture::create(&root).unwrap();
        writer.add(&record, None).unwrap();
        writer.finish().unwrap();
        let pack = Reader::open(&root).unwrap();
        pack.verify().unwrap();
        let summary = pack.record_summary(0).unwrap();
        assert_eq!(summary.id, id);
        assert_eq!(summary.name, "North Star Cafe");
        assert_eq!(summary.address.street.as_deref(), Some("Unique End Lane"));
        let names =
            crate::parse::lattice::dictionary::Dictionaries::open(pack.container()).unwrap();
        assert!(
            names
                .get(
                    crate::parse::lattice::dictionary::Field::Street,
                    "unique end lane"
                )
                .is_none()
        );
        assert_eq!(summary.category.as_deref(), Some("amenity:cafe"));
        assert_eq!(pack.records().record(0).unwrap(), Record::Poi(place.record));
        assert_eq!(
            ids::parse(&id).unwrap().as_ref().map(ids::RecordId::key),
            Some((ObjectType::Row, summary.source.object_id.unwrap()))
        );
        assert_eq!(
            pack.records().licence(&summary.source.dataset),
            licences::of(&summary.source.dataset)
        );
        let searcher = crate::search::TextSearcher::open(&root).unwrap();
        let reader = Arc::new(crate::pack::Reader::open(&root).unwrap());
        let index = crate::pack::text_index::open_text_index(reader.container()).unwrap();
        let source = crate::search::structured::keys::KeySource::open(reader, &index).unwrap();
        assert!(source.keys(0).unwrap().streets.is_empty());
        let hits = searcher
            .places()
            .search(&crate::search::TextSearchOptions {
                query: "North Star Cafe".into(),
                limit: 1,
                layer: Some("poi".into()),
                countries: Vec::new(),
                focus: None,
                bbox: None,
            })
            .unwrap();
        assert_eq!(hits[0].record.id, id);
        let catalogue = Catalogue::open(pack.container()).unwrap().unwrap();
        assert_eq!(
            catalogue
                .find_id(pack.records(), &ids::parse(&id).unwrap().unwrap())
                .unwrap()
                .into_iter()
                .map(ids::PackRow::index)
                .collect::<Vec<_>>(),
            [0]
        );
        let compact = format!(
            "overture:places:{}",
            GERS.replace('-', "").to_ascii_uppercase()
        );
        assert_eq!(
            catalogue
                .find_id(pack.records(), &ids::parse(&compact).unwrap().unwrap())
                .unwrap()
                .into_iter()
                .map(ids::PackRow::index)
                .collect::<Vec<_>>(),
            [0]
        );
    }
}
