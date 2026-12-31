use std::{
    borrow::Cow,
    collections::{BTreeSet, HashMap},
    fs,
    io::{self, Cursor, Read, Write},
    net::{TcpStream, ToSocketAddrs},
    path::Path,
    sync::Arc,
    time::Duration,
};

use rayon::prelude::*;
use rustc_hash::FxHashMap;
use serde::Deserialize;
use shapefile::Polyline;

use self::{
    shapes::Shapes,
    table::{Column, Table},
};
use super::{boundary::envelope_from_rect, containment::along};
use crate::{
    builder::progress::Progress,
    error::{Error, IoPathExt, Result},
    memory::{MemoryBudget, Reservation},
    pack::{
        self,
        lookup_tables::CancelCheck,
        spatial_index,
        tiger::{self, Range},
    },
    record::Layer,
    search::road,
    util::ordered::{Limits, map_admitted},
};

mod shapes;
mod table;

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
            let bytes = read_up_to(file, max_bytes).at("failed to read", &cached)?;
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
    let bytes = fs::File::open(&cached)
        .and_then(|file| read_up_to(file, max_bytes))
        .at("failed to read", &cached)?;
    read(&bytes)
}

fn read_up_to(file: fs::File, max_bytes: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(file.metadata()?.len().min(max_bytes) as usize);
    file.take(max_bytes + 1).read_to_end(&mut bytes)?;
    Ok(bytes)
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
    let counties = supported_counties(cache, &|| progress.check(), |code, shape| {
        let bounds = shape.bbox();
        let overlaps = |[west, south, east, north]: &[f64; 4]| {
            bounds.min.x <= *east
                && bounds.max.x >= *west
                && bounds.min.y <= *north
                && bounds.max.y >= *south
        };
        let wanted = extracts.is_none_or(|extracts| extracts.iter().any(overlaps));
        Ok(wanted.then_some(code))
    })?
    .into_iter()
    .collect::<BTreeSet<_>>();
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

const EXPANDED_COPIES_HELD: u64 = 2;
const RUNS_ALONE: usize = usize::MAX;
const BLOCKS_PER_TASK: usize = 64;
const MAX_BLOCK_ARCHIVE_BYTES: u64 = 512 << 20;

pub(super) struct Gate<'a> {
    memory: &'a Arc<MemoryBudget>,
}

struct Job<T> {
    input: T,
    bytes: usize,
}

impl<'a> Gate<'a> {
    pub(super) fn new(memory: &'a Arc<MemoryBudget>) -> Self {
        Self { memory }
    }

    fn run<T: Send, R: Send>(
        &self,
        jobs: impl Iterator<Item = Job<T>>,
        work: impl Fn(T) -> Result<R> + Sync,
        mut consume: impl FnMut(R),
    ) -> Result<()> {
        map_admitted(
            Limits {
                running: rayon::current_num_threads(),
                waiting: usize::MAX,
            },
            jobs,
            |job, alone| {
                let mut reserved = Reservation::empty(self.memory);
                if !reserved.try_grow(job.bytes) {
                    if !alone {
                        return None;
                    }
                    reserved.force_grow(job.bytes.min(self.memory.limit()));
                }
                Some(reserved)
            },
            |job| work(job.input),
            |result| {
                consume(result);
                Ok(())
            },
        )
    }
}

fn archive_memory(cache: &Path, name: &str) -> usize {
    let held = || {
        let file = fs::File::open(cache.join("tiger").join(format!("{name}.zip"))).ok()?;
        let zipped = file.metadata().ok()?.len();
        let mut archive = zip::ZipArchive::new(file).ok()?;
        let shapes = archive.by_name(&format!("{name}.shp")).ok()?.size();
        let table = archive.by_name(&format!("{name}.dbf")).ok()?.size();
        let expanded = shapes.checked_add(table)?;
        let held = expanded
            .checked_mul(EXPANDED_COPIES_HELD)?
            .checked_add(zipped)?;
        usize::try_from(held).ok()
    };
    held().unwrap_or(RUNS_ALONE)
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
        archive_memory(cache, &self.name)
    }
}

fn supported_counties<T: Send>(
    cache: &Path,
    check_cancelled: CancelCheck<'_>,
    keep: impl Fn(String, shapefile::Polygon) -> Result<Option<T>> + Sync,
) -> Result<Vec<T>> {
    let supported: BTreeSet<_> = Gazetteer::load(cache)?
        .counties
        .into_iter()
        .map(|county| county.code)
        .collect();
    let ShapeFile { shapes, table } = county_shapes(cache, COUNTIES_NAME, COUNTIES_PATH)?;
    let geoid = table.column("GEOID")?;
    shapes.map_rows(table.rows(), check_cancelled, |row, shape, out| {
        let code = table.text(row, geoid);
        if code.len() != 5 || !code.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(bad(COUNTIES_NAME, "invalid county GEOID"));
        }
        if supported.contains(&*code) {
            out.extend(keep(code.into_owned(), shape)?);
        }
        Ok(())
    })
}

