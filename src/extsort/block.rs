use std::{
    collections::VecDeque,
    fs::File,
    io::{ErrorKind, Read, Seek, SeekFrom, Write},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, Sender, SyncSender},
    },
    thread::JoinHandle,
    time::Instant,
};

use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use super::{
    Spill,
    scratch::{Owner, Scratch, Shortfall, file_name},
};
use crate::{
    error::{Error, IoPathExt, Result},
    util::codec::Delta,
};

pub(super) const BLOCK_BYTES: usize = 256 << 10;
pub(super) const MIN_BLOCK_BYTES: usize = 16 << 10;
const CHUNK_BYTES: u64 = 8 << 20;
const HEADER_BYTES: usize = 12;
const STREAM_BATCH_BLOCKS: usize = 4;

#[derive(Debug)]
pub(super) enum Failure {
    Full(Shortfall),
    Error(Error),
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Self::Error(error)
    }
}

impl From<std::io::Error> for Failure {
    fn from(error: std::io::Error) -> Self {
        Self::Error(error.into())
    }
}

impl From<Failure> for Error {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::Full(shortfall) => shortfall.into(),
            Failure::Error(error) => error,
        }
    }
}

pub(super) fn encode_block<T: Spill>(items: &[T], raw: &mut Vec<u8>) {
    let mut delta = Delta::default();
    for item in items {
        item.encode_after(&mut delta, raw);
    }
}

#[derive(Debug)]
pub(super) struct Frame {
    raw: Vec<u8>,
    items: u32,
    level: i32,
    bytes: Vec<u8>,
    keys: Option<([u8; 8], [u8; 8])>,
}

impl Frame {
    pub(super) fn compress(raw: Vec<u8>, items: usize, level: i32) -> Result<Self> {
        let items = u32::try_from(items)
            .map_err(|_| Error::Inconsistent("scratch block of over 4G items".into()))?;
        let mut frame = Self {
            raw,
            items,
            level,
            bytes: Vec::new(),
            keys: None,
        };
        frame.recompress(level)?;
        Ok(frame)
    }

    pub(super) fn with_keys<T: Spill>(mut self, items: &[T]) -> Self {
        self.keys = items
            .first()
            .and_then(Spill::range_key)
            .zip(items.last().and_then(Spill::range_key));
        self
    }

    fn recompress(&mut self, level: i32) -> Result<()> {
        let compressed = zstd::bulk::compress(&self.raw, level)?;
        let len = |value: usize| {
            u32::try_from(value)
                .map_err(|_| Error::Inconsistent("scratch block of over 4 GiB".into()))
        };
        self.bytes.clear();
        self.bytes.reserve(HEADER_BYTES + compressed.len());
        self.bytes
            .extend_from_slice(&len(compressed.len())?.to_le_bytes());
        self.bytes
            .extend_from_slice(&len(self.raw.len())?.to_le_bytes());
        self.bytes.extend_from_slice(&self.items.to_le_bytes());
        self.bytes.extend_from_slice(&compressed);
        self.level = level;
        Ok(())
    }

    pub(super) fn raw_len(&self) -> usize {
        self.raw.len()
    }

    pub(super) fn items(&self) -> u32 {
        self.items
    }
}

#[derive(Debug)]
struct Chunk {
    path: PathBuf,
    bytes: u64,
    frames: Vec<FrameRange>,
}

#[derive(Debug)]
struct FrameRange {
    start: u64,
    end: u64,
    first: [u8; 8],
    last: [u8; 8],
    items: u32,
    raw_bytes: usize,
}

#[derive(Debug)]
struct ChunkLease {
    scratch: Arc<Scratch>,
    owner: Arc<Owner>,
    chunk: Chunk,
}

impl Drop for ChunkLease {
    fn drop(&mut self) {
        self.scratch
            .remove(&self.owner, &self.chunk.path, self.chunk.bytes);
    }
}

#[derive(Debug)]
struct ChunkRange {
    lease: Arc<ChunkLease>,
    start: u64,
    end: u64,
}

