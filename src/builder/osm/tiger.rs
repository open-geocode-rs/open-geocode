use std::{
    collections::{BTreeSet, HashMap},
    fs,
    io::{self, Cursor, Read, Write},
    net::{TcpStream, ToSocketAddrs},
    path::Path,
    sync::Arc,
    time::Duration,
};

use rayon::prelude::*;
use serde::Deserialize;
use shapefile::{Polyline, dbase};

use super::{boundary::envelope_from_rect, containment::along};
use crate::{
    builder::progress::Progress,
    error::{Error, IoPathExt, Result},
    memory::{Budget, Reservation},
    pack,
    record::Layer,
    search::road,
    spatial_index,
    tiger::{self, Range},
};

const NAME: &str = "2026_Gaz_counties_national";
const PATH: &str =
    "geo/docs/maps-data/data/gazetteer/2026_Gazetteer/2026_Gaz_counties_national.zip";
const CENSUS: [&str; 2] = ["https://www2.census.gov/", "ftp://ftp2.census.gov/"];
const FETCH_TIMEOUT: Duration = Duration::from_secs(120);
const FETCHES_IN_FLIGHT: usize = 4;
const COUNTIES_NAME: &str = "tl_2026_us_county";
const COUNTIES_PATH: &str = "geo/tiger/TIGER2026/COUNTY/tl_2026_us_county.zip";
pub(super) const DATASET: &str = "tiger:2026:counties";
const MAX_ARCHIVE_BYTES: u64 = 1 << 20;
const MAX_TABLE_BYTES: u64 = 4 << 20;

#[derive(Deserialize)]
pub(super) struct County {
    #[serde(rename = "USPS")]
    pub state: String,
    #[serde(rename = "GEOID")]
    pub code: String,
    #[serde(rename = "NAME")]
    pub name: String,
    #[serde(rename = "INTPTLAT")]
    pub lat: f64,
    #[serde(rename = "INTPTLONG")]
    pub lon: f64,
}

pub(super) struct Gazetteer {
    pub counties: Vec<County>,
    pub states: HashMap<String, String>,
}

impl Gazetteer {
    pub(super) fn load(pack: &Path) -> Result<Self> {
        cached_archive(pack, NAME, PATH, MAX_ARCHIVE_BYTES, Self::read)
    }

    fn read(bytes: &[u8]) -> Result<Self> {
        let bad = |detail| Error::BadInput(format!("TIGER county gazetteer: {detail}"));
        if bytes.len() as u64 > MAX_ARCHIVE_BYTES {
            return Err(bad("archive exceeds maximum size".into()));
        }
        let mut archive =
            zip::ZipArchive::new(Cursor::new(bytes)).map_err(|error| bad(error.to_string()))?;
        let table = archive
            .by_name(&format!("{NAME}.txt"))
            .map_err(|error| bad(error.to_string()))?;
        if table.size() > MAX_TABLE_BYTES {
            return Err(bad("table exceeds maximum size".into()));
        }
        let mut csv = csv::ReaderBuilder::new()
            .delimiter(b'|')
            .trim(csv::Trim::All)
            .from_reader(table);
        let mut counties = Vec::new();
        let mut states = HashMap::new();
        for row in csv.deserialize::<County>() {
            let county = row.map_err(|error| bad(error.to_string()))?;
            if county.code.len() != 5 || !county.code.bytes().all(|digit| digit.is_ascii_digit()) {
                return Err(bad(format!("invalid county GEOID {:?}", county.code)));
            }
            let state = states
                .entry(format!("US-{}", county.state))
                .or_insert_with(|| county.code[..2].to_string());
            if *state != county.code[..2] {
                return Err(bad(format!("conflicting FIPS codes for {}", county.state)));
            }
            counties.push(county);
        }
        if counties.is_empty() {
            return Err(bad("no counties".into()));
        }
        Ok(Self { counties, states })
    }
}

fn cached_archive<T>(
    pack: &Path,
    name: &str,
    path: &str,
    max_bytes: u64,
    read: impl Fn(&[u8]) -> Result<T>,
) -> Result<T> {
    cached_archive_from(pack, name, &CENSUS, path, max_bytes, read)
}

