use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::File,
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, Ordering},
    },
};

use ring::digest::{Context, SHA256};
use serde::{Deserialize, Serialize};

use crate::{
    error::{Error, IoPathExt, Result},
    memory::{Budget, Reservation},
    pinned,
    search::structured::{cell, cell_box},
};

use super::{
    super::{boundary::BoundaryCandidate, containment::fixed},
    AtomBlock, atom_block_key,
    block::{Cell, CoordinateUse},
    frame::{self, Frame},
    reserve,
};

pub(super) const CACHE_SHARDS: usize = 16;
const MAX_CACHE_BYTES: usize = 1024 * 1024 * 1024;
const CACHE_ENTRY_BYTES: usize = 3 * std::mem::size_of::<([u32; 2], CachedGeometry, usize)>();

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(in super::super) struct CachedBlock {
    pub(super) sha256: String,
    pub(super) decoded_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(in super::super) struct AtomFiles {
    pub(super) blocks: Vec<CachedBlock>,
    pub(super) footprint_frames: BTreeSet<[u32; 2]>,
}

impl CachedBlock {
    pub(super) fn read_admitted(
        &self,
        cache: &Path,
        budget: &Arc<Budget>,
        forced: bool,
    ) -> Result<(Reservation, Vec<u8>)> {
        let (path, file) = self.open(cache)?;
        let file_bytes = file.metadata().at("failed to read", &path)?.len();
        let workspace = self
            .decoded_bytes
            .checked_mul(2)
            .and_then(|bytes| bytes.checked_add(file_bytes))
            .and_then(|bytes| usize::try_from(bytes).ok())
            .ok_or(Error::Decode(
                "admin area atom block exceeds the address space",
            ))?;
        let mut working = Reservation::empty(budget);
        reserve(&mut working, workspace, forced, "reading admin areas")?;
        let length = usize::try_from(file_bytes)
            .map_err(|_| Error::Decode("admin area atom block exceeds the address space"))?;
        let bytes = self.read_from(&path, file, length)?;
        Ok((working, bytes))
    }

    fn open(&self, cache: &Path) -> Result<(PathBuf, File)> {
        if self.sha256.len() != 64 || !self.sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(Error::Decode("invalid cached admin area atom checksum"));
        }
        let path = cache.join(&self.sha256);
        let file = File::open(&path).map_err(|error| {
            if error.kind() == ErrorKind::NotFound {
                Error::BadInput(format!(
                    "the cached admin area atom block at {} is missing. Restore it to resume, or rebuild with --fresh",
                    path.display(),
                ))
            } else {
                Error::io_path("failed to open", &path, error)
            }
        })?;
        Ok((path, file))
    }

    fn read_from(&self, path: &Path, mut file: File, len: usize) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(len).map_err(|_| {
            Error::OutOfResources(format!(
                "could not allocate {len} bytes for the admin area atom block at {}",
                path.display()
            ))
        })?;
        bytes.resize(len, 0);
        file.read_exact(&mut bytes).at("failed to read", path)?;
        let grew = file.read(&mut [0]).at("failed to read", path)? != 0;
        let mut digest = Context::new(&SHA256);
        digest.update(&bytes);
        if grew || pinned::hex(digest) != self.sha256 {
            return Err(Error::BadInput(format!(
                "the admin area atom block at {} no longer matches SHA-256 {}. Restore it to resume, or remove the file and rebuild with --fresh",
                path.display(),
                self.sha256,
            )));
        }
        Ok(bytes)
    }
}