fn counties_reached(
    spatial: &spatial_index::Reader,
    cache: &Path,
    check_cancelled: CancelCheck<'_>,
) -> Result<BTreeSet<String>> {
    let outlines = supported_counties(cache, check_cancelled, |code, shape| {
        let outline =
            geo::MultiPolygon::try_from(shape).map_err(|error| bad(COUNTIES_NAME, error))?;
        Ok(Some((code, outline)))
    })?;
    outlines
        .into_par_iter()
        .with_max_len(1)
        .filter_map(|(code, outline)| {
            let reached = || {
                check_cancelled()?;
                for polygon in &outline.0 {
                    if spatial.has_street_or_address(polygon)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            };
            match reached() {
                Ok(reached) => reached.then_some(Ok(code)),
                Err(error) => Some(Err(error)),
            }
        })
        .collect()
}

#[derive(Default)]
pub(super) struct Census {
    pub(super) sections: Vec<pack::NewSection>,
    pub(super) datasets: Vec<&'static str>,
}

type Codes = Vec<(pack::RowIndex, u64)>;

enum CensusJob {
    Blocks(BlockArchive),
    County(RangeArchives),
}

enum CensusFound {
    Blocks(Codes),
    County(CountyRanges),
}

struct CountedCodes {
    codes: Codes,
    memory: Reservation,
}

impl CountedCodes {
    fn new(memory: &Arc<MemoryBudget>) -> Self {
        Self {
            codes: Vec::new(),
            memory: Reservation::empty(memory),
        }
    }

    fn append(&mut self, mut found: Codes) {
        let held = self.codes.capacity();
        self.codes.append(&mut found);
        self.memory
            .force_grow((self.codes.capacity() - held) * std::mem::size_of::<(u64, u64)>());
    }
}

impl Census {
    pub(super) fn read(
        path: &Path,
        cache: &Path,
        memory: &Arc<MemoryBudget>,
        check_cancelled: CancelCheck<'_>,
    ) -> Result<Self> {
        let pack = pack::Reader::open(path)?;
        let spatial = spatial_index::Reader::open(pack.container(), pack.records().clone())?;
        let counties = counties_reached(&spatial, cache, check_cancelled)?;
        let source = Source {
            pack: &pack,
            spatial: &spatial,
            cache,
            check_cancelled,
        };
        Self::of(&source, memory, &counties)
    }

    fn of(
        source: &Source<'_>,
        memory: &Arc<MemoryBudget>,
        counties: &BTreeSet<String>,
    ) -> Result<Self> {
        let cache = source.cache;
        let gate = Gate::new(memory);
        let states: BTreeSet<_> = counties.iter().map(|county| &county[..2]).collect();
        let mut blocks = CountedCodes::new(memory);
        let mut county = CountyRanges::default();
        let current = states
            .iter()
            .map(|state| CensusJob::Blocks(BlockArchive::of(state, false)));
        let ranges = counties
            .iter()
            .map(|county| CensusJob::County(RangeArchives::of(county)));
        gate.run(
            current.chain(ranges).map(|input| Job {
                bytes: input.memory(cache),
                input,
            }),
            |job| match job {
                CensusJob::Blocks(archive) => {
                    source.state_blocks(&archive).map(CensusFound::Blocks)
                }
                CensusJob::County(archives) => {
                    source.county_ranges(archives).map(CensusFound::County)
                }
            },
            |found| match found {
                CensusFound::Blocks(codes) => blocks.append(codes),
                CensusFound::County(found) => county.append(found),
            },
        )?;
        let mut historical = CountedCodes::new(memory);
        let (sections, read) = rayon::join(
            || Self::sections(source.pack, county, blocks),
            || {
                gate.run(
                    states.iter().map(|state| {
                        let input = BlockArchive::of(state, true);
                        Job {
                            bytes: input.memory(cache),
                            input,
                        }
                    }),
                    |archive| source.state_blocks(&archive),
                    |codes| historical.append(codes),
                )
            },
        );
        read?;
        let mut census = sections?;
        let zips = census.sections.pop();
        census.add(
            tiger::HISTORICAL_SECTION,
            tiger::encode_blocks(historical.codes),
            Some("tiger:2010:tabblock10"),
        );
        census.sections.extend(zips);
        census.sections.retain(|section| !section.is_empty());
        Ok(census)
    }

    fn add(&mut self, name: &'static str, bytes: Vec<u8>, dataset: Option<&'static str>) {
        self.datasets.extend(dataset.filter(|_| !bytes.is_empty()));
        self.sections.push(pack::NewSection {
            name: name.into(),
            version: tiger::VERSION,
            content: pack::Content::Bytes(bytes),
        });
    }

    fn sections(pack: &pack::Reader, county: CountyRanges, blocks: CountedCodes) -> Result<Self> {
        let CountyRanges {
            ranges,
            block_sides,
            zip_sides,
            block_zips,
        } = county;
        let zips = lent_postcodes(pack, &blocks.codes, block_zips)?;
        let mut census = Self::default();
        census.add(tiger::SECTION, tiger::encode(ranges), Some(tiger::DATASET));
        census.add(
            tiger::SIDE_BLOCKS_SECTION,
            tiger::encode_unambiguous(block_sides),
            Some("tiger:2026:faces"),
        );
        census.add(
            tiger::SIDE_ZIPS_SECTION,
            tiger::encode_unambiguous(zip_sides),
            None,
        );
        let CountedCodes { codes, memory } = blocks;
        census.add(
            tiger::BLOCKS_SECTION,
            tiger::encode_blocks(codes),
            Some(tiger::BLOCKS_DATASET),
        );
        drop(memory);
        census.add(tiger::ZCTA_SECTION, tiger::encode_unambiguous(zips), None);
        Ok(census)
    }
}

fn lent_postcodes(pack: &pack::Reader, blocks: &Codes, block_zips: Codes) -> Result<Codes> {
    let mut zips = FxHashMap::<u64, Option<u64>>::default();
    zips.reserve(block_zips.len());
    for (block, zip) in block_zips {
        zips.entry(block)
            .and_modify(|held| *held = held.filter(|held| *held == zip))
            .or_insert(Some(zip));
    }
    blocks
        .par_iter()
        .filter_map(|(row, block)| Some((*row, zips.get(block).copied().flatten()?)))
        .filter_map(|(row, zip)| match pack.records().has_postcode(row) {
            Ok(stated) => (!stated).then_some(Ok((row, zip))),
            Err(error) => Some(Err(error)),
        })
        .collect()
}

impl CensusJob {
    fn memory(&self, cache: &Path) -> usize {
        match self {
            Self::Blocks(archive) => archive.memory(cache),
            Self::County(RangeArchives { features, faces }) => {
                features.memory(cache).saturating_add(faces.memory(cache))
            }
        }
    }
}

struct RangeArchives {
    features: CountyArchive,
    faces: CountyArchive,
}

impl RangeArchives {
    fn of(county: &str) -> Self {
        Self {
            features: CountyArchive::of(county, CountyLayer::AddressFeatures),
            faces: CountyArchive::of(county, CountyLayer::Faces),
        }
    }
}

#[derive(Default)]
struct CountyRanges {
    ranges: Vec<Range>,
    block_sides: Vec<(u64, u64)>,
    zip_sides: Vec<(u64, u64)>,
    block_zips: Vec<(u64, u64)>,
}

impl CountyRanges {
    fn append(&mut self, mut other: Self) {
        self.ranges.append(&mut other.ranges);
        self.block_sides.append(&mut other.block_sides);
        self.zip_sides.append(&mut other.zip_sides);
        self.block_zips.append(&mut other.block_zips);
    }
}

struct Source<'a> {
    pack: &'a pack::Reader,
    spatial: &'a spatial_index::Reader,
    cache: &'a Path,
    check_cancelled: CancelCheck<'a>,
}