#[derive(Debug, Clone, Copy)]
struct KeyRange {
    low: Option<[u8; 8]>,
    high: Option<[u8; 8]>,
}

impl KeyRange {
    fn contains(self, key: [u8; 8]) -> bool {
        self.low.is_none_or(|low| low <= key) && self.high.is_none_or(|high| key < high)
    }
}

#[derive(Debug)]
pub(super) struct Run {
    scratch: Arc<Scratch>,
    owner: Arc<Owner>,
    chunks: VecDeque<Chunk>,
    pub(super) items: u64,
    pub(super) bytes: u64,
    max_raw: usize,
    max_frame: usize,
    pub(super) level: i32,
    pub(super) depth: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunState {
    pub label: String,
    pub chunks: Vec<(String, u64)>,
    pub items: u64,
    pub bytes: u64,
    pub max_raw: usize,
    pub max_frame: usize,
    pub level: i32,
    pub depth: u64,
}

impl RunState {
    pub fn files<'a>(&'a self, scratch: &'a Scratch) -> impl Iterator<Item = PathBuf> + 'a {
        self.chunks
            .iter()
            .map(|(name, _)| scratch.path().join(name))
    }
}

impl Run {
    pub(super) fn read_bytes(&self) -> usize {
        2 * self.max_raw + self.max_frame
    }

    pub(super) fn state(&self) -> RunState {
        RunState {
            label: self.owner.label().to_string(),
            chunks: self
                .chunks
                .iter()
                .map(|chunk| (file_name(&chunk.path), chunk.bytes))
                .collect(),
            items: self.items,
            bytes: self.bytes,
            max_raw: self.max_raw,
            max_frame: self.max_frame,
            level: self.level,
            depth: self.depth,
        }
    }

    pub(super) fn restore(scratch: &Arc<Scratch>, state: &RunState) -> Result<Self> {
        let owner = scratch.owner(&state.label);
        let mut chunks = VecDeque::new();
        for (name, bytes) in &state.chunks {
            let path = scratch.path().join(name);
            let found = std::fs::metadata(&path).map(|metadata| metadata.len());
            if found.as_ref().ok() != Some(bytes) {
                return Err(Error::BadScratch {
                    path,
                    detail: "a checkpoint names a chunk that is missing or changed",
                });
            }
            scratch.adopt(&owner, *bytes);
            chunks.push_back(Chunk {
                path,
                bytes: *bytes,
                frames: Vec::new(),
            });
        }
        Ok(Self {
            scratch: Arc::clone(scratch),
            owner,
            chunks,
            items: state.items,
            bytes: state.bytes,
            max_raw: state.max_raw,
            max_frame: state.max_frame,
            level: state.level,
            depth: state.depth,
        })
    }

    pub(super) fn samples(&self) -> Option<impl Iterator<Item = ([u8; 8], u64)> + '_> {
        if self.chunks.iter().any(|chunk| chunk.frames.is_empty()) {
            return None;
        }
        Some(self.chunks.iter().flat_map(|chunk| {
            chunk
                .frames
                .iter()
                .map(|frame| (frame.first, u64::from(frame.items)))
        }))
    }

    pub(super) fn range_buffer_bytes(
        &self,
        row_bytes: usize,
        raw_multiplier: usize,
    ) -> Option<(usize, usize)> {
        if self.chunks.iter().any(|chunk| chunk.frames.is_empty()) {
            return None;
        }
        let mut largest = 0;
        let mut largest_frame = 0;
        let mut pending = 0usize;
        let mut last = None;
        for frame in self.chunks.iter().flat_map(|chunk| &chunk.frames) {
            let frame_bytes = (frame.items as usize)
                .saturating_mul(row_bytes)
                .saturating_add(frame.raw_bytes.saturating_mul(raw_multiplier));
            largest_frame = largest_frame.max(frame_bytes);
            if last != Some(frame.first) {
                pending = 0;
            }
            pending = pending.saturating_add(frame_bytes);
            largest = largest.max(pending);
            if frame.first != frame.last {
                pending = frame_bytes;
            }
            last = Some(frame.last);
        }
        Some((largest, largest_frame))
    }

