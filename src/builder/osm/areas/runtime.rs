use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    io::{BufWriter, Read, Write},
    path::Path,
    sync::{Arc, Condvar, Mutex, MutexGuard},
    time::Duration,
};

use crate::{
    container::{Bytes, Container},
    error::{Error, IoPathExt, Result},
    extsort::{Scratch, ScratchFile, flushed},
    memory::{Budget, Reservation},
    pack::{RowIndex, spatial_index::project_to_segment_m},
    record::PlaceLayer,
    search::structured::{box_rows, cell, ring},
    util::{
        codec::{get_u64, put_u64, read_u32_le, read_u64_le},
        geo::{EARTH_RADIUS_M, haversine_m},
    },
};

use super::{super::containment::fixed, AtomBlock, AtomFiles, reserve};

pub(crate) const SECTION: &str = "areas/atoms";
pub(crate) const VERSION: u32 = 3;
pub(crate) const EMPTY: [u8; HEADER_BYTES] = ((HEADER_BYTES as u128) << 64).to_le_bytes();
pub(in crate::builder::osm) const STAGED: &str = "reverse-atoms.stage";
pub(in crate::builder::osm) const STAGED_LABEL: &str = "reverse-atoms";
const DIRECTORY_BYTES: usize = 40;
const AREA_BYTES: usize = 18;
const HEADER_BYTES: usize = 16;
const WRITE_BUFFER_BYTES: usize = 8 * 1024;
const VARINT_BYTES: usize = u64::BITS.div_ceil(7) as usize;
const DECODE_WAIT: Duration = Duration::from_millis(10);
const CACHE_BYTES: usize = 256 * 1024 * 1024;

use super::{
    block::CoordinateUse,
    frame::{self, asset_key, frame_key},
    reader::CACHE_SHARDS,
};

type Source = (u8, i64);
type Key = [u32; 2];
type PackedBlock = Arc<Prepared>;

struct Prepared {
    geometry: AtomBlock<Option<Area>>,
    by_chain: Vec<RowSelection>,
}

type Selections = [Option<Area>; PlaceLayer::ALL.len()];
type RowSelection = [Option<RowIndex>; PlaceLayer::ALL.len()];