impl Source<'_> {
    fn county_ranges(&self, archives: RangeArchives) -> Result<CountyRanges> {
        let RangeArchives { features, faces } = archives;
        let CountyArchive { name, path } = features;
        let (matched, faces) = rayon::join(
            || {
                let ShapeFile { shapes, table } = county_shapes(self.cache, &name, &path)?;
                let columns = RangeColumns::of(&table)?;
                shapes.map_rows(table.rows(), self.check_cancelled, |row, shape, out| {
                    let feature = columns.read(&table, row);
                    match_ranges(self.pack, self.spatial, &shape, &feature, out)
                })
            },
            || county_faces(self.cache, &faces),
        );
        let (matched, faces) = (matched?, faces?);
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
        output.block_zips.extend(
            faces
                .values()
                .filter_map(|face| Some((face.block, face.zip?))),
        );
        output.block_zips.sort_unstable();
        output.block_zips.dedup();
        Ok(output)
    }

    fn state_blocks(&self, archive: &BlockArchive) -> Result<Codes> {
        (self.check_cancelled)()?;
        self.address_codes(archive.areas(self.cache, self.check_cancelled)?)
    }

    fn address_codes(&self, areas: Vec<CensusArea>) -> Result<Codes> {
        let tree = rstar::RTree::bulk_load(areas);
        if tree.size() == 0 {
            return Ok(Vec::new());
        }
        let extent = tree.root().envelope();
        let (min, max) = (extent.lower(), extent.upper());
        let reached = self
            .spatial
            .address_blocks_in_box([min[0], min[1], max[0], max[1]])?;
        let parts = reached
            .blocks
            .par_chunks(BLOCKS_PER_TASK)
            .map(|blocks| {
                (self.check_cancelled)()?;
                let mut codes = Vec::new();
                for block in blocks {
                    reached.visit_addresses(*block, |id, point| {
                        codes.extend(unique_area(&tree, point).map(|code| (id, code)));
                    })?;
                }
                Ok(codes)
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(parts.into_iter().flatten().collect())
    }
}

struct RangeColumns {
    line: Column,
    name: Column,
    sides: [SideColumns; 2],
}

struct SideColumns {
    side: u8,
    face: Column,
    from: Column,
    to: Column,
    parity: Column,
    zip: Column,
    offset: Column,
}

struct AddressFeature<'a> {
    line: Option<u32>,
    name: Cow<'a, str>,
    sides: [Option<FeatureSide>; 2],
    faces: [Option<u64>; 2],
}

struct FeatureSide {
    side: u8,
    from: u32,
    to: u32,
    step: u8,
    zip: Option<u32>,
}

