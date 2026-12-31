use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    io::{BufWriter, Read, Write},
    path::PathBuf,
    sync::{Arc, Condvar, Mutex, MutexGuard},
    time::Duration,
};

use rayon::prelude::*;

use crate::{
    container::{Bytes, Container},
    error::{Error, IoPathExt, Result},
    extsort::{Scratch, ScratchFile, flushed},
    geo::{EARTH_RADIUS_M, fixed, haversine_m},
    memory::{MemoryBudget, Reservation, reserve},
    pack::{RowIndex, spatial_index::project_to_segment_m},
    record::{
        PlaceLayer,
        chain::{ChainArea, ChainTown, Covering, NamedTiers, TownBasis, name_chain},
    },
    search::structured::{box_rows, cell, ring},
    util::codec::{get_u64, put_u64, read_u32_le, read_u64_le},
};

pub(crate) mod block;
pub(crate) mod nesting;

use block::{AtomBlock, CACHE_SHARDS, CoordinateUse, asset_key, frame_key, geometry_bytes, shard};
use nesting::{NestingCheck, NestingReport};

pub(crate) const SECTION: &str = "areas/atoms";
pub(crate) const VERSION: u32 = 5;
pub(crate) const EMPTY: [u8; HEADER_BYTES] = ((HEADER_BYTES as u128) << 64).to_le_bytes();
pub(crate) const STAGED: &str = "reverse-atoms.stage";
pub(crate) const STAGED_LABEL: &str = "reverse-atoms";
const DIRECTORY_BYTES: usize = 48;
const AREA_BYTES: usize = 18;
const HEADER_BYTES: usize = 16;
const WRITE_BUFFER_BYTES: usize = 8 * 1024;
const VARINT_BYTES: usize = u64::BITS.div_ceil(7) as usize;
const DECODE_WAIT: Duration = Duration::from_millis(10);
const CACHE_BYTES: usize = 256 * 1024 * 1024;

impl Prepared {
    fn covering(&self, [x, y]: [i32; 2]) -> Covering {
        let chains = self.geometry.containing_chains(x, y).unwrap_or_default();
        let ids = self.geometry.area_ids_of(&chains);
        let areas = ids
            .iter()
            .filter_map(|&id| self.geometry.areas()[id as usize])
            .collect::<Vec<_>>();
        let size = |town: RowIndex| {
            let area = areas.iter().find(|area| area.key == town);
            area.map_or(f64::INFINITY, |area| area.size)
        };
        let town = chains
            .iter()
            .filter_map(|&chain| self.towns[chain as usize])
            .min_by(|(left, _), (right, _)| {
                (size(*left).total_cmp(&size(*right))).then_with(|| left.cmp(right))
            })
            .map(|(town, basis)| (ChainTown::Area(town), basis));
        Covering::of(areas, town)
    }
}

pub(crate) type Source = (u8, i64);
pub(crate) type Key = [u32; 2];
type PackedBlock = Arc<Prepared>;

pub(crate) type AtomTown = Option<(RowIndex, TownBasis)>;

struct Prepared {
    geometry: AtomBlock<Option<Area>>,
    towns: Vec<AtomTown>,
    by_chain: Vec<NamedTiers<RowIndex>>,
}

pub(crate) type Area = ChainArea<RowIndex>;

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Hit {
    pub(crate) row: Option<RowIndex>,
    pub(crate) margin_m: Option<f64>,
    pub(crate) alternatives: BTreeSet<RowIndex>,
    pub(crate) ambiguous: bool,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct AtPoint {
    pub(crate) covering: Covering,
    pub(crate) hits: [Hit; PlaceLayer::ALL.len()],
}

#[derive(Debug)]
struct FrameEntry {
    start: usize,
    end: usize,
    decoded: usize,
    mapping: usize,
    towns_end: usize,
}

pub(crate) struct AreasAndTowns<F> {
    pub(crate) areas: BTreeMap<Source, Area>,
    pub(crate) town: F,
}

pub(crate) struct Frame<'a> {
    pub(crate) key: Key,
    pub(crate) decoded: usize,
    pub(crate) bytes: &'a [u8],
}