impl AtomFiles {
    pub(in super::super) fn open(
        &self,
        cache: &Path,
        budget: &Arc<Budget>,
        forced: bool,
        check: impl Fn() -> Result<()>,
    ) -> Result<(AtomIndex, Reservation)> {
        let mut blocks = BTreeMap::new();
        let mut cache_sizes = [CacheSize::default(); CACHE_SHARDS];
        let mut memory = Reservation::empty(budget);
        let decoder_bytes = zstd::zstd_safe::DCtx::try_create()
            .ok_or_else(|| {
                Error::OutOfResources("could not allocate an atom frame decoder".into())
            })?
            .sizeof();
        for block in &self.blocks {
            check()?;
            let (working, compressed) = block.read_admitted(cache, budget, forced)?;
            let (rows, frames) = frame::open(&compressed, block.decoded_bytes)?;
            let key = frame::asset_key(frames[0].key);
            let row_count =
                u32::try_from(rows.len()).map_err(|_| Error::Decode("too many atom area rows"))?;
            let size = &mut cache_sizes[shard(key)];
            let packed = frames
                .iter()
                .map(|frame| {
                    if frame::asset_key(frame.key) != key {
                        return Err(Error::Decode("mixed coarse keys in atom block"));
                    }
                    let shape = decode(frame, row_count)?;
                    if shape.cells.iter().any(|span| {
                        frame::frame_key(span.first) != frame.key
                            || frame::frame_key(span.last) != frame.key
                    }) || shape
                        .vertices
                        .iter()
                        .any(|&([lon, lat], _)| frame::frame_key(cell(lon, lat)) != frame.key)
                    {
                        return Err(Error::Decode("atom geometry lies outside its frame"));
                    }
                    let resident = geometry_bytes(&shape).saturating_add(CACHE_ENTRY_BYTES);
                    size.total = size.total.saturating_add(resident);
                    size.largest = size.largest.max(resident);
                    size.smallest =
                        Some(size.smallest.map_or(resident, |bytes| bytes.min(resident)));
                    size.frames += 1;
                    size.workspace = size.workspace.max(frame.decoded);
                    Ok(Packed {
                        key: frame.key,
                        decoded: frame.decoded,
                        bytes: frame.bytes.into(),
                        resident,
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            let stored = StoredBlock {
                rows: rows.into_boxed_slice(),
                frames: packed,
                row_count,
            };
            drop(frames);
            drop(compressed);
            drop(working);
            reserve(
                &mut memory,
                stored.heap_bytes(),
                forced,
                "reading admin areas",
            )?;
            if blocks.insert(key, stored).is_some() {
                return Err(Error::Decode(
                    "duplicate coarse block in the admin area asset",
                ));
            }
        }
        let capacity = (budget.limit() / 16).min(MAX_CACHE_BYTES);
        let total = cache_sizes.iter().map(|size| size.total).sum::<usize>();
        let share = capacity / CACHE_SHARDS;
        let mut cache = Vec::with_capacity(CACHE_SHARDS);
        for size in cache_sizes {
            let allocated = if total <= capacity {
                size.total
            } else {
                size.total.min(share.max(size.largest))
            };
            let queue_len = size
                .smallest
                .map_or(0, |bytes| size.frames.min(allocated / bytes));
            let queue_bytes = queue_len.saturating_mul(std::mem::size_of::<[u32; 2]>());
            let workspace = if size.total == 0 {
                0
            } else {
                size.workspace.saturating_add(decoder_bytes)
            };
            reserve(
                &mut memory,
                allocated
                    .saturating_add(workspace)
                    .saturating_add(queue_bytes),
                forced,
                "reading admin areas",
            )?;
            cache.push(RwLock::new(Decoded {
                capacity: allocated,
                eviction: VecDeque::with_capacity(queue_len),
                ..Decoded::default()
            }));
        }
        Ok((AtomIndex { blocks, cache }, memory))
    }
}

struct Packed {
    key: [u32; 2],
    decoded: usize,
    bytes: Box<[u8]>,
    resident: usize,
}

struct StoredBlock<A> {
    rows: Box<[A]>,
    frames: Vec<Packed>,
    row_count: u32,
}

impl<A> StoredBlock<A> {
    fn frame(&self, key: [u32; 2]) -> Option<&Packed> {
        let at = self
            .frames
            .binary_search_by_key(&key, |frame| frame.key)
            .ok()?;
        self.frames.get(at)
    }
}

impl StoredBlock<BoundaryCandidate> {
    fn heap_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self
                .rows
                .iter()
                .map(BoundaryCandidate::heap_bytes)
                .sum::<usize>()
            + self.frames.capacity() * std::mem::size_of::<Packed>()
            + self
                .frames
                .iter()
                .map(|frame| frame.bytes.len())
                .sum::<usize>()
    }
}

fn decode(frame: &Frame<'_>, rows: u32) -> Result<AtomBlock<u32>> {
    frame::decode_geometry(
        (0..rows).collect(),
        std::slice::from_ref(frame),
        CoordinateUse::Crossing,
    )
}

#[derive(Clone, Copy, Default)]
struct CacheSize {
    total: usize,
    largest: usize,
    smallest: Option<usize>,
    frames: usize,
    workspace: usize,
}

struct CachedGeometry {
    block: Box<AtomBlock<u32>>,
    bytes: usize,
    used: AtomicBool,
}

#[derive(Default)]
struct Decoded {
    capacity: usize,
    used: usize,
    frames: BTreeMap<[u32; 2], CachedGeometry>,
    eviction: VecDeque<[u32; 2]>,
}

impl Decoded {
    fn get(&self, key: [u32; 2]) -> Option<&AtomBlock<u32>> {
        let entry = self.frames.get(&key)?;
        if !entry.used.load(Ordering::Relaxed) {
            entry.used.store(true, Ordering::Relaxed);
        }
        Some(&entry.block)
    }

    fn load(&mut self, source: &Packed, rows: u32) -> &AtomBlock<u32> {
        let key = source.key;
        if !self.frames.contains_key(&key) {
            while self.used + source.resident > self.capacity {
                let oldest = self
                    .eviction
                    .pop_front()
                    .expect("the cache fits its largest frame");
                let entry = self
                    .frames
                    .get_mut(&oldest)
                    .expect("the eviction queue tracks cached frames");
                if std::mem::take(entry.used.get_mut()) {
                    self.eviction.push_back(oldest);
                } else {
                    self.used -= entry.bytes;
                    self.frames.remove(&oldest);
                }
            }
            let frame = Frame {
                key,
                decoded: source.decoded,
                bytes: &source.bytes,
            };
            let block = decode(&frame, rows).expect("validated immutable atom frame");
            self.used += source.resident;
            self.eviction.push_back(key);
            self.frames.insert(
                key,
                CachedGeometry {
                    block: Box::new(block),
                    bytes: source.resident,
                    used: AtomicBool::default(),
                },
            );
            return &self
                .frames
                .get(&key)
                .expect("the loaded frame is cached")
                .block;
        }
        self.get(key).expect("the requested frame is cached")
    }
}

pub(super) fn shard([row, column]: [u32; 2]) -> usize {
    (row ^ column) as usize % CACHE_SHARDS
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(in super::super) struct CacheOrder {
    pub(in super::super) shard: usize,
    block: [u32; 2],
    frame: [u32; 2],
}

impl CacheOrder {
    fn for_cell(cell: u32) -> Self {
        let block = atom_block_key(cell);
        Self {
            shard: shard(block),
            block,
            frame: frame::frame_key(cell),
        }
    }
}

pub(in super::super) struct AtomIndex<A = BoundaryCandidate> {
    blocks: BTreeMap<[u32; 2], StoredBlock<A>>,
    cache: Vec<RwLock<Decoded>>,
}

impl Default for AtomIndex {
    fn default() -> Self {
        Self {
            blocks: BTreeMap::new(),
            cache: Vec::new(),
        }
    }
}

impl<A> std::fmt::Debug for AtomIndex<A> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AtomIndex")
            .field("blocks", &self.blocks.len())
            .finish()
    }
}

impl AtomIndex {
    pub(in super::super) fn cache_order([lon, lat]: [f64; 2]) -> CacheOrder {
        CacheOrder::for_cell(cell(fixed(lon), fixed(lat)))
    }

    pub(super) fn rows(&self) -> impl Iterator<Item = &BoundaryCandidate> {
        self.blocks.values().flat_map(|block| block.rows.iter())
    }

    pub(in super::super) fn map_rows<B>(
        self,
        mut map: impl FnMut(BoundaryCandidate) -> B,
    ) -> AtomIndex<B> {
        let blocks = self
            .blocks
            .into_iter()
            .map(|(key, block)| {
                (
                    key,
                    StoredBlock {
                        rows: block.rows.into_iter().map(&mut map).collect(),
                        frames: block.frames,
                        row_count: block.row_count,
                    },
                )
            })
            .collect();
        AtomIndex {
            blocks,
            cache: self.cache,
        }
    }
}

impl<A> AtomIndex<A> {
    fn with_frame<T>(
        cache: &RwLock<Decoded>,
        frame: &Packed,
        rows: u32,
        select: impl FnOnce(&AtomBlock<u32>) -> T,
    ) -> T {
        let read = cache.read().expect("atom geometry cache lock");
        if let Some(block) = read.get(frame.key) {
            return select(block);
        }
        drop(read);
        let mut write = cache.write().expect("atom geometry cache lock");
        select(write.load(frame, rows))
    }

    pub(in super::super) fn at<'a, T>(
        &'a self,
        [lon, lat]: [f64; 2],
        select: impl FnOnce(&mut dyn Iterator<Item = &'a A>) -> T,
    ) -> Option<T> {
        let [lon, lat] = [lon, lat].map(fixed);
        if !(-1_800_000_000..=1_800_000_000).contains(&lon)
            || !(-900_000_000..=900_000_000).contains(&lat)
        {
            return None;
        }
        let CacheOrder {
            shard,
            block,
            frame,
        } = CacheOrder::for_cell(cell(lon, lat));
        let source = self.blocks.get(&block)?;
        let Some(frame) = source.frame(frame) else {
            return Some(select(&mut std::iter::empty()));
        };
        Some(Self::with_frame(
            &self.cache[shard],
            frame,
            source.row_count,
            |shape| {
                let ids = shape.containing_area_ids(lon, lat).unwrap_or_default();
                select(&mut ids.iter().map(|&id| &source.rows[id as usize]))
            },
        ))
    }

    pub(in super::super) fn in_cell(&self, key: u32) -> Vec<&A> {
        let CacheOrder {
            shard,
            block,
            frame,
        } = CacheOrder::for_cell(key);
        let Some(source) = self.blocks.get(&block) else {
            return Vec::new();
        };
        let [west, south, east, north] = cell_box(key);
        let west_south = frame::frame_key(cell(west, south));
        let east_south = frame::frame_key(cell(east, south));
        let west_north = frame::frame_key(cell(west, north));
        let east_north = frame::frame_key(cell(east, north));
        let cache = &self.cache[shard];
        if [west_south, east_south, west_north, east_north] == [frame; 4] {
            return source.frame(frame).map_or_else(Vec::new, |frame| {
                Self::with_frame(cache, frame, source.row_count, |shape| {
                    shape
                        .areas_in_cell(key)
                        .unwrap_or_default()
                        .into_iter()
                        .map(|&id| &source.rows[id as usize])
                        .collect()
                })
            });
        }
        let mut frames = BTreeSet::from([frame]);
        for ([row, first], [_, last]) in [(west_south, east_south), (west_north, east_north)] {
            frames.extend((first..=last).map(|column| [row, column]));
        }
        let mut ids = Vec::new();
        for frame in frames.into_iter().filter_map(|key| source.frame(key)) {
            Self::with_frame(cache, frame, source.row_count, |shape| {
                ids.extend(
                    shape
                        .areas_in_cell(key)
                        .unwrap_or_default()
                        .into_iter()
                        .copied(),
                );
            });
        }
        ids.sort_unstable();
        ids.dedup();
        ids.into_iter()
            .map(|id| &source.rows[id as usize])
            .collect()
    }
}

pub(super) fn geometry_bytes<A>(block: &AtomBlock<A>) -> usize {
    fn cell_bytes(cell: &Cell) -> usize {
        match cell {
            Cell::Interior(_) => 0,
            Cell::Split { children, .. } => {
                std::mem::size_of_val(children.as_ref())
                    + children.iter().map(cell_bytes).sum::<usize>()
            }
            Cell::Border { east, edges } => {
                east.capacity() * std::mem::size_of::<(i32, u32)>()
                    + edges.capacity() * std::mem::size_of::<u32>()
            }
        }
    }
    std::mem::size_of::<AtomBlock<A>>()
        + block.areas.capacity() * std::mem::size_of::<A>()
        + block.chains.capacity() * std::mem::size_of::<Vec<u32>>()
        + block
            .chains
            .iter()
            .map(|chain| chain.capacity() * std::mem::size_of::<u32>())
            .sum::<usize>()
        + block.atoms.capacity() * std::mem::size_of::<super::block::Atom>()
        + block.vertices.capacity() * std::mem::size_of::<([i32; 2], u32)>()
        + block.edges.capacity() * std::mem::size_of::<super::block::Edge>()
        + block
            .edges
            .iter()
            .map(super::block::Edge::coordinate_bytes)
            .sum::<usize>()
        + block.cells.capacity() * std::mem::size_of::<super::block::Span>()
        + block
            .cells
            .iter()
            .map(|span| cell_bytes(&span.cell))
            .sum::<usize>()
}