impl RangeColumns {
    fn of(table: &Table) -> Result<Self> {
        let side = |side, face, from, to, parity, zip, offset| {
            Ok::<_, Error>(SideColumns {
                side,
                face: table.column(face)?,
                from: table.column(from)?,
                to: table.column(to)?,
                parity: table.column(parity)?,
                zip: table.column(zip)?,
                offset: table.column(offset)?,
            })
        };
        Ok(Self {
            line: table.column("TLID")?,
            name: table.column("FULLNAME")?,
            sides: [
                side(
                    b'L', "TFIDL", "LFROMHN", "LTOHN", "PARITYL", "ZIPL", "OFFSETL",
                )?,
                side(
                    b'R', "TFIDR", "RFROMHN", "RTOHN", "PARITYR", "ZIPR", "OFFSETR",
                )?,
            ],
        })
    }

    fn read<'a>(&self, table: &'a Table, row: usize) -> AddressFeature<'a> {
        let [left, right] = &self.sides;
        AddressFeature {
            line: table
                .number(row, self.line)
                .and_then(|line| u32::try_from(line).ok()),
            name: table.text(row, self.name),
            sides: [left, right].map(|side| side.read(table, row)),
            faces: [left, right].map(|side| table.number(row, side.face).filter(|face| *face > 0)),
        }
    }
}

impl SideColumns {
    fn read(&self, table: &Table, row: usize) -> Option<FeatureSide> {
        let text = |column| table.text(row, column);
        if text(self.offset) == "Y" {
            return None;
        }
        let from = text(self.from).parse::<u32>().ok()?;
        let to = text(self.to).parse::<u32>().ok()?;
        let step = match &*text(self.parity) {
            "E" if from % 2 == 0 && to % 2 == 0 => 2,
            "O" if from % 2 == 1 && to % 2 == 1 => 2,
            "B" => 1,
            _ => return None,
        };
        let zip = text(self.zip);
        let zip = (zip.len() == 5 && zip.bytes().all(|b| b.is_ascii_digit()))
            .then(|| zip.parse().ok())
            .flatten();
        Some(FeatureSide {
            side: self.side,
            from,
            to,
            step,
            zip,
        })
    }
}

fn match_ranges(
    pack: &pack::Reader,
    spatial: &spatial_index::Reader,
    shape: &Polyline,
    feature: &AddressFeature<'_>,
    out: &mut Vec<(Range, [Option<u64>; 2])>,
) -> Result<()> {
    let AddressFeature {
        line: Some(line),
        name,
        sides,
        faces,
    } = feature
    else {
        return Ok(());
    };
    if name.is_empty() || sides.iter().all(Option::is_none) {
        return Ok(());
    }
    let [part] = shape.parts().as_slice() else {
        return Ok(());
    };
    let points: Vec<_> = part.iter().map(|point| [point.x, point.y]).collect();
    let [first, .., last] = points.as_slice() else {
        return Ok(());
    };
    let length = points
        .windows(2)
        .map(|pair| road::planar_m(pair[0], pair[1]))
        .sum::<f64>();
    if length < 5.0 {
        return Ok(());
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
        return Ok(());
    };
    if matches.get(1).is_some_and(|next| next.0 - gap < 12.0) {
        return Ok(());
    }
    out.extend(sides.iter().flatten().map(|side| {
        (
            Range {
                street,
                from: side.from,
                to: side.to,
                start,
                end,
                zip: side.zip,
                line: *line,
                step: side.step,
                side: side.side,
            },
            *faces,
        )
    }));
    Ok(())
}

fn bad(name: &str, error: impl std::fmt::Display) -> Error {
    Error::BadInput(format!("TIGER {name}: {error}"))
}

fn county_shapes(cache: &Path, name: &str, path: &str) -> Result<ShapeFile> {
    cached_archive(cache, name, path, MAX_COUNTY_ARCHIVE_BYTES, |bytes| {
        ShapeFile::open(bytes, name, MAX_COUNTY_ENTRY_BYTES, MAX_COUNTY_ENTRY_BYTES)
    })
}

fn zip_archive<'a>(bytes: &'a [u8], name: &str) -> Result<zip::ZipArchive<Cursor<&'a [u8]>>> {
    zip::ZipArchive::new(Cursor::new(bytes)).map_err(|error| bad(name, error))
}

struct ShapeFile {
    shapes: Shapes,
    table: Table,
}

impl ShapeFile {
    fn open(bytes: &[u8], name: &str, shape_limit: u64, dbf_limit: u64) -> Result<Self> {
        let entry = |extension, limit| {
            let mut archive = zip_archive(bytes, name)?;
            zip_entry(&mut archive, name, extension, limit)
        };
        let (shapes, table) = rayon::join(|| entry("shp", shape_limit), || entry("dbf", dbf_limit));
        Ok(Self {
            shapes: Shapes::open(shapes?).map_err(|error| bad(name, error))?,
            table: Table::open(table?)?,
        })
    }
}