fn cached_archive_from<T>(
    pack: &Path,
    name: &str,
    sources: &[&str],
    path: &str,
    max_bytes: u64,
    read: impl Fn(&[u8]) -> Result<T>,
) -> Result<T> {
    let directory = pack.join("tiger");
    let cached = directory.join(format!("{name}.zip"));
    match fs::File::open(&cached) {
        Ok(file) => {
            let mut bytes = Vec::new();
            file.take(max_bytes + 1)
                .read_to_end(&mut bytes)
                .at("failed to read", &cached)?;
            if bytes.len() as u64 <= max_bytes
                && let Ok(archive) = read(&bytes)
            {
                return Ok(archive);
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(Error::io_path("failed to read", cached, source));
        }
    }
    fetch_to_cache(pack, name, sources, path, max_bytes)?;
    let mut bytes = Vec::new();
    fs::File::open(&cached)
        .and_then(|file| file.take(max_bytes + 1).read_to_end(&mut bytes))
        .at("failed to read", &cached)?;
    read(&bytes)
}

fn cached_valid(cached: &Path, max_bytes: u64) -> Option<u64> {
    let file = fs::File::open(cached).ok()?;
    let bytes = file.metadata().ok()?.len();
    (bytes <= max_bytes && zip::ZipArchive::new(file).is_ok()).then_some(bytes)
}

fn fetch_to_cache(
    pack: &Path,
    name: &str,
    sources: &[&str],
    path: &str,
    max_bytes: u64,
) -> Result<u64> {
    let directory = pack.join("tiger");
    let cached = directory.join(format!("{name}.zip"));
    let mut failures = Vec::new();
    for source in sources {
        let url = format!("{source}{path}");
        fs::create_dir_all(&directory)?;
        let partial = directory.join(format!("{name}.{}.part", uuid::Uuid::new_v4()));
        let fetched = fs::File::create(&partial)
            .at("failed to create", &partial)
            .and_then(|mut file| {
                let bytes = download(&url, max_bytes, &mut file)?;
                file.sync_all()?;
                Ok(bytes)
            })
            .and_then(|bytes| {
                if bytes > max_bytes {
                    return Err(Error::BadInput(format!(
                        "TIGER archive {name} exceeds maximum size"
                    )));
                }
                cached_valid(&partial, max_bytes).ok_or_else(|| {
                    Error::BadInput(format!("TIGER {name}: not a valid Zip archive"))
                })
            })
            .and_then(|bytes| {
                fs::rename(&partial, &cached).at("failed to store", &cached)?;
                Ok(bytes)
            });
        match fetched {
            Ok(bytes) => return Ok(bytes),
            Err(error) => {
                let _ = fs::remove_file(&partial);
                failures.push(format!("{url}: {error}"));
            }
        }
    }
    Err(Error::Fetch {
        url: path.to_string(),
        message: if failures.is_empty() {
            "no source to fetch from".to_owned()
        } else {
            failures.join("; ")
        },
    })
}

pub(super) fn fetch_archives(
    cache: &Path,
    extracts: Option<&[[f64; 4]]>,
    progress: &Progress,
) -> Result<()> {
    fetch_archives_from(cache, &CENSUS, extracts, progress)
}

fn fetch_archives_from(
    cache: &Path,
    sources: &[&str],
    extracts: Option<&[[f64; 4]]>,
    progress: &Progress,
) -> Result<()> {
    let supported: BTreeSet<_> = Gazetteer::load(cache)?
        .counties
        .into_iter()
        .map(|county| county.code)
        .collect();
    let mut shapes = county_shapes(cache, COUNTIES_NAME, COUNTIES_PATH)?;
    let mut counties = BTreeSet::new();
    for row in shapes.iter_shapes_and_records_as::<shapefile::Polygon, dbase::Record>() {
        progress.check()?;
        let (shape, row) = row.map_err(|error| bad(COUNTIES_NAME, error))?;
        let Some(code) = dbf_text(&row, "GEOID").filter(|code| supported.contains(*code)) else {
            continue;
        };
        let bounds = shape.bbox();
        let overlaps = |[west, south, east, north]: &[f64; 4]| {
            bounds.min.x <= *east
                && bounds.max.x >= *west
                && bounds.min.y <= *north
                && bounds.max.y >= *south
        };
        if extracts.is_none_or(|extracts| extracts.iter().any(overlaps)) {
            counties.insert(code.to_owned());
        }
    }
    let states: BTreeSet<_> = counties.iter().map(|county| &county[..2]).collect();
    let archives: Vec<_> = counties
        .iter()
        .flat_map(|county| {
            [CountyLayer::AddressFeatures, CountyLayer::Faces].map(|layer| {
                let CountyArchive { name, path } = CountyArchive::of(county, layer);
                (name, path, MAX_COUNTY_ARCHIVE_BYTES)
            })
        })
        .chain(states.into_iter().flat_map(|state| {
            [false, true].map(|historical| {
                let archive = BlockArchive::of(state, historical);
                let path = archive.path();
                (archive.name, path, MAX_BLOCK_ARCHIVE_BYTES)
            })
        }))
        .collect();
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(FETCHES_IN_FLIGHT)
        .build()
        .map_err(|error| Error::Inconsistent(error.to_string()))?;
    pool.install(|| {
        archives
            .par_iter()
            .try_for_each(|(name, path, max_bytes)| -> Result<()> {
                progress.check()?;
                let cached = cache.join("tiger").join(format!("{name}.zip"));
                let bytes = match cached_valid(&cached, *max_bytes) {
                    Some(bytes) => bytes,
                    None => fetch_to_cache(cache, name, sources, path, *max_bytes)?,
                };
                progress.advance(bytes);
                Ok(())
            })
    })
}

fn download(url: &str, max_bytes: u64, out: &mut impl Write) -> Result<u64> {
    let failed = |message: String| Error::Fetch {
        url: url.to_string(),
        message,
    };
    let mut bytes = 0;
    if let Some(rest) = url.strip_prefix("ftp://") {
        let (host, path) = rest
            .split_once('/')
            .ok_or_else(|| failed("no path".to_owned()))?;
        let address = if host.contains(':') {
            host.to_owned()
        } else {
            format!("{host}:21")
        };
        let connect = |address| {
            let stream = TcpStream::connect_timeout(&address, FETCH_TIMEOUT)?;
            stream.set_read_timeout(Some(FETCH_TIMEOUT))?;
            stream.set_write_timeout(Some(FETCH_TIMEOUT))?;
            Ok::<_, io::Error>(stream)
        };
        let mut control = Err(failed(format!("{host} has no address")));
        for address in address.to_socket_addrs()? {
            control = connect(address).map_err(Error::from);
            if control.is_ok() {
                break;
            }
        }
        let mut ftp = suppaftp::FtpStream::connect_with_stream(control?)
            .map_err(|error| failed(error.to_string()))?
            .passive_stream_builder(move |address| {
                connect(address).map_err(suppaftp::FtpError::ConnectionError)
            });
        ftp.set_mode(suppaftp::Mode::ExtendedPassive);
        ftp.login("anonymous", "anonymous")
            .and_then(|()| ftp.transfer_type(suppaftp::types::FileType::Binary))
            .and_then(|()| {
                ftp.retr(path, |reader| {
                    bytes = io::copy(&mut reader.take(max_bytes + 1), out)
                        .map_err(suppaftp::FtpError::ConnectionError)?;
                    Ok(())
                })
            })
            .map_err(|error| failed(error.to_string()))?;
        let _ = ftp.quit();
        return Ok(bytes);
    }
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(FETCH_TIMEOUT))
        .build()
        .into();
    let mut response = agent
        .get(url)
        .call()
        .map_err(|error| failed(error.to_string()))?;
    let mut body = response.body_mut().as_reader().take(max_bytes + 1);
    Ok(io::copy(&mut body, out)?)
}

const STREET_JOIN_M: f64 = 20.0;
const MAX_COUNTY_ARCHIVE_BYTES: u64 = 128 << 20;
const MAX_COUNTY_ENTRY_BYTES: u64 = 512 << 20;

const MAX_ARCHIVES_IN_FLIGHT: usize = 8;
const BYTES_PER_ARCHIVE_BYTE: u64 = 12;
const BYTES_PER_EXPANDED_BYTE: u64 = 4;
const BLOCK_POINT_BATCH: usize = 4096;
const MAX_BLOCK_ARCHIVE_BYTES: u64 = 512 << 20;

pub(super) struct Gate<'a> {
    memory: &'a Arc<Budget>,
}

struct Job<T> {
    input: T,
    bytes: usize,
}

impl<'a> Gate<'a> {
    pub(super) fn new(memory: &'a Arc<Budget>) -> Self {
        Self { memory }
    }

    fn run<T: Send, R: Send>(
        &self,
        jobs: impl Iterator<Item = Job<T>>,
        work: impl Fn(T) -> Result<R> + Sync,
        mut consume: impl FnMut(R),
    ) -> Result<()> {
        let mut jobs = jobs.peekable();
        let concurrent = rayon::current_num_threads().min(MAX_ARCHIVES_IN_FLIGHT);
        while jobs.peek().is_some() {
            let mut reserved = Reservation::empty(self.memory);
            let mut wave = Vec::with_capacity(concurrent);
            while wave.len() < concurrent {
                let Some(job) = jobs.peek() else { break };
                if !reserved.try_grow(job.bytes) {
                    if wave.is_empty() {
                        wave.push(jobs.next().expect("pending job").input);
                    }
                    break;
                }
                wave.push(jobs.next().expect("pending job").input);
            }
            let results = wave.into_par_iter().map(&work).collect::<Vec<_>>();
            for result in results {
                consume(result?);
            }
        }
        Ok(())
    }
}