#[derive(Clone, Copy, Debug)]
pub(crate) struct Area {
    pub(crate) row: RowIndex,
    pub(crate) layer: PlaceLayer,
    pub(crate) secondary: Option<PlaceLayer>,
    pub(crate) admin_level: Option<u8>,
    pub(crate) size: f64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Hit {
    pub(crate) row: Option<RowIndex>,
    pub(crate) settlement: Option<RowIndex>,
    pub(crate) margin_m: Option<f64>,
    pub(crate) alternatives: BTreeSet<RowIndex>,
    pub(crate) ambiguous: bool,
}

#[derive(Debug)]
struct Frame {
    start: usize,
    end: usize,
    decoded: usize,
    mapping: usize,
}

pub(in crate::builder::osm) fn write(
    scratch: &Arc<Scratch>,
    memory: &Arc<Budget>,
    forced: bool,
    files: &AtomFiles,
    cache: &Path,
    areas: BTreeMap<Source, Area>,
    check: impl Fn() -> Result<()>,
) -> Result<ScratchFile> {
    let mut working = Reservation::empty(memory);
    reserve(
        &mut working,
        areas
            .len()
            .saturating_mul(size_of::<Source>())
            .saturating_add(WRITE_BUFFER_BYTES),
        forced,
        "Exporting reverse atoms",
    )?;
    let stage = ScratchFile::create(scratch, STAGED_LABEL, STAGED)?;
    let path = stage.path().to_path_buf();
    let mut file = BufWriter::with_capacity(WRITE_BUFFER_BYTES, stage);
    let out = |result: std::io::Result<()>| result.at("write", &path);
    let count = |n: usize| u32::try_from(n).map_err(|_| Error::Decode("too many Pack atom rows"));
    out(file.write_all(&count(areas.len())?.to_le_bytes()))?;
    out(file.write_all(&[0; HEADER_BYTES - 4]))?;
    let mut position = HEADER_BYTES as u64 + areas.len() as u64 * AREA_BYTES as u64;
    let mut ids = Vec::with_capacity(areas.len());
    for (source, area) in areas {
        ids.push(source);
        out(file.write_all(&area.row.to_le_bytes()))?;
        out(file.write_all(&area.size.to_le_bytes()))?;
        let secondary = area.secondary.map_or(0, |tier| tier as u8 + 1);
        let tiers = area.layer as u8 | (secondary << 4);
        out(file.write_all(&[tiers, area.admin_level.unwrap_or(0)]))?;
    }
    let mut directory = Reservation::empty(memory);
    let mut entries = Vec::new();
    for source in &files.blocks {
        check()?;
        let (mut working, bytes) = source.read_admitted(cache, memory, forced)?;
        let (rows, mut frames) = frame::open(&bytes, source.decoded_bytes)?;
        frames.retain(|entry| files.footprint_frames.contains(&entry.key));
        if frames.is_empty() {
            continue;
        }
        let needed = entries.len() + frames.len() * DIRECTORY_BYTES;
        if needed > entries.capacity() {
            let capacity = needed.max(entries.capacity().saturating_mul(2));
            let mut grown = Reservation::empty(memory);
            reserve(&mut grown, capacity, forced, "Exporting reverse atoms")?;
            entries
                .try_reserve_exact(capacity - entries.len())
                .map_err(|_| {
                    Error::OutOfResources(format!(
                        "could not allocate {capacity} bytes for the Pack atom directory"
                    ))
                })?;
            directory = grown;
        }
        let mapping = position;
        let mapping_capacity = rows.len().saturating_add(1).saturating_mul(VARINT_BYTES);
        reserve(
            &mut working,
            mapping_capacity,
            forced,
            "Exporting reverse atoms",
        )?;
        let mut row_ids = Vec::with_capacity(mapping_capacity);
        put_u64(&mut row_ids, rows.len() as u64);
        for row in rows {
            put_u64(
                &mut row_ids,
                ids.binary_search(&row.atom_source())
                    .map_or(0, |id| id as u64 + 1),
            );
        }
        out(file.write_all(&row_ids))?;
        position += row_ids.len() as u64;
        for frame in frames {
            for part in frame.key {
                entries.extend_from_slice(&part.to_le_bytes());
            }
            entries.extend_from_slice(&position.to_le_bytes());
            entries.extend_from_slice(&(frame.bytes.len() as u64).to_le_bytes());
            entries.extend_from_slice(&(frame.decoded as u64).to_le_bytes());
            entries.extend_from_slice(&mapping.to_le_bytes());
            out(file.write_all(frame.bytes))?;
            position += frame.bytes.len() as u64;
        }
    }
    out(file.write_all(&entries))?;
    let mut file = flushed(file)?;
    let mut header = [0; HEADER_BYTES - 4];
    header[..4].copy_from_slice(&count(entries.len() / DIRECTORY_BYTES)?.to_le_bytes());
    header[4..].copy_from_slice(&position.to_le_bytes());
    file.overwrite(4, &header)?;
    drop(entries);
    drop(directory);
    Ok(file)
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
    frames: BTreeMap<Key, Frame>,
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
            let tiers = bytes[at + 16];
            let (primary, secondary) = (tiers & 0x0f, tiers >> 4);
            let layer = PlaceLayer::ALL
                .get(usize::from(primary))
                .copied()
                .ok_or(Error::Decode("invalid Pack atom area tier"))?;
            let secondary = secondary
                .checked_sub(1)
                .map(|tier| {
                    PlaceLayer::ALL
                        .get(usize::from(tier))
                        .copied()
                        .filter(|&secondary| secondary != layer)
                        .ok_or(Error::Decode("invalid secondary Pack atom area tier"))
                })
                .transpose()?;
            let admin = bytes[at + 17];
            if row >= records || !size.is_finite() || size < 0.0 {
                return Err(Error::Decode("invalid Pack atom area reference"));
            }
            areas.push(Area {
                row,
                layer,
                secondary,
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
            if end <= start || end > directory || decoded == 0 {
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
                    Frame {
                        start,
                        end,
                        decoded,
                        mapping: mappings.len() - 1,
                    },
                )
                .is_some()
            {
                return Err(Error::Decode("duplicate Pack atom block"));
            }
            next = end;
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
        let shard = &self.cache[super::reader::shard(key)];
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
        let by_chain = geometry
            .chains
            .iter()
            .map(|chain| {
                select(chain.iter().filter_map(|&id| geometry.areas()[id as usize]))
                    .map(|area| area.map(|area| area.row))
            })
            .collect::<Vec<_>>();
        let bytes = super::reader::geometry_bytes(&geometry)
            + by_chain.capacity() * std::mem::size_of::<RowSelection>();
        let block = Arc::new(Prepared { geometry, by_chain });
        flight.publish(&block, bytes)?;
        Ok(Some(block))
    }

    pub(crate) fn at(
        &self,
        lon: f64,
        lat: f64,
        accuracy: Option<f64>,
    ) -> Result<[Hit; PlaceLayer::ALL.len()]> {
        let mut hits = std::array::from_fn(|_| Hit::default());
        let accuracy = accuracy.filter(|radius| *radius > 0.0);
        let [x, y] = [fixed(lon), fixed(lat)];
        let center = cell(x, y);
        let center_key = frame_key(center);
        let block = self.block(center_key)?;
        if block.is_none() && accuracy.is_none() {
            return Ok(hits);
        }
        if let Some(block) = &block {
            let ids = block.geometry.containing_area_ids(x, y).unwrap_or_default();
            let selection = select(
                ids.iter()
                    .filter_map(|&id| block.geometry.areas()[id as usize]),
            );
            for (hit, area) in hits.iter_mut().zip(selection) {
                hit.row = area.map(|area| area.row);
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
                if !left.iter().zip(right).zip(&hits).any(|((&a, &b), hit)| {
                    a != b
                        && (accuracy.is_some()
                            || hit.row.is_some() && (a == hit.row || b == hit.row))
                }) {
                    return;
                }
                let Some(points) = edge.distance_in_leaf(bounds) else {
                    return;
                };
                let distance = edge_distance(lon, lat, points[0], points[1]);
                for ((&a, &b), hit) in left.iter().zip(right).zip(&mut hits) {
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
        Ok(hits)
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

fn select(areas: impl Iterator<Item = Area>) -> Selections {
    let mut admins = [None; PlaceLayer::ALL.len()];
    let mut places = [None; PlaceLayer::ALL.len()];
    let by_size = |a: Area, b: Area| a.size.total_cmp(&b.size).then_with(|| a.row.cmp(&b.row));
    let holds_a_tier = |area: &Area| area.layer != PlaceLayer::Place || area.admin_level.is_none();
    for area in areas.filter(holds_a_tier) {
        let mut consider = |layer: PlaceLayer, admin_level: Option<u8>| {
            let index = layer as usize;
            let choices = if admin_level.is_some() {
                &mut admins
            } else {
                &mut places
            };
            if choices[index].is_none_or(|held: Area| {
                admin_level
                    .cmp(&held.admin_level)
                    .then_with(|| by_size(area, held))
                    .is_lt()
            }) {
                choices[index] = Some(Area {
                    layer,
                    admin_level,
                    ..area
                });
            }
        };
        consider(area.layer, area.admin_level);
        if let Some(layer) = area.secondary {
            consider(layer, None);
        }
    }
    std::array::from_fn(|tier| match (admins[tier], places[tier]) {
        (Some(admin), Some(place)) => Some(if by_size(admin, place).is_le() {
            admin
        } else {
            place
        }),
        (a, b) => a.or(b),
    })
}