pub(crate) struct Writer<F> {
    file: BufWriter<ScratchFile>,
    path: PathBuf,
    memory: Arc<MemoryBudget>,
    forced: bool,
    ids: Vec<Source>,
    keys: Vec<RowIndex>,
    town: F,
    position: u64,
    entries: Vec<u8>,
    directory: Reservation,
    _working: Reservation,
}

impl<F: Fn(&[RowIndex]) -> AtomTown + Sync> Writer<F> {
    pub(crate) fn create(
        scratch: &Arc<Scratch>,
        memory: &Arc<MemoryBudget>,
        forced: bool,
        AreasAndTowns { areas, town }: AreasAndTowns<F>,
    ) -> Result<Self> {
        let mut working = Reservation::empty(memory);
        reserve(
            &mut working,
            areas
                .len()
                .saturating_mul(size_of::<Source>() + size_of::<RowIndex>())
                .saturating_add(WRITE_BUFFER_BYTES),
            forced,
            "Exporting reverse atoms",
        )?;
        let stage = ScratchFile::create(scratch, STAGED_LABEL, STAGED)?;
        let path = stage.path().to_path_buf();
        let mut file = BufWriter::with_capacity(WRITE_BUFFER_BYTES, stage);
        let out = |result: std::io::Result<()>| result.at("write", &path);
        out(file.write_all(&count(areas.len())?.to_le_bytes()))?;
        out(file.write_all(&[0; HEADER_BYTES - 4]))?;
        let position = HEADER_BYTES as u64 + areas.len() as u64 * AREA_BYTES as u64;
        let mut ids = Vec::with_capacity(areas.len());
        let mut keys = Vec::with_capacity(areas.len());
        for (source, area) in areas {
            ids.push(source);
            keys.push(area.key);
            out(file.write_all(&area.key.to_le_bytes()))?;
            out(file.write_all(&area.size.to_le_bytes()))?;
            out(file.write_all(&[area.label as u8, area.admin_level.unwrap_or(0)]))?;
        }
        Ok(Self {
            file,
            path,
            memory: Arc::clone(memory),
            forced,
            ids,
            keys,
            town,
            position,
            entries: Vec::new(),
            directory: Reservation::empty(memory),
            _working: working,
        })
    }

    pub(crate) fn block(
        &mut self,
        working: &mut Reservation,
        rows: impl ExactSizeIterator<Item = Source>,
        frames: Vec<Frame<'_>>,
    ) -> Result<()> {
        let needed = self.entries.len() + frames.len() * DIRECTORY_BYTES;
        if needed > self.entries.capacity() {
            let capacity = needed.max(self.entries.capacity().saturating_mul(2));
            let mut grown = Reservation::empty(&self.memory);
            reserve(&mut grown, capacity, self.forced, "Exporting reverse atoms")?;
            self.entries
                .try_reserve_exact(capacity - self.entries.len())
                .map_err(|_| {
                    Error::OutOfResources(format!(
                        "could not allocate {capacity} bytes for the Pack atom directory"
                    ))
                })?;
            self.directory = grown;
        }
        let mapping = self.position;
        let mapping_capacity = rows.len().saturating_add(1).saturating_mul(VARINT_BYTES);
        reserve(
            working,
            mapping_capacity,
            self.forced,
            "Exporting reverse atoms",
        )?;
        let mut row_ids = Vec::with_capacity(mapping_capacity);
        put_u64(&mut row_ids, rows.len() as u64);
        let mut table = Vec::with_capacity(rows.len());
        for source in rows {
            let id = self.ids.binary_search(&source).ok();
            put_u64(&mut row_ids, id.map_or(0, |id| id as u64 + 1));
            table.push(id.map(|id| self.keys[id]));
        }
        let town = &self.town;
        let towns = frames
            .par_iter()
            .map(|frame| {
                let raw = decode_runtime_frame(frame.bytes, frame.decoded)?;
                let geometry =
                    AtomBlock::decode_geometry(&raw, table.clone(), CoordinateUse::Crossing)?;
                Ok(towns_to_bytes(&geometry, town))
            })
            .collect::<Result<Vec<_>>>()?;
        let path = &self.path;
        let out = |result: std::io::Result<()>| result.at("write", path);
        out(self.file.write_all(&row_ids))?;
        self.position += row_ids.len() as u64;
        for (frame, towns) in frames.into_iter().zip(towns) {
            for part in frame.key {
                self.entries.extend_from_slice(&part.to_le_bytes());
            }
            self.entries.extend_from_slice(&self.position.to_le_bytes());
            self.entries
                .extend_from_slice(&(frame.bytes.len() as u64).to_le_bytes());
            self.entries
                .extend_from_slice(&(frame.decoded as u64).to_le_bytes());
            self.entries.extend_from_slice(&mapping.to_le_bytes());
            self.entries
                .extend_from_slice(&(towns.len() as u64).to_le_bytes());
            out(self.file.write_all(frame.bytes))?;
            out(self.file.write_all(&towns))?;
            self.position += (frame.bytes.len() + towns.len()) as u64;
        }
        Ok(())
    }