    pub(super) fn partition(mut self, cuts: &[[u8; 8]]) -> Vec<Option<Cursor>> {
        let mut ranges: Vec<VecDeque<ChunkRange>> =
            (0..=cuts.len()).map(|_| VecDeque::new()).collect();
        for chunk in self.chunks.drain(..) {
            let lease = Arc::new(ChunkLease {
                scratch: Arc::clone(&self.scratch),
                owner: Arc::clone(&self.owner),
                chunk,
            });
            for (index, range) in ranges.iter_mut().enumerate() {
                let frames = &lease.chunk.frames;
                let low = index.checked_sub(1).map(|previous| cuts[previous]);
                let high = cuts.get(index).copied();
                let first = frames.partition_point(|frame| low.is_some_and(|low| frame.last < low));
                let end =
                    frames.partition_point(|frame| high.is_none_or(|high| frame.first < high));
                if let Some(frames) = frames.get(first..end)
                    && let (Some(first), Some(last)) = (frames.first(), frames.last())
                {
                    range.push_back(ChunkRange {
                        lease: Arc::clone(&lease),
                        start: first.start,
                        end: last.end,
                    });
                }
            }
        }
        ranges
            .into_iter()
            .enumerate()
            .map(|(index, chunks)| {
                (!chunks.is_empty()).then(|| Cursor {
                    chunks: Chunks::Range {
                        chunks,
                        owner: Arc::clone(&self.owner),
                        keys: KeyRange {
                            low: index.checked_sub(1).map(|lower| cuts[lower]),
                            high: cuts.get(index).copied(),
                        },
                    },
                    chunk: None,
                    compressed: Vec::new(),
                })
            })
            .collect()
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        for chunk in self.chunks.drain(..) {
            self.scratch.remove(&self.owner, &chunk.path, chunk.bytes);
        }
    }
}

#[derive(Debug)]
pub(super) struct RunWriter {
    label: String,
    run: Run,
    file: Option<File>,
}

impl RunWriter {
    pub(super) fn new(scratch: &Arc<Scratch>, owner: &Arc<Owner>) -> Self {
        Self {
            label: owner.label().to_string(),
            run: Run {
                scratch: Arc::clone(scratch),
                owner: Arc::clone(owner),
                chunks: VecDeque::new(),
                items: 0,
                bytes: 0,
                max_raw: 0,
                max_frame: 0,
                level: i32::MAX,
                depth: 0,
            },
            file: None,
        }
    }

    pub(super) fn set_depth(&mut self, depth: u64) {
        self.run.depth = depth;
    }

    pub(super) fn write(&mut self, mut frame: Frame) -> std::result::Result<(), Failure> {
        let scratch = Arc::clone(&self.run.scratch);
        let bytes = loop {
            let bytes = frame.bytes.len() as u64;
            match scratch.reserve(&self.run.owner, bytes) {
                Ok(()) => break bytes,
                Err(shortfall) => {
                    if !scratch.raise_level(frame.level) {
                        return Err(Failure::Full(shortfall));
                    }
                    frame.recompress(scratch.level_for(&self.run.owner))?;
                }
            }
        };
        let rotate = self
            .run
            .chunks
            .back()
            .is_none_or(|chunk| chunk.bytes > 0 && chunk.bytes + bytes > CHUNK_BYTES);
        if rotate || self.file.is_none() {
            self.file = None;
            let path = scratch.new_file(&self.label);
            let file = scratch.create_file(&path);
            self.run.chunks.push_back(Chunk {
                path,
                bytes: 0,
                frames: Vec::new(),
            });
            match file {
                Ok(file) => self.file = Some(file),
                Err(source) => {
                    scratch.release(&self.run.owner, bytes);
                    let path = &self.run.chunks.back().expect("chunk").path;
                    return Err(Failure::Error(Error::io_path(
                        "failed to create scratch file",
                        path,
                        source,
                    )));
                }
            }
        }
        let chunk = self.run.chunks.back_mut().expect("chunk");
        if let Some((first, last)) = frame.keys {
            chunk.frames.push(FrameRange {
                start: chunk.bytes,
                end: chunk.bytes + bytes,
                first,
                last,
                items: frame.items,
                raw_bytes: frame.raw.len(),
            });
        }
        chunk.bytes += bytes;
        let started = Instant::now();
        let written = self
            .file
            .as_mut()
            .expect("chunk open")
            .write_all(&frame.bytes);
        scratch.add_write_time(started.elapsed());
        written?;
        let run = &mut self.run;
        run.items += u64::from(frame.items);
        run.bytes += bytes;
        run.max_raw = run.max_raw.max(frame.raw.len());
        run.max_frame = run.max_frame.max(frame.bytes.len());
        run.level = run.level.min(frame.level);
        run.owner
            .wrote(u64::from(frame.items), frame.raw.len() as u64, bytes);
        scratch.count_written(bytes);
        Ok(())
    }