fn zip_entry<R: Read + io::Seek>(
    archive: &mut zip::ZipArchive<R>,
    name: &str,
    extension: &str,
    limit: u64,
) -> Result<Vec<u8>> {
    let file = archive
        .by_name(&format!("{name}.{extension}"))
        .map_err(|error| bad(name, error))?;
    if !file.is_file() {
        return Err(bad(name, format_args!("{extension} entry is not a file")));
    }
    if file.size() > limit {
        return Err(bad(name, "entry exceeds maximum size"));
    }
    let mut bytes = Vec::with_capacity(file.size() as usize);
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(bad(name, "entry exceeds maximum size"));
    }
    Ok(bytes)
}

struct CensusArea {
    code: u64,
    outline: geo::MultiPolygon<f64>,
    bounds: rstar::AABB<[f64; 2]>,
}

impl CensusArea {
    fn of(name: &str, code: u64, shape: shapefile::Polygon) -> Result<Option<Self>> {
        use geo::BoundingRect;

        let outline = geo::MultiPolygon::try_from(shape).map_err(|error| bad(name, error))?;
        Ok(outline.bounding_rect().map(|bounds| Self {
            code,
            bounds: envelope_from_rect(bounds),
            outline,
        }))
    }
}

impl rstar::RTreeObject for CensusArea {
    type Envelope = rstar::AABB<[f64; 2]>;

    fn envelope(&self) -> Self::Envelope {
        self.bounds
    }
}