    pub(crate) fn finish(mut self) -> Result<ScratchFile> {
        self.file.write_all(&self.entries).at("write", &self.path)?;
        let mut file = flushed(self.file)?;
        let mut header = [0; HEADER_BYTES - 4];
        header[..4].copy_from_slice(&count(self.entries.len() / DIRECTORY_BYTES)?.to_le_bytes());
        header[4..].copy_from_slice(&self.position.to_le_bytes());
        file.overwrite(4, &header)?;
        Ok(file)
    }
}

fn count(n: usize) -> Result<u32> {
    u32::try_from(n).map_err(|_| Error::Decode("too many Pack atom rows"))
}

fn towns_to_bytes(
    geometry: &AtomBlock<Option<RowIndex>>,
    town: impl Fn(&[RowIndex]) -> AtomTown,
) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(geometry.chains.len());
    for chain in &geometry.chains {
        let rows = chain.iter().map(|&area| geometry.areas()[area as usize]);
        let held = town(&rows.clone().flatten().collect::<Vec<_>>());
        let packed = held.and_then(|(town, basis)| {
            let at = rows.clone().position(|row| row == Some(town))? as u64;
            Some(1 + u64::from(basis.to_byte()) + at * u64::from(TownBasis::BYTES))
        });
        put_u64(&mut bytes, packed.unwrap_or(0));
    }
    bytes
}

fn towns_from_bytes(geometry: &AtomBlock<Option<Area>>, mut bytes: &[u8]) -> Result<Vec<AtomTown>> {
    let invalid = || Error::Decode("invalid Pack atom town");
    let towns = geometry
        .chains
        .iter()
        .map(|chain| {
            let Some(packed) = get_u64(&mut bytes)?.checked_sub(1) else {
                return Ok(None);
            };
            let [at, basis] = [
                packed / u64::from(TownBasis::BYTES),
                packed % u64::from(TownBasis::BYTES),
            ];
            let area = usize::try_from(at)
                .ok()
                .and_then(|at| geometry.areas()[*chain.get(at)? as usize])
                .ok_or_else(invalid)?;
            let basis = TownBasis::from_byte(basis as u8).ok_or_else(invalid)?;
            Ok(Some((area.key, basis)))
        })
        .collect::<Result<Vec<_>>>()?;
    if !bytes.is_empty() {
        return Err(Error::Decode("trailing Pack atom town bytes"));
    }
    Ok(towns)
}

struct CachedFrame {
    block: PackedBlock,
    bytes: usize,
    recent: bool,
}

enum CacheEntry {
    Decoding,
    Ready(CachedFrame),
}

#[derive(Default)]
struct Cache {
    entries: HashMap<Key, CacheEntry>,
    eviction: VecDeque<Key>,
    bytes: usize,
}

#[derive(Default)]
struct CacheShard {
    cache: Mutex<Cache>,
    decoded: Condvar,
}