fn archive_memory(cache: &Path, name: &str, archive_limit: u64) -> usize {
    let cached_size = || {
        let file = fs::File::open(cache.join("tiger").join(format!("{name}.zip"))).ok()?;
        let bytes = file.metadata().ok()?.len();
        if bytes > archive_limit {
            return None;
        }
        let mut archive = zip::ZipArchive::new(file).ok()?;
        let shape = archive.by_name(&format!("{name}.shp")).ok()?.size();
        let dbf = archive.by_name(&format!("{name}.dbf")).ok()?.size();
        Some((bytes, shape.saturating_add(dbf)))
    };
    let (archive, expanded) = cached_size().unwrap_or((archive_limit, 0));
    let bytes = archive
        .saturating_mul(BYTES_PER_ARCHIVE_BYTE)
        .max(archive.saturating_add(expanded.saturating_mul(BYTES_PER_EXPANDED_BYTE)));
    usize::try_from(bytes).unwrap_or(usize::MAX)
}

#[derive(Clone, Copy)]
enum CountyLayer {
    AddressFeatures,
    Faces,
}

struct CountyArchive {
    name: String,
    path: String,
}

impl CountyArchive {
    fn of(county: &str, layer: CountyLayer) -> Self {
        let (folder, layer) = match layer {
            CountyLayer::AddressFeatures => ("ADDRFEAT", "addrfeat"),
            CountyLayer::Faces => ("FACES", "faces"),
        };
        let name = format!("tl_2026_{county}_{layer}");
        let path = format!("geo/tiger/TIGER2026/{folder}/{name}.zip");
        Self { name, path }
    }

    fn memory(&self, cache: &Path) -> usize {
        archive_memory(cache, &self.name, MAX_COUNTY_ARCHIVE_BYTES)
    }
}

pub(super) fn counties_for_pack(
    path: &Path,
    cache: &Path,
    progress: &Progress,
    gate: &Gate<'_>,
) -> Result<BTreeSet<String>> {
    let (_, spatial) = open_spatial(path)?;
    let supported: BTreeSet<_> = Gazetteer::load(cache)?
        .counties
        .into_iter()
        .map(|county| county.code)
        .collect();
    let mut source = county_shapes(cache, COUNTIES_NAME, COUNTIES_PATH)?;
    let mut counties = BTreeSet::new();
    gate.run(
        source
            .iter_shapes_and_records_as::<shapefile::Polygon, dbase::Record>()
            .map(|input| {
                let bytes = input.as_ref().map_or(0, |(shape, _)| {
                    shape.rings().iter().fold(0usize, |total, ring| {
                        total.saturating_add(
                            ring.points()
                                .len()
                                .saturating_mul(4 * std::mem::size_of::<shapefile::Point>()),
                        )
                    })
                });
                Job { input, bytes }
            }),
        |row| {
            progress.check()?;
            let (shape, row) = row.map_err(|error| bad(COUNTIES_NAME, error))?;
            let code = dbf_text(&row, "GEOID")
                .filter(|code| code.len() == 5 && code.bytes().all(|byte| byte.is_ascii_digit()))
                .ok_or_else(|| bad(COUNTIES_NAME, "invalid county GEOID"))?;
            if !supported.contains(code) {
                return Ok(None);
            }
            let outline =
                geo::MultiPolygon::try_from(shape).map_err(|error| bad(COUNTIES_NAME, error))?;
            for polygon in &outline.0 {
                if spatial.has_street_or_address(polygon)? {
                    return Ok(Some(code.to_string()));
                }
            }
            Ok(None)
        },
        |code| counties.extend(code),
    )?;
    Ok(counties)
}

struct RangeArchives {
    features: CountyArchive,
    faces: CountyArchive,
}

#[derive(Default)]
struct CountyRanges {
    ranges: Vec<Range>,
    block_sides: Vec<(u64, u64)>,
    zip_sides: Vec<(u64, u64)>,
}

pub(super) fn add_ranges(
    sealed: &mut pack::SealedPack,
    cache: &Path,
    counties: &BTreeSet<String>,
    progress: &Progress,
    gate: &Gate<'_>,
) -> Result<Vec<(&'static str, u64)>> {
    let CountyRanges {
        ranges,
        block_sides,
        zip_sides,
    } = {
        let (pack, spatial) = open_spatial(&sealed.path())?;
        let jobs = counties.iter().map(|county| {
            let features = CountyArchive::of(county, CountyLayer::AddressFeatures);
            let faces = CountyArchive::of(county, CountyLayer::Faces);
            let bytes = features.memory(cache).saturating_add(faces.memory(cache));
            Job {
                input: RangeArchives { features, faces },
                bytes,
            }
        });
        let mut ranges = CountyRanges::default();
        gate.run(
            jobs,
            |archives| county_ranges(cache, &pack, &spatial, progress, archives),
            |mut county| {
                ranges.ranges.append(&mut county.ranges);
                ranges.block_sides.append(&mut county.block_sides);
                ranges.zip_sides.append(&mut county.zip_sides);
            },
        )?;
        ranges
    };
    [
        (tiger::SECTION, tiger::encode(ranges)?),
        (
            tiger::SIDE_BLOCKS_SECTION,
            tiger::encode_unambiguous(block_sides),
        ),
        (
            tiger::SIDE_ZIPS_SECTION,
            tiger::encode_unambiguous(zip_sides),
        ),
    ]
    .into_iter()
    .filter(|(_, bytes)| !bytes.is_empty())
    .map(|(section, bytes)| {
        sealed.add_section(section, tiger::VERSION, &bytes)?;
        Ok((section, bytes.len() as u64))
    })
    .collect()
}

fn county_ranges(
    cache: &Path,
    pack: &pack::Reader,
    spatial: &spatial_index::Reader,
    progress: &Progress,
    archives: RangeArchives,
) -> Result<CountyRanges> {
    progress.check()?;
    let RangeArchives { features, faces } = archives;
    let CountyArchive { name, path } = features;
    let mut reader = county_shapes(cache, &name, &path)?;
    let matched = reader
        .iter_shapes_and_records_as::<Polyline, dbase::Record>()
        .par_bridge()
        .map(|row| {
            progress.check()?;
            let (shape, record) = row.map_err(|error| bad(&name, error))?;
            match_ranges(pack, spatial, &shape, &record)
        })
        .try_reduce(Vec::new, |mut left, mut right| {
            left.append(&mut right);
            Ok(left)
        })?;
    drop(reader);
    let faces = county_faces(cache, &faces)?;
    let mut output = CountyRanges::default();
    for (range, [left, right]) in matched {
        for (side, face) in [(b'L', left), (b'R', right)] {
            if let Some(face) = face.and_then(|id| faces.get(&id)) {
                let key = range.side_key(side);
                output.block_sides.push((key, face.block));
                if side == range.side
                    && range.zip.is_none()
                    && let Some(zip) = face.zip
                {
                    output.zip_sides.push((key, zip));
                }
            }
        }
        output.ranges.push(range);
    }
    Ok(output)
}