fn unique_area(tree: &rstar::RTree<CensusArea>, point: [f64; 2]) -> Option<u64> {
    use geo::Contains;
    let target = geo::Point::new(point[0], point[1]);
    let mut codes = tree
        .locate_in_envelope_intersecting(rstar::AABB::from_point(point))
        .filter(|area| area.outline.contains(&target))
        .map(|area| area.code);
    let code = codes.next()?;
    codes.all(|other| other == code).then_some(code)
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

    fn memory(&self, cache: &Path) -> usize {
        archive_memory(cache, &self.name)
    }

    fn areas(&self, cache: &Path, check_cancelled: CancelCheck<'_>) -> Result<Vec<CensusArea>> {
        let Self { name, field, .. } = self;
        let ShapeFile { shapes, table } = cached_archive(
            cache,
            name,
            &self.path(),
            MAX_BLOCK_ARCHIVE_BYTES,
            |bytes| ShapeFile::open(bytes, name, 2 << 30, 512 << 20),
        )?;
        let geoid = table.column(field)?;
        shapes.map_rows(table.rows(), check_cancelled, |row, shape, out| {
            let code = table.text(row, geoid);
            if code.len() != 15 {
                return Err(bad(name, format_args!("block has no {field}")));
            }
            let code = code.parse::<u64>().map_err(|error| bad(name, error))?;
            out.extend(CensusArea::of(name, code, shape)?);
            Ok(())
        })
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

struct Face {
    block: u64,
    zip: Option<u64>,
}

fn county_faces(cache: &Path, faces: &CountyArchive) -> Result<FxHashMap<u64, Face>> {
    let CountyArchive { name, path } = faces;
    let table = cached_archive(cache, name, path, MAX_COUNTY_ARCHIVE_BYTES, |bytes| {
        let mut archive = zip_archive(bytes, name)?;
        Table::open(zip_entry(
            &mut archive,
            name,
            "dbf",
            MAX_COUNTY_ENTRY_BYTES,
        )?)
    })?;
    let id = table.column("TFID")?;
    let block = [
        (table.column("STATEFP20")?, 100),
        (table.column("COUNTYFP20")?, 1000),
        (table.column("TRACTCE20")?, 1_000_000),
        (table.column("BLOCKCE20")?, 10_000),
    ];
    let zip = table.column("ZCTA5CE20")?;
    let mut faces = FxHashMap::default();
    for row in 0..table.rows() {
        let block = block.iter().try_fold(0, |code, &(column, scale)| {
            let value = table.number(row, column).filter(|value| *value < scale)?;
            Some(code * scale + value)
        });
        let id = table.number(row, id).filter(|id| *id > 0);
        if let (Some(id), Some(block)) = (id, block.filter(|block| *block > 0)) {
            let zip = table.text(row, zip);
            let zip = (zip.len() == 5).then(|| zip.parse().ok()).flatten();
            faces.insert(id, Face { block, zip });
        }
    }
    Ok(faces)
}

#[cfg(test)]
mod tests {
    use std::{
        io::Write,
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };

    use shapefile::dbase;

    use super::*;
    use crate::{
        builder::progress::TerminalObserver,
        geo::point_geometry,
        pack::fixture::PackFixture,
        record::{
            AddressComponents, AddressRecord, LocationPrecision, ObjectType, SourceProvenance,
        },
        test_support::TempDir,
        util::random::SplitMix64,
    };

    #[test]
    fn archive_jobs_share_the_build_budget_and_finish_in_input_order() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .expect("workers");
        let memory = MemoryBudget::new(100);
        let _held = Reservation::forced(&memory, 20);
        let retained = memory.used();
        let gate = Gate::new(&memory);
        let jobs = [("06", 40), ("10", 40), ("11", 70), ("42", 120), ("48", 20)];
        let mut output = Vec::new();
        let running = AtomicUsize::new(0);
        pool.install(|| {
            gate.run(
                jobs.into_iter().map(|(input, bytes)| Job { input, bytes }),
                |state| {
                    let before = running.fetch_add(1, Ordering::SeqCst);
                    let used = memory.used();
                    std::thread::sleep(Duration::from_millis(5));
                    let beside = running.fetch_sub(1, Ordering::SeqCst).max(before + 1) - 1;
                    Ok((state, used, beside))
                },
                |result| output.push(result),
            )
            .expect("ordered jobs");
        });
        let states = output.iter().map(|(state, ..)| *state);
        assert_eq!(states.collect::<Vec<_>>(), jobs.map(|(state, _)| state));
        for ((state, used, beside), (_, weight)) in output.into_iter().zip(jobs) {
            if weight > memory.limit() - retained {
                assert_eq!(beside, 0, "{state} runs alone");
                assert_eq!(used, retained + memory.limit(), "{state} books the budget");
            } else {
                assert!(
                    (retained + weight..=memory.limit()).contains(&used),
                    "{state} fits beside existing reservations and other admitted archives"
                );
            }
        }
        assert_eq!(memory.used(), retained);
    }

    fn run_on_one_worker(work: impl Fn(u32) -> Result<u32> + Send + Sync) -> Vec<u32> {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .expect("worker");
        let memory = MemoryBudget::new(100);
        let mut output = Vec::new();
        pool.install(|| {
            Gate::new(&memory)
                .run(
                    (0..9).map(|input| Job { input, bytes: 10 }),
                    work,
                    |result| output.push(result),
                )
                .expect("jobs");
        });
        assert_eq!(memory.used(), 0);
        output
    }

    #[test]
    fn archive_jobs_finish_when_the_only_worker_also_waits_for_them() {
        assert_eq!(run_on_one_worker(Ok), (0..9).collect::<Vec<_>>());
    }

    #[test]
    #[should_panic(expected = "a broken archive")]
    fn a_panic_in_an_archive_job_reaches_the_build() {
        run_on_one_worker(|input| {
            assert!(input != 3, "a broken archive");
            Ok(input)
        });
    }

    #[test]
    fn archive_jobs_report_the_first_input_error() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .expect("workers");
        let memory = MemoryBudget::new(100);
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

    const WIDTH: u8 = 15;

    fn area([west, east]: [f64; 2]) -> shapefile::Polygon {
        shapefile::Polygon::new(shapefile::PolygonRing::Outer(vec![
            shapefile::Point::new(west, 0.0),
            shapefile::Point::new(west, 1.0),
            shapefile::Point::new(east, 1.0),
            shapefile::Point::new(east, 0.0),
        ]))
    }

    fn street([west, east]: [f64; 2]) -> shapefile::Polyline {
        shapefile::Polyline::new(vec![
            shapefile::Point::new(west, 0.5),
            shapefile::Point::new(east, 0.5),
        ])
    }

    fn write_archive<S: shapefile::record::EsriShape>(
        cache: &Path,
        name: &str,
        columns: &[&str],
        rows: &[([f64; 2], &[&str])],
        shape: impl Fn([f64; 2]) -> S,
    ) {
        let mut shapes = Cursor::new(Vec::new());
        let mut attributes = Cursor::new(Vec::new());
        {
            let geometry = shapefile::ShapeWriter::new(&mut shapes);
            let fields = columns
                .iter()
                .fold(dbase::TableWriterBuilder::new(), |fields, column| {
                    fields.add_character_field((*column).try_into().expect("column"), WIDTH)
                })
                .build_with_dest(&mut attributes);
            let mut writer = shapefile::Writer::new(geometry, fields);
            for (extent, values) in rows {
                let mut row = dbase::Record::default();
                for (column, value) in columns.iter().zip(*values) {
                    let value = dbase::FieldValue::Character(Some((*value).to_string()));
                    row.insert((*column).to_string(), value);
                }
                writer
                    .write_shape_and_record(&shape(*extent), &row)
                    .expect("shape");
            }
        }
        let path = cache.join("tiger").join(format!("{name}.zip"));
        let mut zip = zip::ZipWriter::new(fs::File::create(path).expect("cache archive"));
        for (extension, bytes) in [
            ("shp", shapes.into_inner()),
            ("dbf", attributes.into_inner()),
        ] {
            zip.start_file(
                format!("{name}.{extension}"),
                zip::write::SimpleFileOptions::default(),
            )
            .expect("archive entry");
            zip.write_all(&bytes).expect("archive entry bytes");
        }
        zip.finish().expect("archive");
    }

    fn write_blocks(cache: &Path, archive: &BlockArchive, blocks: &[([f64; 2], &str)]) {
        let rows = blocks
            .iter()
            .map(|(extent, code)| (*extent, std::slice::from_ref(code)))
            .collect::<Vec<_>>();
        write_archive(cache, &archive.name, &[archive.field], &rows, area);
    }

    fn block_with(points: usize, random: &mut SplitMix64) -> shapefile::Polygon {
        let ring = (0..points)
            .map(|at| {
                let turn = std::f64::consts::TAU * at as f64 / points as f64;
                let reach = 1.0 + (random.next() >> 11) as f64 / (1u64 << 53) as f64;
                shapefile::Point::new(-reach * turn.cos(), reach * turn.sin())
            })
            .collect();
        shapefile::Polygon::new(shapefile::PolygonRing::Outer(ring))
    }

    fn heap_bytes(areas: &[CensusArea]) -> usize {
        let rings = |polygon: &geo::Polygon<f64>| {
            std::iter::once(polygon.exterior())
                .chain(polygon.interiors())
                .map(|ring| std::mem::size_of_val(ring.0.as_slice()))
                .sum::<usize>()
        };
        std::mem::size_of_val(areas)
            + areas
                .iter()
                .map(|area| {
                    std::mem::size_of_val(area.outline.0.as_slice())
                        + area.outline.iter().map(rings).sum::<usize>()
                })
                .sum::<usize>()
    }

    #[test]
    fn a_block_archive_books_the_memory_it_holds_and_less_than_twice_that() {
        let dir = TempDir::new("tiger-booking");
        fs::create_dir_all(dir.join("tiger")).expect("cache");
        let mut random = SplitMix64(7);
        for blocks in [1, 9, 80, 700] {
            for most_points in [12, 72, 400] {
                let archive = BlockArchive::of("51", false);
                let codes = (0..blocks)
                    .map(|block| format!("51{block:013}"))
                    .collect::<Vec<_>>();
                let values = codes.iter().map(|code| [code.as_str()]).collect::<Vec<_>>();
                let rows = values
                    .iter()
                    .map(|value| ([0.0, 0.0], value.as_slice()))
                    .collect::<Vec<_>>();
                let shapes = std::cell::RefCell::new(&mut random);
                write_archive(&dir, &archive.name, &[archive.field], &rows, |_| {
                    let random = &mut **shapes.borrow_mut();
                    let points = 8 + random.below(most_points - 7);
                    block_with(points, random)
                });
                let path = dir.join("tiger").join(format!("{}.zip", archive.name));
                let zipped = fs::read(path).expect("archive");
                let expanded = ["shp", "dbf"]
                    .map(|extension| {
                        zip_entry(
                            &mut zip_archive(&zipped, &archive.name).expect("archive"),
                            &archive.name,
                            extension,
                            MAX_BLOCK_ARCHIVE_BYTES,
                        )
                        .expect("entry")
                        .len()
                    })
                    .iter()
                    .sum::<usize>();
                let areas = archive.areas(&dir, &|| Ok(())).expect("areas");
                assert_eq!(areas.len(), blocks);
                let held = expanded + zipped.len().max(heap_bytes(&areas));
                let booked = archive.memory(&dir);
                assert!(
                    (held..2 * held).contains(&booked),
                    "{blocks} blocks of up to {most_points} points hold {held} bytes, booked {booked}"
                );
            }
        }
    }

    #[test]
    fn an_archive_of_unknown_size_runs_alone() {
        let dir = TempDir::new("tiger-unknown");
        fs::create_dir_all(dir.join("tiger")).expect("cache");
        let archive = BlockArchive::of("51", false);
        assert_eq!(archive.memory(&dir), RUNS_ALONE);
        fs::write(
            dir.join("tiger").join(format!("{}.zip", archive.name)),
            b"not a zip archive",
        )
        .expect("damaged archive");
        assert_eq!(archive.memory(&dir), RUNS_ALONE);
        let memory = MemoryBudget::new(1 << 40);
        assert!(!Reservation::empty(&memory).try_grow(RUNS_ALONE));
    }

    fn write_county(cache: &Path, code: &str, faces: &[[&str; 6]]) {
        let RangeArchives {
            features,
            faces: archive,
        } = RangeArchives::of(code);
        write_archive(
            cache,
            &features.name,
            &[
                "TLID", "FULLNAME", "TFIDL", "LFROMHN", "LTOHN", "PARITYL", "ZIPL", "OFFSETL",
                "TFIDR", "RFROMHN", "RTOHN", "PARITYR", "ZIPR", "OFFSETR",
            ],
            &[([50.0, 51.0], &[""; 14])],
            street,
        );
        let rows = faces
            .iter()
            .map(|face| ([50.0, 51.0], face.as_slice()))
            .collect::<Vec<_>>();
        write_archive(
            cache,
            &archive.name,
            &[
                "TFID",
                "STATEFP20",
                "COUNTYFP20",
                "TRACTCE20",
                "BLOCKCE20",
                "ZCTA5CE20",
            ],
            &rows,
            area,
        );
    }

    fn read_census(sealed: &mut pack::SealedPack, cache: &Path, counties: &[&str]) -> Census {
        let memory = MemoryBudget::new(256 << 20);
        let pack = pack::Reader::open(sealed.path()).expect("sealed Pack");
        let spatial = spatial_index::Reader::open(pack.container(), pack.records().clone())
            .expect("spatial index");
        let source = Source {
            pack: &pack,
            spatial: &spatial,
            cache,
            check_cancelled: &|| Ok(()),
        };
        let counties = counties.iter().map(|county| (*county).to_string());
        let census = Census::of(&source, &memory, &counties.collect()).expect("Census sections");
        assert_eq!(memory.used(), 0);
        census
    }

    fn address_at(id: i64, lon: f64) -> AddressRecord {
        AddressRecord {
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
        }
    }

    #[test]
    fn an_address_without_a_postcode_takes_the_one_zip_code_area_it_is_in() {
        let dir = TempDir::new("tiger-zcta");
        fs::create_dir(dir.join("tiger")).expect("cache");
        let mut pack = PackFixture::create(dir.join("pack")).expect("pack");
        let stated = AddressRecord {
            address: AddressComponents {
                postcode: Some("20001".into()),
                ..address_at(1, 0.4).address
            },
            ..address_at(1, 0.4)
        };
        let lent = AddressRecord {
            street_postcodes: vec!["20001".into()],
            ..address_at(3, 0.5)
        };
        let split_street = AddressRecord {
            street_postcodes: vec!["20001".into(), "20002".into()],
            ..address_at(5, 0.6)
        };
        let addresses = [
            stated,
            lent,
            split_street,
            address_at(7, 0.7),
            address_at(9, 1.5),
            address_at(11, 2.5),
            address_at(13, 9.0),
        ];
        let rows = addresses.map(|address| pack.add(&address.into(), None).expect("address"));
        let (mut sealed, _) = pack.seal().expect("seal");
        let blocks = [
            ([0.0, 0.45], "110010000000001"),
            ([0.45, 1.0], "110010000000002"),
            ([1.0, 2.0], "110010000000003"),
            ([2.0, 3.0], "110010000000004"),
            ([3.0, 4.0], "110010000000005"),
        ];
        write_blocks(&dir, &BlockArchive::of("11", false), &blocks);
        write_blocks(&dir, &BlockArchive::of("11", true), &[]);
        let face = |id, block, zip| [id, "11", "001", "000000", block, zip];
        write_county(
            &dir,
            "11001",
            &[
                face("1", "0001", "20001"),
                face("2", "0002", "20001"),
                face("3", "0002", "20001"),
                face("4", "0003", "20001"),
                face("5", "0003", "20002"),
                face("6", "0004", "20002"),
                face("7", "0005", ""),
            ],
        );
        let census = read_census(&mut sealed, &dir, &["11001"]);
        assert_eq!(census.datasets, [tiger::BLOCKS_DATASET]);
        assert_eq!(
            census
                .sections
                .iter()
                .map(|section| section.name.as_ref())
                .collect::<Vec<_>>(),
            [tiger::BLOCKS_SECTION, tiger::ZCTA_SECTION]
        );
        sealed.add_sections(census.sections).expect("sections");
        let held = pack::Reader::open(sealed.path())
            .expect("read ZIP areas")
            .tiger_zcta;
        assert_eq!(
            rows.map(|row| held.postcode(row).expect("ZIP code")),
            [
                None,
                None,
                Some("20001".to_string()),
                Some("20001".to_string()),
                None,
                Some("20002".to_string()),
                None,
            ]
        );
    }

    #[test]
    fn block_jobs_keep_the_lowest_cross_state_code_and_drop_ambiguous_state_matches() {
        let dir = TempDir::new("tiger-blocks");
        fs::create_dir(dir.join("tiger")).expect("cache");
        let mut pack = PackFixture::create(dir.join("pack")).expect("pack");
        let rows = [(1, 0.5), (3, 1.5), (7, 3.5), (9, 4.5)].map(|(id, lon)| {
            let address = address_at(id, lon);
            pack.add(&address.into(), None).expect("address")
        });
        let (mut sealed, _) = pack.seal().expect("seal");
        write_county(&dir, "10001", &[]);
        write_county(&dir, "11001", &[]);
        for (historical, blocks, other) in [
            (
                false,
                [
                    ([0.0, 4.0], "100010000000003"),
                    ([1.0, 2.0], "100010000000004"),
                ],
                "110010000000001",
            ),
            (
                true,
                [
                    ([0.0, 4.0], "100010000000013"),
                    ([1.0, 2.0], "100010000000014"),
                ],
                "110010000000011",
            ),
        ] {
            write_blocks(&dir, &BlockArchive::of("10", historical), &blocks);
            let other = [([0.0, 2.0], other)];
            write_blocks(&dir, &BlockArchive::of("11", historical), &other);
        }
        let census = read_census(&mut sealed, &dir, &["10001", "11001"]);
        assert_eq!(
            census.datasets,
            [tiger::BLOCKS_DATASET, "tiger:2010:tabblock10"]
        );
        sealed.add_sections(census.sections).expect("sections");
        let reader = pack::Reader::open(sealed.path()).expect("read blocks");
        assert_eq!(
            rows.map(|row| reader.tiger_blocks.value(row).expect("block code")),
            [
                Some(100_010_000_000_003),
                Some(110_010_000_000_001),
                Some(100_010_000_000_003),
                None,
            ]
        );
        assert_eq!(
            rows.map(|row| reader.tiger_historical.value(row).expect("block code")),
            [
                Some(100_010_000_000_013),
                Some(110_010_000_000_011),
                Some(100_010_000_000_013),
                None,
            ]
        );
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
        assert_eq!(load("dbf", 1024).unwrap(), b"test data");
        assert!(matches!(load("shp", 1024), Err(Error::Fetch { .. })));
        assert!(matches!(load("dbf", 4), Err(Error::Fetch { .. })));
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
}