impl CacheShard {
    fn lock(&self) -> Result<MutexGuard<'_, Cache>> {
        self.cache
            .lock()
            .map_err(|_| Error::Decode("Pack atom cache is poisoned"))
    }
}

struct InFlight<'a> {
    shard: &'a CacheShard,
    key: Key,
    published: bool,
}

impl InFlight<'_> {
    fn publish(mut self, block: &PackedBlock, bytes: usize) -> Result<()> {
        let mut cache = self.shard.lock()?;
        cache.store(self.key, block, bytes)?;
        self.published = true;
        self.shard.decoded.notify_all();
        Ok(())
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        if !self.published
            && let Ok(mut cache) = self.shard.lock()
        {
            cache.entries.remove(&self.key);
            self.shard.decoded.notify_all();
        }
    }
}

impl Cache {
    fn store(&mut self, key: Key, block: &PackedBlock, bytes: usize) -> Result<()> {
        let capacity = CACHE_BYTES / CACHE_SHARDS;
        if bytes > capacity {
            self.entries.remove(&key);
            return Ok(());
        }
        while self.bytes > capacity - bytes {
            let oldest = self
                .eviction
                .pop_front()
                .ok_or(Error::Decode("missing cached Pack atom frame"))?;
            let Some(CacheEntry::Ready(frame)) = self.entries.get_mut(&oldest) else {
                return Err(Error::Decode("missing cached Pack atom frame"));
            };
            if std::mem::take(&mut frame.recent) {
                self.eviction.push_back(oldest);
            } else {
                self.bytes -= frame.bytes;
                self.entries.remove(&oldest);
            }
        }
        self.entries.insert(
            key,
            CacheEntry::Ready(CachedFrame {
                block: Arc::clone(block),
                bytes,
                recent: false,
            }),
        );
        self.eviction.push_back(key);
        self.bytes += bytes;
        Ok(())
    }
}

pub(crate) struct Reader {
    bytes: Bytes,
    mappings: Vec<Vec<Option<Area>>>,
    frames: BTreeMap<Key, FrameEntry>,
    cache: [CacheShard; CACHE_SHARDS],
}

impl std::fmt::Debug for Reader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AtomReader")
            .field("blocks", &self.frames.len())
            .finish()
    }
}

fn u32_at(bytes: &[u8], offset: usize) -> Result<u32> {
    read_u32_le(bytes, offset).ok_or(Error::Decode("truncated Pack atom section"))
}

fn u64_at(bytes: &[u8], offset: usize) -> Result<u64> {
    read_u64_le(bytes, offset).ok_or(Error::Decode("truncated Pack atom section"))
}

fn size_at(bytes: &[u8], offset: usize) -> Result<usize> {
    usize::try_from(u64_at(bytes, offset)?)
        .map_err(|_| Error::Decode("Pack atom size exceeds address space"))
}

fn decode_runtime_frame(bytes: &[u8], decoded: usize) -> Result<Vec<u8>> {
    let wrong_size = Error::Decode("Pack atom frame does not match its decoded size");
    let invalid_compression = Error::Decode("invalid Pack atom frame compression");
    if zstd::zstd_safe::get_frame_content_size(bytes).map_err(|_| invalid_compression)?
        != Some(decoded as u64)
    {
        return Err(wrong_size);
    }
    if zstd::zstd_safe::find_frame_compressed_size(bytes).ok() != Some(bytes.len()) {
        return Err(Error::Decode("invalid Pack atom compressed frame length"));
    }
    let mut decoder = zstd::stream::read::Decoder::with_buffer(bytes)
        .map_err(|_| Error::Decode("could not open Pack atom frame decoder"))?;
    let mut raw = Vec::new();
    let mut chunk = [0; 16 * 1024];
    loop {
        crate::stop::check()?;
        let count = decoder
            .read(&mut chunk)
            .map_err(|_| Error::Decode("invalid Pack atom frame compression"))?;
        if count == 0 {
            break;
        }
        if count > decoded - raw.len() {
            return Err(wrong_size);
        }
        raw.try_reserve(count).map_err(|error| {
            Error::OutOfResources(format!(
                "could not allocate decoded Pack atom frame: {error}"
            ))
        })?;
        raw.extend_from_slice(&chunk[..count]);
    }
    if raw.len() != decoded {
        return Err(wrong_size);
    }
    Ok(raw)
}