    pub(super) fn finish(mut self) -> Run {
        self.file = None;
        self.run.owner.add_run();
        if self.run.level == i32::MAX {
            self.run.level = self.run.scratch.level_for(&self.run.owner);
        }
        self.run
    }
}

#[derive(Debug)]
pub(super) struct Stream<T> {
    writer: RunWriter,
    raw: Vec<u8>,
    raw_items: usize,
    delta: Delta,
    batch: Vec<(Vec<u8>, usize)>,
    pub(super) items: u64,
    _marker: std::marker::PhantomData<T>,
}

impl<T: Spill> Stream<T> {
    pub(super) fn new(scratch: &Arc<Scratch>, owner: &Arc<Owner>) -> Self {
        Self {
            writer: RunWriter::new(scratch, owner),
            raw: Vec::new(),
            raw_items: 0,
            delta: Delta::default(),
            batch: Vec::new(),
            items: 0,
            _marker: std::marker::PhantomData,
        }
    }

    pub(super) fn set_depth(&mut self, depth: u64) {
        self.writer.set_depth(depth);
    }

    pub(super) fn push(&mut self, item: &T) -> std::result::Result<(), Failure> {
        item.encode_after(&mut self.delta, &mut self.raw);
        self.raw_items += 1;
        self.items += 1;
        if self.raw.len() >= BLOCK_BYTES {
            self.seal_block();
            if self.batch.len() >= STREAM_BATCH_BLOCKS {
                self.flush()?;
            }
        }
        Ok(())
    }

    fn seal_block(&mut self) {
        if self.raw_items > 0 {
            let raw = std::mem::replace(&mut self.raw, Vec::with_capacity(BLOCK_BYTES));
            self.batch.push((raw, self.raw_items));
            self.raw_items = 0;
            self.delta = Delta::default();
        }
    }

    fn flush(&mut self) -> std::result::Result<(), Failure> {
        let level = self.writer.run.scratch.level_for(&self.writer.run.owner);
        let frames = std::mem::take(&mut self.batch)
            .into_par_iter()
            .map(|(raw, items)| Frame::compress(raw, items, level))
            .collect::<Vec<_>>();
        for frame in frames {
            self.writer.write(frame?)?;
        }
        Ok(())
    }

    pub(super) fn finish(mut self) -> std::result::Result<Run, Failure> {
        self.seal_block();
        self.flush()?;
        Ok(self.writer.finish())
    }
}

#[derive(Debug)]
pub(super) struct Block {
    raw: Vec<u8>,
    position: usize,
    left: u32,
    delta: Delta,
    range: Option<KeyRange>,
}

impl Block {
    pub(super) fn next<T: Spill>(&mut self) -> Option<Result<T>> {
        while self.left > 0 {
            self.left -= 1;
            let mut input = &self.raw[self.position..];
            let before = input.len();
            let item = T::decode_after(&mut self.delta, &mut input);
            self.position += before - input.len();
            let item = match item {
                Ok(item) => item,
                Err(error) => return Some(Err(error)),
            };
            if self.left == 0 && self.position != self.raw.len() {
                return Some(Err(Error::Decode("scratch block has trailing bytes")));
            }
            if let Some(range) = self.range {
                let Some(key) = item.range_key() else {
                    return Some(Err(Error::Decode("scratch item has no range key")));
                };
                if !range.contains(key) {
                    continue;
                }
            }
            return Some(Ok(item));
        }
        None
    }
}