fn match_ranges(
    pack: &pack::Reader,
    spatial: &spatial_index::Reader,
    shape: &Polyline,
    row: &dbase::Record,
) -> Result<Vec<(Range, [Option<u64>; 2])>> {
    let field = |name| dbf_text(row, name);
    let line = match row.get("TLID") {
        Some(dbase::FieldValue::Numeric(Some(value))) => *value as u32,
        _ => return Ok(Vec::new()),
    };
    let Some(name) = field("FULLNAME").filter(|name| !name.is_empty()) else {
        return Ok(Vec::new());
    };
    let sides = [
        (b'L', "LFROMHN", "LTOHN", "PARITYL", "ZIPL", "OFFSETL"),
        (b'R', "RFROMHN", "RTOHN", "PARITYR", "ZIPR", "OFFSETR"),
    ];
    let sides = sides
        .into_iter()
        .filter_map(|(side, from, to, parity, zip, offset)| {
            if field(offset) == Some("Y") {
                return None;
            }
            let from = field(from)?.parse::<u32>().ok()?;
            let to = field(to)?.parse::<u32>().ok()?;
            let step = match field(parity)? {
                "E" if from % 2 == 0 && to % 2 == 0 => 2,
                "O" if from % 2 == 1 && to % 2 == 1 => 2,
                "B" => 1,
                _ => return None,
            };
            let zip = field(zip)
                .filter(|zip| zip.len() == 5 && zip.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|zip| zip.parse().ok());
            Some((side, from, to, step, zip))
        })
        .collect::<Vec<_>>();
    if sides.is_empty() {
        return Ok(Vec::new());
    }
    let [part] = shape.parts().as_slice() else {
        return Ok(Vec::new());
    };
    let points: Vec<_> = part.iter().map(|point| [point.x, point.y]).collect();
    let [first, .., last] = points.as_slice() else {
        return Ok(Vec::new());
    };
    let length = points
        .windows(2)
        .map(|pair| road::planar_m(pair[0], pair[1]))
        .sum::<f64>();
    if length < 5.0 {
        return Ok(Vec::new());
    }
    let mut middle = length / 2.0;
    let mut midpoint = *first;
    for pair in points.windows(2) {
        let segment = road::planar_m(pair[0], pair[1]);
        if segment > 0.0 && middle <= segment {
            midpoint = along(pair[0], pair[1], middle / segment);
            break;
        }
        middle -= segment;
    }
    let positions = [*first, midpoint, *last];
    let mut matches = Vec::new();
    for hit in
        spatial.segment_candidates(midpoint[0], midpoint[1], Layer::Street, STREET_JOIN_M, 6)?
    {
        let names = pack.records().names(hit.record_id)?;
        if !names.iter().any(|osm| road::same_road(osm, name)) {
            continue;
        }
        let Some(projected) = spatial.project_on_line(hit.record_id, &positions)? else {
            continue;
        };
        let [(start, first_gap), (middle, mid_gap), (end, last_gap)] = projected.as_slice() else {
            continue;
        };
        if (middle - (start + end) / 2.0).abs() > (start - end).abs() * 0.25
            || (start - end).abs() < 1e-5
            || [*first_gap, *mid_gap, *last_gap]
                .into_iter()
                .any(|gap| gap > STREET_JOIN_M)
        {
            continue;
        }
        if [*first_gap, *last_gap].into_iter().sum::<f64>() > length * 0.5 {
            continue;
        }
        matches.push((
            first_gap + mid_gap + last_gap,
            hit.record_id,
            *start as f32,
            *end as f32,
        ));
    }
    matches.sort_unstable_by(|left, right| left.0.total_cmp(&right.0));
    let Some(&(gap, street, start, end)) = matches.first() else {
        return Ok(Vec::new());
    };
    if matches.get(1).is_some_and(|next| next.0 - gap < 12.0) {
        return Ok(Vec::new());
    }
    Ok(sides
        .into_iter()
        .map(|(side, from, to, step, zip)| {
            (
                Range {
                    street,
                    from,
                    to,
                    start,
                    end,
                    zip,
                    line,
                    step,
                    side,
                },
                [dbf_int(row, "TFIDL"), dbf_int(row, "TFIDR")],
            )
        })
        .collect())
}

fn bad(name: &str, error: impl std::fmt::Display) -> Error {
    Error::BadInput(format!("TIGER {name}: {error}"))
}

fn open_spatial(path: &Path) -> Result<(pack::Reader, spatial_index::Reader)> {
    let pack = pack::Reader::open(path)?;
    let spatial = spatial_index::Reader::open(pack.container(), pack.records().clone())?;
    Ok((pack, spatial))
}

fn county_shapes(cache: &Path, name: &str, path: &str) -> Result<ShapeReader> {
    cached_archive(cache, name, path, MAX_COUNTY_ARCHIVE_BYTES, |bytes| {
        shape_reader(bytes, name, MAX_COUNTY_ENTRY_BYTES, MAX_COUNTY_ENTRY_BYTES)
    })
}

fn zip_archive<'a>(bytes: &'a [u8], name: &str) -> Result<zip::ZipArchive<Cursor<&'a [u8]>>> {
    zip::ZipArchive::new(Cursor::new(bytes)).map_err(|error| bad(name, error))
}

type ShapeReader = shapefile::Reader<Cursor<Vec<u8>>, Cursor<Vec<u8>>>;

fn shape_reader(bytes: &[u8], name: &str, shape_limit: u64, dbf_limit: u64) -> Result<ShapeReader> {
    let mut archive = zip_archive(bytes, name)?;
    let geometry = shapefile::ShapeReader::new(zip_entry(&mut archive, name, "shp", shape_limit)?)
        .map_err(|error| bad(name, error))?;
    let attributes = dbase::Reader::new(zip_entry(&mut archive, name, "dbf", dbf_limit)?)
        .map_err(|error| bad(name, error))?;
    Ok(shapefile::Reader::new(geometry, attributes))
}

fn zip_entry<R: Read + io::Seek>(
    archive: &mut zip::ZipArchive<R>,
    name: &str,
    extension: &str,
    limit: u64,
) -> Result<Cursor<Vec<u8>>> {
    let file = archive
        .by_name(&format!("{name}.{extension}"))
        .map_err(|error| bad(name, error))?;
    if !file.is_file() {
        return Err(bad(name, format_args!("{extension} entry is not a file")));
    }
    if file.size() > limit {
        return Err(bad(name, "entry exceeds maximum size"));
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(bad(name, "entry exceeds maximum size"));
    }
    Ok(Cursor::new(bytes))
}