impl Reader {
    pub(crate) fn open(pack: &Container, records: u64) -> Result<Self> {
        let bytes = pack.section(SECTION, VERSION)?;
        let count = |at| {
            usize::try_from(u32_at(&bytes, at)?)
                .map_err(|_| Error::Decode("Pack atom count exceeds the address space"))
        };
        let area_count = count(0)?;
        let frame_count = count(4)?;
        let payload = HEADER_BYTES.saturating_add(area_count.saturating_mul(AREA_BYTES));
        let directory = size_at(&bytes, 8)?;
        if payload > directory
            || directory.saturating_add(frame_count.saturating_mul(DIRECTORY_BYTES)) != bytes.len()
        {
            return Err(Error::Decode("invalid Pack atom directory length"));
        }
        let mut areas = Vec::with_capacity(area_count);
        for at in (HEADER_BYTES..payload).step_by(AREA_BYTES) {
            let row = u64_at(&bytes, at)?;
            let size = f64::from_bits(u64_at(&bytes, at + 8)?);
            let label = PlaceLayer::ALL
                .get(usize::from(bytes[at + 16]))
                .copied()
                .ok_or(Error::Decode("invalid Pack atom area label"))?;
            let admin = bytes[at + 17];
            if row >= records || !size.is_finite() || size < 0.0 {
                return Err(Error::Decode("invalid Pack atom area reference"));
            }
            areas.push(Area {
                key: row,
                label,
                admin_level: (admin != 0).then_some(admin),
                size,
            });
        }
        let mut frames = BTreeMap::new();
        let mut mappings = Vec::new();
        let mut previous = None;
        let mut next = payload;
        for at in (directory..bytes.len()).step_by(DIRECTORY_BYTES) {
            let key = [u32_at(&bytes, at)?, u32_at(&bytes, at + 4)?];
            let start = size_at(&bytes, at + 8)?;
            let end = start.saturating_add(size_at(&bytes, at + 16)?);
            let decoded = size_at(&bytes, at + 24)?;
            let mapping = size_at(&bytes, at + 32)?;
            let towns_end = end.saturating_add(size_at(&bytes, at + 40)?);
            if end <= start || towns_end > directory || decoded == 0 {
                return Err(Error::Decode("invalid Pack atom block range"));
            }
            if previous != Some(mapping) {
                if mapping != next || mapping >= start {
                    return Err(Error::Decode("invalid Pack atom table position"));
                }
                let mut input = &bytes[mapping..start];
                let rows = usize::try_from(get_u64(&mut input)?)
                    .map_err(|_| Error::Decode("Pack atom table exceeds the address space"))?;
                if rows > input.len() {
                    return Err(Error::Decode("truncated Pack atom table"));
                }
                let table = (0..rows)
                    .map(|_| {
                        let id = get_u64(&mut input)?;
                        if id == 0 {
                            return Ok(None);
                        }
                        usize::try_from(id - 1)
                            .ok()
                            .and_then(|ix| areas.get(ix))
                            .copied()
                            .map(Some)
                            .ok_or(Error::Decode("invalid Pack atom area index"))
                    })
                    .collect::<Result<Vec<_>>>()?;
                if !input.is_empty() {
                    return Err(Error::Decode("trailing Pack atom table bytes"));
                }
                previous = Some(mapping);
                mappings.push(table);
            } else if start != next {
                return Err(Error::Decode("noncontiguous Pack atom frames"));
            }
            if frames
                .insert(
                    key,
                    FrameEntry {
                        start,
                        end,
                        decoded,
                        mapping: mappings.len() - 1,
                        towns_end,
                    },
                )
                .is_some()
            {
                return Err(Error::Decode("duplicate Pack atom block"));
            }
            next = towns_end;
        }
        if next != directory {
            return Err(Error::Decode("trailing bytes in Pack atom section"));
        }
        Ok(Self {
            bytes,
            mappings,
            frames,
            cache: std::array::from_fn(|_| CacheShard::default()),
        })
    }