#[derive(Debug)]
enum Chunks {
    Consumed(Run),
    Kept {
        paths: Vec<PathBuf>,
        next: usize,
        owner: Arc<Owner>,
    },
    Range {
        chunks: VecDeque<ChunkRange>,
        owner: Arc<Owner>,
        keys: KeyRange,
    },
}

#[derive(Debug)]
struct ChunkPosition {
    path: PathBuf,
    position: u64,
    end: Option<u64>,
}

impl ChunkPosition {
    fn whole(path: PathBuf) -> Self {
        Self {
            path,
            position: 0,
            end: None,
        }
    }
}

#[derive(Debug)]
pub(super) struct Cursor {
    chunks: Chunks,
    chunk: Option<ChunkPosition>,
    compressed: Vec<u8>,
}

impl Cursor {
    pub(super) fn consume(run: Run) -> Self {
        Self {
            chunks: Chunks::Consumed(run),
            chunk: None,
            compressed: Vec::new(),
        }
    }

    pub(super) fn keep(run: &Run) -> Self {
        Self {
            chunks: Chunks::Kept {
                paths: run.chunks.iter().map(|chunk| chunk.path.clone()).collect(),
                next: 0,
                owner: Arc::clone(&run.owner),
            },
            chunk: None,
            compressed: Vec::new(),
        }
    }

    fn owner(&self) -> &Owner {
        match &self.chunks {
            Chunks::Consumed(run) => &run.owner,
            Chunks::Kept { owner, .. } | Chunks::Range { owner, .. } => owner,
        }
    }

    fn next_chunk(&mut self) -> bool {
        let finished = self.chunk.take();
        self.chunk = match &mut self.chunks {
            Chunks::Consumed(run) => {
                if finished.is_some()
                    && let Some(chunk) = run.chunks.pop_front()
                {
                    run.scratch.remove(&run.owner, &chunk.path, chunk.bytes);
                }
                run.chunks
                    .front()
                    .map(|chunk| ChunkPosition::whole(chunk.path.clone()))
            }
            Chunks::Kept { paths, next, .. } => {
                let path = paths.get(*next).cloned().map(ChunkPosition::whole);
                *next += 1;
                path
            }
            Chunks::Range { chunks, .. } => {
                if finished.is_some() {
                    chunks.pop_front();
                }
                chunks.front().map(|range| ChunkPosition {
                    path: range.lease.chunk.path.clone(),
                    position: range.start,
                    end: Some(range.end),
                })
            }
        };
        self.chunk.is_some()
    }