struct CensusBlock {
    code: u64,
    outline: geo::MultiPolygon<f64>,
    bounds: rstar::AABB<[f64; 2]>,
}

impl rstar::RTreeObject for CensusBlock {
    type Envelope = rstar::AABB<[f64; 2]>;

    fn envelope(&self) -> Self::Envelope {
        self.bounds
    }
}

struct BlockArchive {
    name: String,
    folder: &'static str,
    field: &'static str,
}

impl BlockArchive {
    fn path(&self) -> String {
        format!("geo/tiger/{}/{}.zip", self.folder, self.name)
    }

    fn of(state: &str, historical: bool) -> Self {
        if historical {
            Self {
                name: format!("tl_2010_{state}_tabblock10"),
                folder: "TIGER2010/TABBLOCK/2010",
                field: "GEOID10",
            }
        } else {
            Self {
                name: format!("tl_2026_{state}_tabblock20"),
                folder: "TIGER2026/TABBLOCK20",
                field: "GEOID20",
            }
        }
    }
}

pub(super) fn add_blocks(
    sealed: &mut pack::SealedPack,
    cache: &Path,
    counties: &BTreeSet<String>,
    progress: &Progress,
    historical: bool,
    gate: &Gate<'_>,
) -> Result<u64> {
    let mut codes = Vec::new();
    {
        let (_, spatial) = open_spatial(&sealed.path())?;
        let states: BTreeSet<_> = counties.iter().map(|county| &county[..2]).collect();
        let jobs = states.into_iter().map(|state| {
            let input = BlockArchive::of(state, historical);
            let bytes = archive_memory(cache, &input.name, MAX_BLOCK_ARCHIVE_BYTES);
            Job { input, bytes }
        });
        gate.run(
            jobs,
            |archive| state_blocks(&spatial, cache, progress, archive),
            |mut found| codes.append(&mut found),
        )?;
    }
    let bytes = tiger::encode_blocks(codes);
    if !bytes.is_empty() {
        let section = if historical {
            tiger::HISTORICAL_SECTION
        } else {
            tiger::BLOCKS_SECTION
        };
        sealed.add_section(section, tiger::VERSION, &bytes)?;
    }
    Ok(bytes.len() as u64)
}

fn state_blocks(
    spatial: &spatial_index::Reader,
    cache: &Path,
    progress: &Progress,
    archive: BlockArchive,
) -> Result<Vec<(pack::RowIndex, u64)>> {
    use geo::BoundingRect;

    progress.check()?;
    let path = archive.path();
    let BlockArchive { name, field, .. } = archive;
    let mut reader = cached_archive(cache, &name, &path, MAX_BLOCK_ARCHIVE_BYTES, |bytes| {
        shape_reader(bytes, &name, 2 << 30, 512 << 20)
    })?;
    let mut areas = Vec::new();
    for row in reader.iter_shapes_and_records_as::<shapefile::Polygon, dbase::Record>() {
        progress.check()?;
        let (shape, row) = row.map_err(|error| bad(&name, error))?;
        let code = match row.get(field) {
            Some(dbase::FieldValue::Character(Some(code))) if code.len() == 15 => {
                code.parse::<u64>().map_err(|error| bad(&name, error))?
            }
            _ => return Err(bad(&name, format_args!("block has no {field}"))),
        };
        let outline = geo::MultiPolygon::try_from(shape).map_err(|error| bad(&name, error))?;
        if let Some(bounds) = outline.bounding_rect() {
            areas.push(CensusBlock {
                code,
                outline,
                bounds: envelope_from_rect(bounds),
            });
        }
    }
    drop(reader);
    let tree = rstar::RTree::bulk_load(areas);
    if tree.size() == 0 {
        return Ok(Vec::new());
    }
    let extent = tree.root().envelope();
    let (min, max) = (extent.lower(), extent.upper());
    let mut codes = Vec::new();
    let mut points = Vec::with_capacity(BLOCK_POINT_BATCH);
    let mut match_points = |points: &mut Vec<(pack::RowIndex, [f64; 2])>| -> Result<()> {
        progress.check()?;
        let matches = points
            .par_iter()
            .filter_map(|&(id, point)| unique_block(&tree, point).map(|code| (id, code)))
            .collect::<Vec<_>>();
        codes.extend(matches);
        points.clear();
        Ok(())
    };
    spatial.address_points_in_box([min[0], min[1], max[0], max[1]], |id, point| {
        progress.check()?;
        points.push((id, point));
        if points.len() == BLOCK_POINT_BATCH {
            match_points(&mut points)?;
        }
        Ok(())
    })?;
    if !points.is_empty() {
        match_points(&mut points)?;
    }
    Ok(codes)
}

fn unique_block(tree: &rstar::RTree<CensusBlock>, point: [f64; 2]) -> Option<u64> {
    use geo::Contains;
    let target = geo::Point::new(point[0], point[1]);
    let mut areas = tree
        .locate_in_envelope_intersecting(rstar::AABB::from_point(point))
        .filter(|block| block.outline.contains(&target));
    match (areas.next(), areas.next()) {
        (Some(area), None) => Some(area.code),
        _ => None,
    }
}

fn dbf_int(row: &dbase::Record, field: &str) -> Option<u64> {
    match row.get(field)? {
        dbase::FieldValue::Numeric(Some(value)) if *value > 0.0 => Some(*value as u64),
        _ => None,
    }
}

fn dbf_text<'a>(row: &'a dbase::Record, field: &str) -> Option<&'a str> {
    match row.get(field)? {
        dbase::FieldValue::Character(Some(value)) => Some(value.trim()),
        _ => None,
    }
}

struct Face {
    block: u64,
    zip: Option<u64>,
}

fn county_faces(cache: &Path, faces: &CountyArchive) -> Result<HashMap<u64, Face>> {
    let CountyArchive { name, path } = faces;
    let mut reader = cached_archive(cache, name, path, MAX_COUNTY_ARCHIVE_BYTES, |bytes| {
        let mut archive = zip_archive(bytes, name)?;
        let table = zip_entry(&mut archive, name, "dbf", MAX_COUNTY_ENTRY_BYTES)?;
        dbase::Reader::new(table).map_err(|error| bad(name, error))
    })?;
    let mut faces = HashMap::new();
    for row in reader.iter_records() {
        let row = row.map_err(|error| bad(name, error))?;
        let Some(id) = dbf_int(&row, "TFID") else {
            continue;
        };
        let mut block = 0;
        for (field, scale) in [
            ("STATEFP20", 100),
            ("COUNTYFP20", 1000),
            ("TRACTCE20", 1_000_000),
            ("BLOCKCE20", 10_000),
        ] {
            let Some(value) = dbf_text(&row, field)
                .and_then(|v| v.parse::<u64>().ok())
                .filter(|v| *v < scale)
            else {
                block = 0;
                break;
            };
            block = block * scale + value;
        }
        if block != 0 {
            let zip = dbf_text(&row, "ZCTA5CE20")
                .filter(|v| v.len() == 5)
                .and_then(|v| v.parse().ok());
            faces.insert(id, Face { block, zip });
        }
    }
    Ok(faces)
}