    fn block(&self, key: Key) -> Result<Option<PackedBlock>> {
        let Some(frame) = self.frames.get(&key) else {
            return Ok(None);
        };
        let shard = &self.cache[shard(key)];
        let mut cache = shard.lock()?;
        let flight = loop {
            crate::stop::check()?;
            match cache.entries.get_mut(&key) {
                Some(CacheEntry::Ready(frame)) => {
                    frame.recent = true;
                    return Ok(Some(Arc::clone(&frame.block)));
                }
                Some(CacheEntry::Decoding) => {
                    (cache, _) = shard
                        .decoded
                        .wait_timeout(cache, DECODE_WAIT)
                        .map_err(|_| Error::Decode("Pack atom cache is poisoned"))?;
                }
                None => {
                    cache.entries.insert(key, CacheEntry::Decoding);
                    drop(cache);
                    break InFlight {
                        shard,
                        key,
                        published: false,
                    };
                }
            }
        };
        let raw = decode_runtime_frame(&self.bytes[frame.start..frame.end], frame.decoded)?;
        let geometry = AtomBlock::decode_geometry(
            &raw,
            self.mappings[frame.mapping].clone(),
            CoordinateUse::Distance,
        )?;
        if geometry.key() != asset_key(key) {
            return Err(Error::Decode("Pack atom block key mismatch"));
        }
        let towns = towns_from_bytes(&geometry, &self.bytes[frame.end..frame.towns_end])?;
        let by_chain = geometry
            .chains
            .iter()
            .zip(&towns)
            .map(|(chain, town)| {
                name_chain(
                    chain.iter().filter_map(|&id| geometry.areas()[id as usize]),
                    town.map(|(town, _)| ChainTown::Area(town)),
                )
            })
            .collect::<Vec<_>>();
        let bytes = geometry_bytes(&geometry)
            + by_chain.capacity() * std::mem::size_of::<NamedTiers<RowIndex>>()
            + towns.capacity() * std::mem::size_of::<AtomTown>();
        let block = Arc::new(Prepared {
            geometry,
            towns,
            by_chain,
        });
        flight.publish(&block, bytes)?;
        Ok(Some(block))
    }

    pub(crate) fn check_chains(&self) -> Result<NestingReport> {
        let frames = self.frames.values().collect::<Vec<_>>();
        let check = frames
            .into_par_iter()
            .map(|frame| {
                let raw = decode_runtime_frame(&self.bytes[frame.start..frame.end], frame.decoded)?;
                let block = AtomBlock::decode_geometry(
                    &raw,
                    self.mappings[frame.mapping].clone(),
                    CoordinateUse::Crossing,
                )?;
                let towns = towns_from_bytes(&block, &self.bytes[frame.end..frame.towns_end])?;
                Ok::<_, Error>((block, towns))
            })
            .try_fold(NestingCheck::default, |mut check, read| {
                let (block, towns) = read?;
                let town = |chain: usize| Some(towns.get(chain).copied()??.0);
                check.block(&block, |area| *area, town);
                Ok::<_, Error>(check)
            })
            .try_reduce(NestingCheck::default, |left, right| Ok(left.merge(right)))?;
        Ok(check.finish(|row| row.to_string()))
    }

    pub(crate) fn areas(&self) -> BTreeMap<RowIndex, Area> {
        self.mappings
            .iter()
            .flatten()
            .flatten()
            .map(|area| (area.key, *area))
            .collect()
    }

    pub(crate) fn covering(&self, [lon, lat]: [f64; 2]) -> Result<Covering> {
        let [x, y] = [fixed(lon), fixed(lat)];
        Ok(self
            .block(frame_key(cell(x, y)))?
            .map(|block| block.covering([x, y]))
            .unwrap_or_default())
    }