    pub(super) fn next_block(&mut self) -> Result<Option<Block>> {
        loop {
            if self.chunk.is_none() && !self.next_chunk() {
                return Ok(None);
            }
            let ChunkPosition {
                path,
                position,
                end,
            } = self.chunk.as_mut().expect("chunk");
            if *end == Some(*position) {
                self.next_chunk();
                continue;
            }
            let mut file = File::open(&*path).at("failed to open scratch file", &*path)?;
            file.seek(SeekFrom::Start(*position))?;
            let mut header = [0u8; HEADER_BYTES];
            match read_full(&mut file, &mut header)? {
                0 if end.is_some() => {
                    return Err(Error::BadScratch {
                        path: path.clone(),
                        detail: "truncated range block",
                    });
                }
                0 => {
                    drop(file);
                    self.next_chunk();
                    continue;
                }
                HEADER_BYTES => {}
                _ => {
                    return Err(Error::BadScratch {
                        path: path.clone(),
                        detail: "truncated block header",
                    });
                }
            }
            let field = |index: usize| {
                u32::from_le_bytes(
                    header[index * 4..index * 4 + 4]
                        .try_into()
                        .expect("4 bytes"),
                ) as usize
            };
            let (compressed_len, raw_len, items) = (field(0), field(1), field(2));
            let block_bytes = HEADER_BYTES
                .checked_add(compressed_len)
                .and_then(|bytes| u64::try_from(bytes).ok())
                .ok_or_else(|| Error::BadScratch {
                    path: path.clone(),
                    detail: "block length is out of range",
                })?;
            let next = position
                .checked_add(block_bytes)
                .ok_or_else(|| Error::BadScratch {
                    path: path.clone(),
                    detail: "block offset is out of range",
                })?;
            if end.is_some_and(|end| next > end) {
                return Err(Error::BadScratch {
                    path: path.clone(),
                    detail: "block extends beyond its range",
                });
            }
            self.compressed.resize(compressed_len, 0);
            file.read_exact(&mut self.compressed)
                .map_err(|_| Error::BadScratch {
                    path: path.clone(),
                    detail: "truncated block",
                })?;
            *position = next;
            let mut raw = Vec::new();
            raw.try_reserve_exact(raw_len).map_err(|_| {
                Error::OutOfResources(format!(
                    "scratch block of {raw_len} bytes in {} does not fit in memory",
                    path.display()
                ))
            })?;
            raw.resize(raw_len, 0);
            let decompressed = zstd::bulk::decompress_to_buffer(&self.compressed, &mut raw[..]);
            if decompressed.ok() != Some(raw_len) {
                return Err(Error::BadScratch {
                    path: path.clone(),
                    detail: "block does not decompress",
                });
            }
            self.owner().read(items as u64, raw_len as u64, block_bytes);
            return Ok(Some(Block {
                raw,
                position: 0,
                left: items as u32,
                delta: Delta::default(),
                range: match &self.chunks {
                    Chunks::Range { keys, .. } => Some(*keys),
                    _ => None,
                },
            }));
        }
    }
}

fn read_full(file: &mut File, buffer: &mut [u8]) -> Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match file.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(filled)
}

type Fetched = Result<Option<Block>>;

pub(super) struct Prefetch {
    scratch: Arc<Scratch>,
    blocks: Vec<Receiver<Fetched>>,
    requests: Option<Sender<usize>>,
    threads: Vec<JoinHandle<()>>,
}

impl std::fmt::Debug for Prefetch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Prefetch")
            .field("sources", &self.blocks.len())
            .finish_non_exhaustive()
    }
}

impl Prefetch {
    pub(super) fn start(scratch: &Arc<Scratch>, cursors: Vec<Cursor>, threads: usize) -> Self {
        let (requests, queue) = mpsc::channel::<usize>();
        let (senders, blocks): (Vec<SyncSender<Fetched>>, Vec<Receiver<Fetched>>) =
            cursors.iter().map(|_| mpsc::sync_channel(1)).unzip();
        let shared = Arc::new((
            Mutex::new(queue),
            cursors.into_iter().map(Mutex::new).collect::<Vec<_>>(),
            senders,
        ));
        let threads = (0..threads.clamp(1, blocks.len().max(1)))
            .map(|_| {
                let shared = Arc::clone(&shared);
                std::thread::spawn(move || {
                    let (queue, cursors, senders) = &*shared;
                    loop {
                        let Ok(source) = queue.lock().expect("queue lock").recv() else {
                            return;
                        };
                        let block = cursors[source].lock().expect("cursor lock").next_block();
                        let _ = senders[source].send(block);
                    }
                })
            })
            .collect();
        for source in 0..blocks.len() {
            let _ = requests.send(source);
        }
        Self {
            scratch: Arc::clone(scratch),
            blocks,
            requests: Some(requests),
            threads,
        }
    }

    pub(super) fn next(&self, source: usize) -> Fetched {
        let started = Instant::now();
        let block = self.blocks[source]
            .recv()
            .map_err(|_| Error::Inconsistent("a scratch reader stopped".into()))?;
        self.scratch.add_read_wait(started.elapsed());
        if let Ok(Some(_)) = &block
            && let Some(requests) = &self.requests
        {
            let _ = requests.send(source);
        }
        block
    }
}

impl Drop for Prefetch {
    fn drop(&mut self) {
        drop(self.requests.take());
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}