pub(super) fn add_zcta(
    sealed: &mut pack::SealedPack,
    cache: &Path,
    counties: &BTreeSet<String>,
    progress: &Progress,
    gate: &Gate<'_>,
) -> Result<u64> {
    let mut zip_codes = Vec::new();
    {
        let (pack, spatial) = open_spatial(&sealed.path())?;
        let jobs = counties.iter().map(|county| {
            let input = CountyArchive::of(county, CountyLayer::Faces);
            let bytes = input.memory(cache);
            Job { input, bytes }
        });
        gate.run(
            jobs,
            |archive| county_zcta(cache, &pack, &spatial, progress, archive),
            |mut found| zip_codes.append(&mut found),
        )?;
    }
    let bytes = tiger::encode_unambiguous(zip_codes);
    if !bytes.is_empty() {
        sealed.add_section(tiger::ZCTA_SECTION, tiger::VERSION, &bytes)?;
    }
    Ok(bytes.len() as u64)
}

fn county_zcta(
    cache: &Path,
    pack: &pack::Reader,
    spatial: &spatial_index::Reader,
    progress: &Progress,
    archive: CountyArchive,
) -> Result<Vec<(pack::RowIndex, u64)>> {
    use geo::Contains;

    let CountyArchive { name, path } = archive;
    let mut reader = county_shapes(cache, &name, &path)?;
    let mut codes = Vec::new();
    for row in reader.iter_shapes_and_records_as::<shapefile::Polygon, dbase::Record>() {
        progress.check()?;
        let (shape, row) = row.map_err(|error| bad(&name, error))?;
        let Some(code) = dbf_text(&row, "ZCTA5CE20")
            .filter(|s| s.len() == 5)
            .and_then(|s| s.parse::<u64>().ok())
        else {
            continue;
        };
        let bounds = shape.bbox();
        let (min, max) = (bounds.min, bounds.max);
        let outline = geo::MultiPolygon::try_from(shape).map_err(|error| bad(&name, error))?;
        spatial.address_points_in_box([min.x, min.y, max.x, max.y], |id, point| {
            if outline.contains(&geo::Point::new(point[0], point[1])) {
                let summary = pack.record_summary(id)?;
                if summary.address.postcode.is_none() && summary.street_postcode.is_none() {
                    codes.push((id, code));
                }
            }
            Ok(())
        })?;
    }
    Ok(codes)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;
    use crate::{
        builder::progress::TerminalObserver,
        geo::point_geometry,
        pack::fixture::PackFixture,
        record::{
            AddressComponents, AddressRecord, LocationPrecision, ObjectType, SourceProvenance,
        },
        test_support::TempDir,
    };

    #[test]
    fn archive_jobs_share_the_build_budget_and_finish_in_input_order() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .expect("workers");
        let memory = Budget::new(100);
        let _held = Reservation::forced(&memory, 20);
        let retained = memory.used();
        let gate = Gate::new(&memory);
        let jobs = [("06", 40), ("10", 40), ("11", 70), ("42", 120), ("48", 20)];
        let mut output = Vec::new();
        pool.install(|| {
            gate.run(
                jobs.into_iter().map(|(input, bytes)| Job { input, bytes }),
                |state| Ok((state, memory.used())),
                |result| output.push(result),
            )
            .expect("ordered jobs");
        });
        assert_eq!(
            output.iter().map(|(state, _)| *state).collect::<Vec<_>>(),
            jobs.map(|(state, _)| state)
        );
        for ((state, used), (_, weight)) in output.into_iter().zip(jobs) {
            if weight > memory.limit() - retained {
                assert_eq!(used, retained, "{state} has no other archives admitted");
            } else {
                assert!(
                    (retained + weight..=memory.limit()).contains(&used),
                    "{state} fits beside existing reservations and other admitted archives"
                );
            }
        }
        assert_eq!(memory.used(), retained);
    }

    #[test]
    fn archive_jobs_report_the_first_input_error_in_a_wave() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .expect("workers");
        let memory = Budget::new(100);
        let gate = Gate::new(&memory);
        let jobs = ["invalid Delaware archive", "invalid Texas archive"];
        let result = pool.install(|| {
            gate.run(
                jobs.into_iter().map(|input| Job { input, bytes: 50 }),
                |name| Err::<(), _>(Error::Decode(name)),
                |()| unreachable!("invalid jobs have no result"),
            )
        });
        assert!(matches!(
            result,
            Err(Error::Decode("invalid Delaware archive"))
        ));
        assert_eq!(memory.used(), 0);
    }

    struct BlockFixture {
        west: f64,
        east: f64,
        code: &'static str,
    }

    fn write_blocks(cache: &Path, archive: &BlockArchive, blocks: &[BlockFixture]) {
        let mut shapes = Cursor::new(Vec::new());
        let mut attributes = Cursor::new(Vec::new());
        {
            let geometry = shapefile::ShapeWriter::new(&mut shapes);
            let fields = dbase::TableWriterBuilder::new()
                .add_character_field(archive.field.try_into().expect("GEOID field"), 15)
                .build_with_dest(&mut attributes);
            let mut writer = shapefile::Writer::new(geometry, fields);
            for block in blocks {
                let polygon = shapefile::Polygon::new(shapefile::PolygonRing::Outer(vec![
                    shapefile::Point::new(block.west, 0.0),
                    shapefile::Point::new(block.west, 1.0),
                    shapefile::Point::new(block.east, 1.0),
                    shapefile::Point::new(block.east, 0.0),
                ]));
                let mut row = dbase::Record::default();
                row.insert(
                    archive.field.to_string(),
                    dbase::FieldValue::Character(Some(block.code.to_string())),
                );
                writer
                    .write_shape_and_record(&polygon, &row)
                    .expect("block");
            }
        }
        let path = cache.join("tiger").join(format!("{}.zip", archive.name));
        let mut zip = zip::ZipWriter::new(fs::File::create(path).expect("cache archive"));
        for (extension, bytes) in [
            ("shp", shapes.into_inner()),
            ("dbf", attributes.into_inner()),
        ] {
            zip.start_file(
                format!("{}.{extension}", archive.name),
                zip::write::SimpleFileOptions::default(),
            )
            .expect("archive entry");
            zip.write_all(&bytes).expect("archive entry bytes");
        }
        zip.finish().expect("archive");
    }

    #[test]
    fn block_jobs_keep_the_lowest_cross_state_code_and_drop_ambiguous_state_matches() {
        let dir = TempDir::new("tiger-blocks");
        fs::create_dir(dir.join("tiger")).expect("cache");
        let mut pack = PackFixture::create(dir.join("pack")).expect("pack");
        let rows = [(1_i64, 0.5), (3, 1.5), (7, 3.5), (9, 4.5)].map(|(id, lon)| {
            let address = AddressRecord {
                address: AddressComponents {
                    number: id.to_string(),
                    block_number_len: None,
                    street: Some("King Street".to_string()),
                    place: None,
                    unit: None,
                    locality: None,
                    areas: Vec::new(),
                    region: None,
                    postcode: None,
                    country: None,
                },
                building: None,
                street_postcodes: Vec::new(),
                geometry: point_geometry(lon, 0.5),
                location_precision: LocationPrecision::Point,
                source: SourceProvenance::osm(ObjectType::Node, id),
                disputed: false,
                access: Vec::new(),
            };
            pack.add(&address.into(), None).expect("address")
        });
        let (mut sealed, _) = pack.seal().expect("seal");
        let memory = Budget::new(256 << 20);
        let gate = Gate::new(&memory);
        let progress = Progress::new(Arc::new(TerminalObserver::new()), Arc::default());
        let counties = BTreeSet::from(["10001".into(), "11001".into()]);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .expect("workers");
        for (historical, broad, overlap, other, expected) in [
            (
                false,
                "100010000000003",
                "100010000000004",
                "110010000000001",
                [
                    Some(100_010_000_000_003),
                    Some(110_010_000_000_001),
                    Some(100_010_000_000_003),
                    None,
                ],
            ),
            (
                true,
                "100010000000013",
                "100010000000014",
                "110010000000011",
                [
                    Some(100_010_000_000_013),
                    Some(110_010_000_000_011),
                    Some(100_010_000_000_013),
                    None,
                ],
            ),
        ] {
            write_blocks(
                &dir,
                &BlockArchive::of("10", historical),
                &[
                    BlockFixture {
                        west: 0.0,
                        east: 4.0,
                        code: broad,
                    },
                    BlockFixture {
                        west: 1.0,
                        east: 2.0,
                        code: overlap,
                    },
                ],
            );
            write_blocks(
                &dir,
                &BlockArchive::of("11", historical),
                &[BlockFixture {
                    west: 0.0,
                    east: 2.0,
                    code: other,
                }],
            );
            pool.install(|| add_blocks(&mut sealed, &dir, &counties, &progress, historical, &gate))
                .expect("blocks");
            let reader = pack::Reader::open(sealed.path()).expect("read blocks");
            let blocks = if historical {
                reader.tiger_historical
            } else {
                reader.tiger_blocks
            };
            assert_eq!(rows.map(|row| blocks.value(row)), expected);
        }
    }

    fn fixture_zip() -> Vec<u8> {
        let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
        archive
            .start_file("fixture.dbf", zip::write::SimpleFileOptions::default())
            .unwrap();
        archive.write_all(b"test data").unwrap();
        archive.finish().unwrap().into_inner()
    }

    fn line(reader: &mut impl io::BufRead) -> String {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        line.trim_end().to_owned()
    }

    fn website(status: u16, body: &[u8]) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/", listener.local_addr().unwrap());
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = Arc::clone(&asked);
        let body = body.to_vec();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = io::BufReader::new(stream.try_clone().unwrap());
                let request = line(&mut reader);
                let path = request.split(' ').nth(1).unwrap_or_default();
                log.lock()
                    .unwrap()
                    .push(path.trim_start_matches('/').to_owned());
                while !line(&mut reader).is_empty() {}
                write!(
                    stream,
                    "HTTP/1.1 {status} Answer\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .unwrap();
                stream.write_all(&body).unwrap();
            }
        });
        (base, asked)
    }

    fn mirror(file: Option<&[u8]>) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("ftp://{}/", listener.local_addr().unwrap());
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&hits);
        let file = file.map(<[u8]>::to_vec);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut control = stream.unwrap();
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut reader = io::BufReader::new(control.try_clone().unwrap());
                let mut data = None;
                control.write_all(b"220 ready\r\n").unwrap();
                loop {
                    let command = line(&mut reader);
                    let verb = command.split(' ').next().unwrap_or_default().to_owned();
                    let reply = match verb.as_str() {
                        "USER" => "331 password\r\n".to_owned(),
                        "PASS" => "230 in\r\n".to_owned(),
                        "TYPE" => "200 binary\r\n".to_owned(),
                        "EPSV" => {
                            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                            let port = listener.local_addr().unwrap().port();
                            data = Some(listener);
                            format!("229 Entering Extended Passive Mode (|||{port}|)\r\n")
                        }
                        "RETR" => match (&file, data.take()) {
                            (Some(file), Some(listener)) => {
                                control.write_all(b"150 sending\r\n").unwrap();
                                let (mut stream, _) = listener.accept().unwrap();
                                stream.write_all(file).unwrap();
                                drop(stream);
                                "226 sent\r\n".to_owned()
                            }
                            _ => "550 no such file\r\n".to_owned(),
                        },
                        "QUIT" | "" => {
                            let _ = control.write_all(b"221 bye\r\n");
                            break;
                        }
                        _ => "502 not here\r\n".to_owned(),
                    };
                    control.write_all(reply.as_bytes()).unwrap();
                }
            }
        });
        (base, hits)
    }

    fn fetch(root: &Path, sources: &[&str]) -> Result<Vec<u8>> {
        cached_archive_from(root, "fixture", sources, "fixture.zip", 1024, |bytes| {
            let mut archive = zip_archive(bytes, "fixture")?;
            zip_entry(&mut archive, "fixture", "dbf", 32)
        })
        .map(Cursor::into_inner)
    }

    const REJECTED: &[u8] =
        b"<html><head><title>Request Rejected</title></head><body>The requested URL was rejected.</body></html>";

    #[test]
    fn a_tiger_archive_the_website_refuses_comes_from_the_ftp_mirror() {
        let zip = fixture_zip();
        for (status, body) in [(200, REJECTED), (403, &b"Forbidden"[..])] {
            let root = TempDir::new("tiger-mirror");
            let (website, asked) = website(status, body);
            let (mirror, mirrored) = mirror(Some(&zip));
            assert_eq!(
                fetch(&root, &[&website, &mirror]).unwrap(),
                b"test data",
                "status {status}"
            );
            assert_eq!(fs::read(root.join("tiger/fixture.zip")).unwrap(), zip);
            assert_eq!(asked.lock().unwrap().len(), 1);
            assert_eq!(mirrored.load(std::sync::atomic::Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn a_tiger_archive_the_website_serves_never_asks_the_mirror() {
        let root = TempDir::new("tiger-website");
        let (website, _) = website(200, &fixture_zip());
        let (mirror, mirrored) = mirror(None);
        assert_eq!(fetch(&root, &[&website, &mirror]).unwrap(), b"test data");
        assert_eq!(mirrored.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn a_tiger_archive_no_source_serves_fails_naming_every_source() {
        let root = TempDir::new("tiger-nowhere");
        let (website, _) = website(200, REJECTED);
        let (mirror, _) = mirror(None);
        let Err(Error::Fetch { url, message }) = fetch(&root, &[&website, &mirror]) else {
            panic!("no source serves the archive");
        };
        assert_eq!(url, "fixture.zip");
        assert!(
            message.contains(&format!("{website}fixture.zip")),
            "{message}"
        );
        assert!(
            message.contains(&format!("{mirror}fixture.zip")),
            "{message}"
        );
        assert!(!root.join("tiger/fixture.zip").exists());
    }

    #[test]
    fn a_corrupt_cached_tiger_archive_is_fetched_again() {
        let root = TempDir::new("tiger-corrupt");
        fs::create_dir_all(root.join("tiger")).unwrap();
        fs::write(root.join("tiger/fixture.zip"), REJECTED).unwrap();
        let zip = fixture_zip();
        let (website, asked) = website(200, &zip);
        assert_eq!(fetch(&root, &[&website]).unwrap(), b"test data");
        assert_eq!(asked.lock().unwrap().len(), 1);
        assert_eq!(fs::read(root.join("tiger/fixture.zip")).unwrap(), zip);
    }

    fn write_counties(cache: &Path, counties: &[(&str, &str, [f64; 4])]) {
        fs::create_dir_all(cache.join("tiger")).unwrap();
        let mut table = String::from("USPS|GEOID|NAME|INTPTLAT|INTPTLONG\n");
        for (state, code, [west, south, east, north]) in counties {
            let (lat, lon) = (f64::midpoint(*south, *north), f64::midpoint(*west, *east));
            table.push_str(&format!("{state}|{code}|County {code}|{lat}|{lon}\n"));
        }
        let mut gazetteer =
            zip::ZipWriter::new(fs::File::create(cache.join(format!("tiger/{NAME}.zip"))).unwrap());
        gazetteer
            .start_file(
                format!("{NAME}.txt"),
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
        gazetteer.write_all(table.as_bytes()).unwrap();
        gazetteer.finish().unwrap();
        let mut shapes = Cursor::new(Vec::new());
        let mut attributes = Cursor::new(Vec::new());
        {
            let geometry = shapefile::ShapeWriter::new(&mut shapes);
            let fields = dbase::TableWriterBuilder::new()
                .add_character_field("GEOID".try_into().unwrap(), 5)
                .build_with_dest(&mut attributes);
            let mut writer = shapefile::Writer::new(geometry, fields);
            for (_, code, [west, south, east, north]) in counties {
                let polygon = shapefile::Polygon::new(shapefile::PolygonRing::Outer(vec![
                    shapefile::Point::new(*west, *south),
                    shapefile::Point::new(*west, *north),
                    shapefile::Point::new(*east, *north),
                    shapefile::Point::new(*east, *south),
                ]));
                let mut row = dbase::Record::default();
                row.insert(
                    "GEOID".to_owned(),
                    dbase::FieldValue::Character(Some((*code).to_owned())),
                );
                writer.write_shape_and_record(&polygon, &row).unwrap();
            }
        }
        let mut zip = zip::ZipWriter::new(
            fs::File::create(cache.join(format!("tiger/{COUNTIES_NAME}.zip"))).unwrap(),
        );
        for (extension, bytes) in [
            ("shp", shapes.into_inner()),
            ("dbf", attributes.into_inner()),
        ] {
            zip.start_file(
                format!("{COUNTIES_NAME}.{extension}"),
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
            zip.write_all(&bytes).unwrap();
        }
        zip.finish().unwrap();
    }

    const DELAWARE: [f64; 4] = [-75.8, 38.4, -75.0, 39.9];

    #[test]
    fn a_build_downloads_the_tiger_archives_of_the_counties_its_input_overlaps_first() {
        let root = TempDir::new("tiger-fetch");
        write_counties(
            &root,
            &[
                ("DE", "10001", [-75.8, 38.8, -75.3, 39.4]),
                ("CA", "06075", [-122.6, 37.7, -122.3, 37.9]),
            ],
        );
        let (website, asked) = website(200, &fixture_zip());
        let progress = Progress::new(Arc::new(TerminalObserver::new()), Arc::default());
        fetch_archives_from(&root, &[&website], Some(&[DELAWARE]), &progress).unwrap();
        let mut paths = asked.lock().unwrap().clone();
        paths.sort();
        assert_eq!(
            paths,
            [
                "geo/tiger/TIGER2010/TABBLOCK/2010/tl_2010_10_tabblock10.zip",
                "geo/tiger/TIGER2026/ADDRFEAT/tl_2026_10001_addrfeat.zip",
                "geo/tiger/TIGER2026/FACES/tl_2026_10001_faces.zip",
                "geo/tiger/TIGER2026/TABBLOCK20/tl_2026_10_tabblock20.zip",
            ]
        );
        for name in [
            "tl_2010_10_tabblock10",
            "tl_2026_10001_addrfeat",
            "tl_2026_10001_faces",
            "tl_2026_10_tabblock20",
        ] {
            assert_eq!(
                fs::read(root.join(format!("tiger/{name}.zip"))).unwrap(),
                fixture_zip()
            );
        }
        fetch_archives_from(&root, &[&website], Some(&[DELAWARE]), &progress).unwrap();
        assert_eq!(
            asked.lock().unwrap().len(),
            4,
            "a cached archive is not asked again"
        );
    }

    #[test]
    fn a_tiger_archive_no_source_serves_stops_the_download_step() {
        let root = TempDir::new("tiger-fetch-refused");
        write_counties(&root, &[("DE", "10001", [-75.8, 38.8, -75.3, 39.4])]);
        let (website, _) = website(200, REJECTED);
        let progress = Progress::new(Arc::new(TerminalObserver::new()), Arc::default());
        let result = fetch_archives_from(&root, &[&website], Some(&[DELAWARE]), &progress);
        assert!(matches!(result, Err(Error::Fetch { .. })), "{result:?}");
    }

    #[test]
    fn cache_requires_the_requested_entry() {
        let root = TempDir::new("tiger-cache");
        let cache = root.join("tiger");
        fs::create_dir_all(&cache).unwrap();
        let path = cache.join("fixture.zip");
        let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
        archive
            .start_file("fixture.dbf", zip::write::SimpleFileOptions::default())
            .unwrap();
        archive.write_all(b"test data").unwrap();
        let bytes = archive.finish().unwrap().into_inner();
        fs::write(&path, &bytes).unwrap();

        let load = |entry, limit| {
            cached_archive_from(&root, "fixture", &[], "fixture.zip", limit, |bytes| {
                let mut archive = zip_archive(bytes, "fixture")?;
                zip_entry(&mut archive, "fixture", entry, 32)
            })
        };
        assert_eq!(load("dbf", 1024).unwrap().into_inner(), b"test data");
        assert!(matches!(load("shp", 1024), Err(Error::Fetch { .. })));
        assert!(matches!(load("dbf", 4), Err(Error::Fetch { .. })));
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
}