    pub(crate) fn at(&self, lon: f64, lat: f64, accuracy: Option<f64>) -> Result<AtPoint> {
        let mut at = AtPoint::default();
        let hits = &mut at.hits;
        let accuracy = accuracy.filter(|radius| *radius > 0.0);
        let [x, y] = [fixed(lon), fixed(lat)];
        let center = cell(x, y);
        let center_key = frame_key(center);
        let block = self.block(center_key)?;
        if block.is_none() && accuracy.is_none() {
            return Ok(at);
        }
        if let Some(block) = &block {
            at.covering = block.covering([x, y]);
            for (hit, row) in hits.iter_mut().zip(at.covering.tiers) {
                hit.row = row;
            }
        }
        let nearby = ring(center);
        let widened = accuracy.map(|radius| {
            let mut cells = accuracy_cells(lon, lat, radius);
            cells.extend_from_slice(&nearby);
            cells.sort_unstable();
            cells.dedup();
            cells
        });
        let cells = widened.as_deref().map_or(nearby.as_slice(), |cells| cells);
        let lat_cosine = lat.to_radians().cos();
        let mut adjacent = BTreeMap::new();
        for &cell in cells {
            crate::stop::check()?;
            let in_ring = accuracy.is_none() || nearby.binary_search(&cell).is_ok();
            let key = frame_key(cell);
            let block = if key == center_key {
                &block
            } else {
                match adjacent.entry(key) {
                    std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        entry.insert(self.block(key)?)
                    }
                }
            };
            let Some(block) = block else { continue };
            block.geometry.edges(cell, |edge, bounds, left, right| {
                let left = &block.by_chain[left];
                let right = &block.by_chain[right];
                if !left
                    .iter()
                    .zip(right)
                    .zip(hits.iter())
                    .any(|((&a, &b), hit)| {
                        a != b
                            && (accuracy.is_some()
                                || hit.row.is_some() && (a == hit.row || b == hit.row))
                    })
                {
                    return;
                }
                let Some(points) = edge.distance_in_leaf(bounds) else {
                    return;
                };
                if accuracy.is_none() {
                    let least = least_distance(lon, lat, lat_cosine, points[0], points[1]);
                    if left
                        .iter()
                        .zip(right)
                        .zip(hits.iter())
                        .all(|((&a, &b), hit)| {
                            a == b
                                || hit.row.is_none()
                                || a != hit.row && b != hit.row
                                || hit.margin_m.is_some_and(|held| held <= least)
                        })
                    {
                        return;
                    }
                }
                let distance = edge_distance(lon, lat, points[0], points[1]);
                for ((&a, &b), hit) in left.iter().zip(right).zip(hits.iter_mut()) {
                    if a == b {
                        continue;
                    }
                    if in_ring
                        && hit.row.is_some()
                        && (a == hit.row || b == hit.row)
                        && hit.margin_m.is_none_or(|held| distance < held)
                    {
                        hit.margin_m = Some(distance);
                    }
                    if accuracy.is_some_and(|radius| distance < radius) {
                        hit.ambiguous = true;
                        hit.alternatives.extend(
                            [a, b]
                                .into_iter()
                                .flatten()
                                .filter(|&row| Some(row) != hit.row),
                        );
                    }
                }
            })?;
        }
        Ok(at)
    }
}

fn accuracy_cells(lon: f64, lat: f64, radius: f64) -> Vec<u32> {
    let angular = radius / EARTH_RADIUS_M;
    let tall = angular.to_degrees();
    let lat_lo = (lat - tall).max(-90.0);
    let lat_hi = (lat + tall).min(90.0);
    let (west, east) = if lat.abs() + tall >= 90.0 {
        (-180.0, 180.0)
    } else {
        let wide = (angular.sin() / lat.to_radians().cos())
            .clamp(-1.0, 1.0)
            .asin()
            .to_degrees();
        let wrap = |x: f64| (x + 180.0).rem_euclid(360.0) - 180.0;
        (wrap(lon - wide), wrap(lon + wide))
    };
    let extent = |lo, hi| {
        [
            fixed(lo).saturating_sub(1),
            fixed(lat_lo).saturating_sub(1),
            fixed(hi).saturating_add(1),
            fixed(lat_hi).saturating_add(1),
        ]
    };
    let collect = |extent| {
        box_rows(extent).flat_map(|(row, lo, hi)| (lo..=hi).map(move |col| (row << 16) | col))
    };
    if west <= east {
        collect(extent(west, east)).collect()
    } else {
        collect(extent(west, 180.0))
            .chain(collect(extent(-180.0, east)))
            .collect()
    }
}

fn least_distance(lon: f64, lat: f64, lat_cosine: f64, start: [f64; 2], end: [f64; 2]) -> f64 {
    const ROUNDING: f64 = 1.0 - 1e-6;
    let middle = start[0].midpoint(end[0]);
    let shift = ((lon - middle) / 360.0).round() * 360.0;
    let beyond = |at: f64, one: f64, other: f64| {
        (one.min(other) - at)
            .max(at - one.max(other))
            .max(0.0)
            .to_radians()
    };
    let north_south = beyond(lat, start[1], end[1]);
    let east_west = beyond(lon, start[0] + shift, end[0] + shift).min(std::f64::consts::FRAC_PI_2);
    let east_west = lat_cosine * (east_west - east_west.powi(3) / 6.0);
    EARTH_RADIUS_M * ROUNDING * north_south.max(east_west)
}

fn edge_distance(lon: f64, lat: f64, start: [f64; 2], end: [f64; 2]) -> f64 {
    let middle = start[0].midpoint(end[0]);
    let shift = ((lon - middle) / 360.0).round() * 360.0;
    let (start, end) = ([start[0] + shift, start[1]], [end[0] + shift, end[1]]);
    let (sx, sy) = ((start[0] - lon).to_radians(), start[1].to_radians());
    let (dx, dy) = (
        (end[0] - start[0]).to_radians(),
        (end[1] - start[1]).to_radians(),
    );
    let origin_y = lat.to_radians();
    let scale = origin_y.cos();
    let mut t = project_to_segment_m(lon, lat, start, end).t;
    for _ in 0..2 {
        let x = sx + t * dx;
        let y = sy + t * dy;
        let (sin_x, cos_x) = x.sin_cos();
        let (sin_y, cos_y) = y.sin_cos();
        let half = (x * 0.5).sin().powi(2);
        let delta = y - origin_y;
        let first =
            0.5 * dy * delta.sin() + scale * (-dy * sin_y * half + 0.5 * dx * cos_y * sin_x);
        let second = 0.5 * dy * dy * delta.cos()
            + scale
                * (-dy * dy * cos_y * half - dx * dy * sin_y * sin_x
                    + 0.5 * dx * dx * cos_y * cos_x);
        if second <= 0.0 {
            break;
        }
        t = (t - first / second).clamp(0.0, 1.0);
    }
    let distance = |t| {
        haversine_m(
            lon,
            lat,
            start[0] + t * (end[0] - start[0]),
            start[1] + t * (end[1] - start[1]),
        )
    };
    distance(t).min(distance(0.0)).min(distance(1.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::random::SplitMix64;

    #[test]
    fn the_least_distance_never_exceeds_the_distance_to_an_edge() {
        let mut random = SplitMix64(7);
        let steps = 1 << 30;
        let mut within = |least: f64, most: f64| {
            least + (most - least) * random.below(steps + 1) as f64 / steps as f64
        };
        let mut close = 0;
        for _ in 0..200_000 {
            let (lon, lat) = (within(-180.0, 180.0), within(-90.0, 90.0));
            let reach = 10_f64.powf(within(-6.0, 2.2));
            let mut end = || {
                [
                    lon + within(-reach, reach),
                    (lat + within(-reach, reach)).clamp(-90.0, 90.0),
                ]
            };
            let (start, end) = (end(), end());
            let least = least_distance(lon, lat, lat.to_radians().cos(), start, end);
            let distance = edge_distance(lon, lat, start, end);
            assert!(
                least <= distance,
                "{least} > {distance} from {lon},{lat} to {start:?} {end:?}"
            );
            close += usize::from(least > 0.5 * distance);
        }
        assert!(close > 50_000, "a useful bound {close} times");
    }
}
