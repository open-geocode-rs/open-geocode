mod block;
mod merge;
mod scratch;

use std::{
    fs::File,
    io::{BufWriter, Read, Seek, SeekFrom, Write},
    marker::PhantomData,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, SyncSender},
    },
    thread::JoinHandle,
    time::Instant,
};

use rayon::prelude::*;
use serde::{Deserialize, Serialize};

pub use crate::util::codec::Delta;
use crate::{
    error::{Error, IoPathExt, Result},
    memory::{MemoryBudget, Reservation, Spillable},
    util::codec::{get_delta, get_u64, put_delta, put_u64},
};
pub use block::RunState;
use block::{
    BLOCK_BYTES, Block, Cursor, Failure, Frame, MIN_BLOCK_BYTES, Prefetch, Run, RunWriter, Stream,
};
pub use merge::Merge;
pub(crate) use scratch::{CheckpointDirectory, file_name, flushed};
pub use scratch::{
    IoTimes, Ledger, MANIFEST_FILE, Owner, Scratch, ScratchFile, Shortfall, Traffic,
};

const IO_BUFFER_BYTES: usize = 1 << 20;
const MIN_RUN_FRACTION: usize = 16;
const MIN_CAPACITY: usize = 1_024;
const CHECK_EVERY_ITEMS: usize = 1 << 16;

pub trait Spill: Sized {
    fn encode(&self, out: &mut Vec<u8>);
    fn decode(input: &mut &[u8]) -> Result<Self>;
    fn resident_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
    }
    fn range_key(&self) -> Option<[u8; 8]> {
        None
    }
    fn encode_after(&self, delta: &mut Delta, out: &mut Vec<u8>) {
        let _ = delta;
        self.encode(out);
    }
    fn decode_after(delta: &mut Delta, input: &mut &[u8]) -> Result<Self> {
        let _ = delta;
        Self::decode(input)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SortStats {
    pub items: u64,
    pub runs: u64,
}

impl SortStats {
    pub fn merge(&mut self, other: Self) {
        self.items += other.items;
        self.runs += other.runs;
    }
}

fn buffer_bytes(share: usize) -> usize {
    (share / 8 * 3).max(1)
}

fn block_bytes(share: usize) -> usize {
    (share / 32).clamp(MIN_BLOCK_BYTES, BLOCK_BYTES)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SorterState {
    pub label: String,
    pub items: u64,
    pub runs_written: u64,
    pub runs: Vec<RunState>,
}

impl SorterState {
    pub fn files<'a>(
        &'a self,
        scratch: &'a Scratch,
    ) -> impl Iterator<Item = std::path::PathBuf> + 'a {
        self.runs.iter().flat_map(|run| run.files(scratch))
    }

    pub fn bytes(&self) -> u64 {
        self.runs.iter().map(|run| run.bytes).sum()
    }
}

#[derive(Debug)]
pub struct ExternalSorter<T> {
    scratch: Arc<Scratch>,
    budget: Arc<MemoryBudget>,
    owner: Arc<Owner>,
    share_bytes: usize,
    merge_bytes: usize,
    reservation: Spillable,
    buffer: Vec<T>,
    runs: Vec<Run>,
    spiller: Option<Spiller<T>>,
    items: u64,
    runs_written: Arc<AtomicU64>,
}

impl<T: Spill + Ord + Send + Sync + 'static> ExternalSorter<T> {
    pub fn new(
        scratch: &Arc<Scratch>,
        label: &'static str,
        budget: &Arc<MemoryBudget>,
        share_bytes: usize,
    ) -> Self {
        Self::owned(scratch, scratch.owner(label), budget, share_bytes)
    }

    fn owned(
        scratch: &Arc<Scratch>,
        owner: Arc<Owner>,
        budget: &Arc<MemoryBudget>,
        share_bytes: usize,
    ) -> Self {
        let share_bytes = share_bytes.max(1);
        Self {
            scratch: Arc::clone(scratch),
            budget: Arc::clone(budget),
            owner,
            share_bytes,
            merge_bytes: share_bytes,
            reservation: Spillable::new(budget),
            buffer: Vec::new(),
            runs: Vec::new(),
            spiller: None,
            items: 0,
            runs_written: Arc::new(AtomicU64::new(0)),
        }
    }

    #[must_use]
    pub fn merge_within(mut self, bytes: usize) -> Self {
        self.merge_bytes = bytes.max(1);
        self
    }

    pub fn push(&mut self, item: T) -> Result<()> {
        let heap = item
            .resident_bytes()
            .saturating_sub(std::mem::size_of::<T>());
        let share = buffer_bytes(self.reservation.share(self.share_bytes));
        let (mut growth, mut needed) = self.needed(heap, share);
        let over_share = self.reservation.bytes() + needed > share;
        if over_share || !self.reservation.reservation().try_grow(needed) {
            if over_share || self.buffered_bytes() >= share / MIN_RUN_FRACTION {
                self.spill()?;
                (growth, needed) = self.needed(heap, share);
            }
            self.reservation.reservation().force_grow(needed);
        }
        if self.buffer.try_reserve_exact(growth).is_err() {
            self.spill()?;
            (growth, needed) = self.needed(heap, share);
            self.reservation.reservation().force_grow(needed);
            self.buffer.try_reserve_exact(growth).map_err(|_| {
                Error::OutOfResources(format!(
                    "out of memory: the {} sorter cannot buffer one item after spilling",
                    self.owner.label()
                ))
            })?;
        }
        self.buffer.push(item);
        self.items += 1;
        Ok(())
    }

    fn buffered_bytes(&self) -> usize {
        let spare = (self.buffer.capacity() - self.buffer.len()) * std::mem::size_of::<T>();
        self.reservation.bytes().saturating_sub(spare)
    }

    fn needed(&self, heap: usize, share: usize) -> (usize, usize) {
        let growth = if self.buffer.len() == self.buffer.capacity() {
            let share_items = (share / std::mem::size_of::<T>().max(1)).max(1);
            self.buffer
                .capacity()
                .max(MIN_CAPACITY)
                .min(share_items.saturating_sub(self.buffer.capacity()))
                .max(1)
        } else {
            0
        };
        (growth, heap + growth * std::mem::size_of::<T>())
    }

    pub fn stats(&self) -> SortStats {
        SortStats {
            items: self.items,
            runs: self.runs_written.load(Ordering::Relaxed),
        }
    }

    pub fn checkpoint(&mut self) -> Result<SorterState> {
        self.spill()?;
        if let Some(spiller) = self.spiller.take() {
            self.runs.extend(spiller.join()?);
        }
        Ok(SorterState {
            label: self.owner.label().to_string(),
            items: self.items,
            runs_written: self.runs_written.load(Ordering::Relaxed),
            runs: self.runs.iter().map(Run::state).collect(),
        })
    }

    pub fn restore(
        scratch: &Arc<Scratch>,
        budget: &Arc<MemoryBudget>,
        share_bytes: usize,
        state: &SorterState,
    ) -> Result<Self> {
        let sorter = Self::owned(scratch, scratch.owner(&state.label), budget, share_bytes);
        let runs = state
            .runs
            .iter()
            .map(|run| Run::restore(scratch, run))
            .collect::<Result<_>>()?;
        Ok(Self {
            runs,
            items: state.items,
            runs_written: Arc::new(AtomicU64::new(state.runs_written)),
            ..sorter
        })
    }

    pub fn finish(mut self) -> Result<Sorted<T>> {
        match self.collect_for_finish()? {
            Collected::Memory(items, memory) => Ok(Sorted::Memory(items, memory)),
            Collected::Runs(runs) => {
                let share = self.reservation.share(self.merge_bytes);
                finish_runs(&self.scratch, &self.owner, &self.budget, runs, share, None)
            }
        }
    }

    pub(crate) fn finish_ranges(mut self, memory: RangeMemory) -> Result<RangedSort<T>> {
        let runs = match self.collect_for_finish()? {
            Collected::Memory(items, memory) => {
                return Ok(RangedSort::Ordered(Box::new(Sorted::Memory(items, memory))));
            }
            Collected::Runs(runs) => runs,
        };
        let share = self.reservation.share(self.merge_bytes);
        if rayon::current_num_threads() > 1
            && runs.len() <= merge::fan_in(&runs, share)
            && let Some(RangePlan { cuts, reservations }) = self.range_plan(&runs, memory)?
        {
            return Ok(self.open_ranges(runs, &cuts, reservations));
        }
        finish_runs(&self.scratch, &self.owner, &self.budget, runs, share, None)
            .map(|sorted| RangedSort::Ordered(Box::new(sorted)))
    }

    fn range_plan(&self, runs: &[Run], memory: RangeMemory) -> Result<Option<RangePlan>> {
        let mut cell_bytes = 0usize;
        let mut frame_bytes = 0;
        for run in runs {
            let Some((cell, frame)) =
                run.range_buffer_bytes(memory.cell_row_bytes, memory.raw_multiplier)
            else {
                return Ok(None);
            };
            cell_bytes = cell_bytes.saturating_add(cell);
            frame_bytes = frame_bytes.max(frame);
        }
        let per_range = merge::read_bytes(runs)?
            .saturating_add(memory.output_bytes)
            .saturating_add(cell_bytes)
            .saturating_add(frame_bytes)
            .max(1);
        let available = self.budget.limit().saturating_sub(self.budget.used());
        let parts = rayon::current_num_threads().min(available / per_range);
        if parts < 2 {
            return Ok(None);
        }
        let Some(cuts) = sampled_cuts(runs, parts) else {
            return Ok(None);
        };
        let mut reservations = Vec::with_capacity(cuts.len() + 1);
        for _ in 0..=cuts.len() {
            let mut reservation = Reservation::empty(&self.budget);
            if !reservation.try_grow(per_range) {
                return Ok(None);
            }
            reservations.push(reservation);
        }
        Ok(Some(RangePlan { cuts, reservations }))
    }

    fn open_ranges(
        &self,
        runs: Vec<Run>,
        cuts: &[[u8; 8]],
        reservations: Vec<Reservation>,
    ) -> RangedSort<T> {
        note_merge(&self.owner, &runs);
        let mut ranges: Vec<Vec<Cursor>> = (0..=cuts.len()).map(|_| Vec::new()).collect();
        for run in runs {
            for (range, cursor) in ranges.iter_mut().zip(run.partition(cuts)) {
                range.extend(cursor);
            }
        }
        RangedSort::Ranges(
            ranges
                .into_iter()
                .zip(reservations)
                .map(|(cursors, memory)| MergeRange {
                    scratch: Arc::clone(&self.scratch),
                    cursors,
                    memory,
                })
                .collect(),
        )
    }

    pub(crate) fn prepare_merge(mut self) -> Result<PreparedSort<T>> {
        Ok(match self.collect_for_finish()? {
            Collected::Memory(items, memory) => PreparedSort::Memory(items, memory),
            Collected::Runs(runs) => PreparedSort::Runs(PreparedRuns {
                scratch: self.scratch,
                owner: self.owner,
                budget: self.budget,
                read_bytes: merge::read_bytes(&runs)?,
                max_bytes: self.merge_bytes,
                runs,
            }),
        })
    }

    fn collect_for_finish(&mut self) -> Result<Collected<T>> {
        if self.runs.is_empty() && self.spiller.is_none() {
            self.buffer.par_sort_unstable();
            let reservation =
                std::mem::replace(&mut self.reservation, Spillable::new(&self.budget))
                    .into_reservation();
            return Ok(Collected::Memory(
                std::mem::take(&mut self.buffer).into_iter(),
                reservation,
            ));
        }
        self.spill()?;
        let mut runs = std::mem::take(&mut self.runs);
        if let Some(spiller) = self.spiller.take() {
            runs.extend(spiller.join()?);
        }
        Ok(Collected::Runs(runs))
    }

    fn spill(&mut self) -> Result<()> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        let batch = Batch {
            items: std::mem::take(&mut self.buffer),
            reservation: self.reservation.reservation().take(),
        };
        let writer = RunSpill {
            scratch: Arc::clone(&self.scratch),
            owner: Arc::clone(&self.owner),
            budget: Arc::clone(&self.budget),
            share_bytes: self.reservation.share(self.share_bytes),
            runs_written: Arc::clone(&self.runs_written),
        };
        if rayon::current_thread_index().is_some() {
            return writer.write(batch, &mut self.runs);
        }
        let spiller = self.spiller.get_or_insert_with(|| Spiller::start(writer));
        let started = Instant::now();
        let sent = spiller.sender.as_ref().map(|sender| sender.send(batch));
        self.scratch.add_spill_wait(started.elapsed());
        if !matches!(sent, Some(Ok(()))) {
            let spiller = self.spiller.take().expect("spiller");
            return Err(spiller.join().err().unwrap_or_else(|| {
                Error::Inconsistent(format!("the {} spill thread stopped", self.owner.label()))
            }));
        }
        Ok(())
    }
}

enum Collected<T> {
    Memory(std::vec::IntoIter<T>, Reservation),
    Runs(Vec<Run>),
}

pub(crate) enum RangedSort<T> {
    Ordered(Box<Sorted<T>>),
    Ranges(Vec<MergeRange>),
}

#[derive(Clone, Copy)]
pub(crate) struct RangeMemory {
    pub(crate) output_bytes: usize,
    pub(crate) cell_row_bytes: usize,
    pub(crate) raw_multiplier: usize,
}

struct RangePlan {
    cuts: Vec<[u8; 8]>,
    reservations: Vec<Reservation>,
}

pub(crate) struct MergeRange {
    scratch: Arc<Scratch>,
    cursors: Vec<Cursor>,
    memory: Reservation,
}

impl MergeRange {
    pub(crate) fn open<T: Spill + Ord>(self) -> Result<Merge<T>> {
        Merge::open_cursors(&self.scratch, self.cursors, self.memory, 1)
    }
}

fn sampled_cuts(runs: &[Run], parts: usize) -> Option<Vec<[u8; 8]>> {
    let mut samples = Vec::new();
    for run in runs {
        samples.extend(run.samples()?);
    }
    samples.sort_unstable_by_key(|&(key, _)| key);
    let first = samples.first()?.0;
    let rows = samples.iter().map(|&(_, rows)| rows).sum::<u64>();
    let mut sum = 0;
    let mut next = 1;
    let mut cuts = Vec::with_capacity(parts - 1);
    for (key, rows_in_frame) in samples {
        sum += rows_in_frame;
        let reached = u128::from(sum) * parts as u128 / u128::from(rows);
        if reached >= next && next < parts as u128 {
            if key != first && cuts.last() != Some(&key) {
                cuts.push(key);
            }
            next = reached + 1;
        }
    }
    (!cuts.is_empty()).then_some(cuts)
}

pub(crate) enum PreparedSort<T> {
    Memory(std::vec::IntoIter<T>, Reservation),
    Runs(PreparedRuns),
}

pub(crate) struct PreparedRuns {
    scratch: Arc<Scratch>,
    owner: Arc<Owner>,
    budget: Arc<MemoryBudget>,
    read_bytes: usize,
    max_bytes: usize,
    runs: Vec<Run>,
}

impl PreparedRuns {
    fn open<T: Spill + Ord>(self, buffers: Reservation) -> Result<Sorted<T>> {
        note_merge(&self.owner, &self.runs);
        Ok(Sorted::Merge(Merge::open_reserved(
            &self.scratch,
            self.runs,
            buffers,
        )?))
    }
}

pub(crate) enum AdmittedSort<T> {
    Memory(std::vec::IntoIter<T>, Reservation),
    Runs(PreparedRuns, Reservation),
    Exclusive { part: PreparedRuns, reserve: usize },
}

impl<T: Spill + Ord> PreparedSort<T> {
    pub(crate) fn admit(self) -> std::result::Result<AdmittedSort<T>, Self> {
        match self {
            Self::Memory(items, memory) => Ok(AdmittedSort::Memory(items, memory)),
            Self::Runs(runs) => {
                let mut buffers = Reservation::empty(&runs.budget);
                if runs.read_bytes <= runs.max_bytes && buffers.try_grow(runs.read_bytes) {
                    Ok(AdmittedSort::Runs(runs, buffers))
                } else {
                    Err(Self::Runs(runs))
                }
            }
        }
    }

    pub(crate) fn admit_exclusive(self, reserve: usize) -> AdmittedSort<T> {
        match self {
            Self::Memory(items, memory) => AdmittedSort::Memory(items, memory),
            Self::Runs(part) => AdmittedSort::Exclusive { part, reserve },
        }
    }
}

impl<T: Spill + Ord> AdmittedSort<T> {
    pub(crate) fn open(self) -> Result<Sorted<T>> {
        match self {
            Self::Memory(items, memory) => Ok(Sorted::Memory(items, memory)),
            Self::Runs(part, buffers) => part.open(buffers),
            Self::Exclusive { part, reserve } => {
                let held = part.budget.used();
                let limit = part
                    .budget
                    .limit()
                    .saturating_add(reserve)
                    .saturating_sub(held);
                if part.read_bytes <= part.max_bytes.min(limit) {
                    let buffers = Reservation::forced(&part.budget, part.read_bytes);
                    return part.open(buffers);
                }
                let available = part.budget.limit().saturating_sub(held);
                finish_runs(
                    &part.scratch,
                    &part.owner,
                    &part.budget,
                    part.runs,
                    part.max_bytes.min(available),
                    Some(limit),
                )
            }
        }
    }
}

fn finish_runs<T: Spill + Ord>(
    scratch: &Arc<Scratch>,
    owner: &Arc<Owner>,
    budget: &Arc<MemoryBudget>,
    runs: Vec<Run>,
    share: usize,
    read_limit: Option<usize>,
) -> Result<Sorted<T>> {
    let fan_in = merge::fan_in(&runs, share);
    let runs = merge::premerge::<T>(scratch, owner, budget, runs, fan_in, read_limit)?;
    if let Some(limit) = read_limit {
        merge::check_read_limit(&runs, limit)?;
    }
    note_merge(owner, &runs);
    Ok(Sorted::Merge(Merge::open(scratch, runs, budget)?))
}

fn note_merge(owner: &Owner, runs: &[Run]) {
    let passes = runs.iter().map(|run| run.depth).max().unwrap_or(0) + 1;
    owner.merged(runs.len(), passes);
}

struct Batch<T> {
    items: Vec<T>,
    reservation: Reservation,
}

impl<T> std::fmt::Debug for Batch<T> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Batch")
            .field("items", &self.items.len())
            .field("bytes", &self.reservation.bytes())
            .finish()
    }
}

struct RunSpill {
    scratch: Arc<Scratch>,
    owner: Arc<Owner>,
    budget: Arc<MemoryBudget>,
    share_bytes: usize,
    runs_written: Arc<AtomicU64>,
}

impl RunSpill {
    fn write<T: Spill + Ord + Send + Sync>(
        &self,
        mut batch: Batch<T>,
        runs: &mut Vec<Run>,
    ) -> Result<()> {
        batch.items.par_sort_unstable();
        let block = block_bytes(self.share_bytes);
        let wave = (self.share_bytes / 8 / (2 * block)).clamp(1, rayon::current_num_threads());
        let mut blocks = Reservation::empty(&self.budget);
        if !blocks.try_grow(wave * 2 * block) {
            blocks.force_grow(2 * block);
        }
        let wave = (blocks.bytes() / (2 * block)).max(1);
        loop {
            match write_run(&self.scratch, &self.owner, &batch.items, block, wave) {
                Ok(run) => {
                    runs.push(run);
                    self.runs_written.fetch_add(1, Ordering::Relaxed);
                    return Ok(());
                }
                Err(Failure::Full(shortfall)) => {
                    let level = self.scratch.level_for(&self.owner);
                    let (mut older, kept): (Vec<_>, Vec<_>) = std::mem::take(runs)
                        .into_iter()
                        .partition(|run| run.level < level);
                    *runs = kept;
                    if older.is_empty() {
                        return Err(shortfall.into());
                    }
                    let fan_in = merge::fan_in(&older, self.share_bytes);
                    while !older.is_empty() {
                        let group = older.split_off(older.len().saturating_sub(fan_in));
                        runs.push(merge::merge_into::<T>(
                            &self.scratch,
                            &self.owner,
                            &self.budget,
                            group,
                        )?);
                    }
                }
                Err(Failure::Error(error)) => return Err(error),
            }
        }
    }
}

fn write_run<T: Spill + Sync>(
    scratch: &Arc<Scratch>,
    owner: &Arc<Owner>,
    items: &[T],
    block: usize,
    wave: usize,
) -> std::result::Result<Run, Failure> {
    let sample = &items[..items.len().min(64)];
    let mut raw = Vec::new();
    block::encode_block(sample, &mut raw);
    let mut per_block = (block * sample.len() / raw.len().max(1)).max(1);
    let mut writer = RunWriter::new(scratch, owner);
    let mut position = 0;
    while position < items.len() {
        let end = items.len().min(position + per_block * wave);
        let level = scratch.level_for(owner);
        let frames = items[position..end]
            .par_chunks(per_block)
            .map(|chunk| {
                let mut raw = Vec::with_capacity(block + block / 4);
                block::encode_block(chunk, &mut raw);
                Frame::compress(raw, chunk.len(), level).map(|frame| frame.with_keys(chunk))
            })
            .collect::<Vec<_>>();
        let (mut raw_bytes, mut count) = (0, 0);
        for frame in frames {
            let frame = frame?;
            raw_bytes += frame.raw_len();
            count += frame.items() as usize;
            writer.write(frame)?;
        }
        per_block = (block * count / raw_bytes.max(1)).max(1);
        position = end;
    }
    Ok(writer.finish())
}

#[derive(Debug)]
struct Spiller<T> {
    sender: Option<SyncSender<Batch<T>>>,
    thread: Option<JoinHandle<Result<Vec<Run>>>>,
}

impl<T: Spill + Ord + Send + Sync + 'static> Spiller<T> {
    fn start(writer: RunSpill) -> Self {
        let (sender, batches) = mpsc::sync_channel::<Batch<T>>(0);
        let thread = std::thread::spawn(move || {
            let mut runs = Vec::new();
            for batch in batches {
                writer.write(batch, &mut runs)?;
            }
            Ok(runs)
        });
        Self {
            sender: Some(sender),
            thread: Some(thread),
        }
    }

    fn join(mut self) -> Result<Vec<Run>> {
        drop(self.sender.take());
        self.thread
            .take()
            .expect("joined once")
            .join()
            .map_err(|_| Error::Inconsistent("a spill thread panicked".into()))?
    }
}

impl<T> Drop for Spiller<T> {
    fn drop(&mut self) {
        drop(self.sender.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[derive(Debug)]
pub enum Sorted<T> {
    Memory(std::vec::IntoIter<T>, Reservation),
    Merge(Merge<T>),
}

impl<T: Spill + Ord> Iterator for Sorted<T> {
    type Item = Result<T>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Memory(items, _) => items.next().map(Ok),
            Self::Merge(merge) => merge.next(),
        }
    }
}

#[derive(Debug)]
pub struct Spool<T> {
    scratch: Arc<Scratch>,
    stream: Stream<T>,
}

impl<T: Spill> Spool<T> {
    pub fn create(scratch: &Arc<Scratch>, label: &str) -> Result<Self> {
        Ok(Self {
            scratch: Arc::clone(scratch),
            stream: Stream::new(scratch, &scratch.owner(label)),
        })
    }

    pub fn write(&mut self, item: &T) -> Result<()> {
        Ok(self.stream.push(item)?)
    }

    pub fn written(&self) -> u64 {
        self.stream.items
    }

    pub fn into_reader(self) -> Result<SpoolReader<T>> {
        let run = self.stream.finish()?;
        Ok(SpoolReader::new(&self.scratch, Cursor::consume(run)))
    }

    pub fn finish(self) -> Result<SpoolFile<T>> {
        Ok(SpoolFile {
            run: self.stream.finish()?,
            scratch: self.scratch,
            _marker: PhantomData,
        })
    }
}

#[derive(Debug)]
pub struct SpoolFile<T> {
    run: Run,
    scratch: Arc<Scratch>,
    _marker: PhantomData<T>,
}

impl<T: Spill> SpoolFile<T> {
    pub fn reader(&self) -> Result<SpoolReader<T>> {
        Ok(SpoolReader::new(&self.scratch, Cursor::keep(&self.run)))
    }

    pub fn into_reader(self) -> SpoolReader<T> {
        SpoolReader::new(&self.scratch, Cursor::consume(self.run))
    }

    pub fn state(&self) -> RunState {
        self.run.state()
    }

    pub fn restore(scratch: &Arc<Scratch>, state: &RunState) -> Result<Self> {
        Ok(Self {
            run: Run::restore(scratch, state)?,
            scratch: Arc::clone(scratch),
            _marker: PhantomData,
        })
    }

    pub fn len(&self) -> u64 {
        self.run.items
    }

    pub fn is_empty(&self) -> bool {
        self.run.items == 0
    }
}

#[derive(Debug)]
pub struct SpoolReader<T> {
    prefetch: Prefetch,
    block: Option<Block>,
    done: bool,
    _marker: PhantomData<T>,
}

impl<T: Spill> SpoolReader<T> {
    fn new(scratch: &Arc<Scratch>, cursor: Cursor) -> Self {
        Self {
            prefetch: Prefetch::start(scratch, vec![cursor], 1),
            block: None,
            done: false,
            _marker: PhantomData,
        }
    }
}

impl<T: Spill> Iterator for SpoolReader<T> {
    type Item = Result<T>;

    fn next(&mut self) -> Option<Self::Item> {
        while !self.done {
            if let Some(block) = &mut self.block {
                match block.next() {
                    Some(Ok(item)) => return Some(Ok(item)),
                    Some(Err(error)) => {
                        self.done = true;
                        return Some(Err(error));
                    }
                    None => self.block = None,
                }
            }
            match self.prefetch.next(0) {
                Ok(Some(block)) => self.block = Some(block),
                Ok(None) => self.done = true,
                Err(error) => {
                    self.done = true;
                    return Some(Err(error));
                }
            }
        }
        None
    }
}

#[derive(Debug)]
pub struct IndexedSpool<T> {
    file: BufWriter<ScratchFile>,
    bytes: u64,
    offsets: Vec<u64>,
    buffer: Vec<u8>,
    prefix: Vec<u8>,
    _marker: PhantomData<T>,
}

impl<T: Spill> IndexedSpool<T> {
    pub fn create(scratch: &Arc<Scratch>, label: &str) -> Result<Self> {
        Ok(Self {
            file: BufWriter::with_capacity(
                IO_BUFFER_BYTES,
                ScratchFile::create_numbered(scratch, label, label)?,
            ),
            bytes: 0,
            offsets: Vec::new(),
            buffer: Vec::new(),
            prefix: Vec::with_capacity(10),
            _marker: PhantomData,
        })
    }

    pub fn write(&mut self, item: &T) -> Result<()> {
        self.write_encoded(|buffer| item.encode(buffer))
    }

    pub(crate) fn write_encoded(&mut self, encode: impl FnOnce(&mut Vec<u8>)) -> Result<()> {
        self.offsets.push(self.bytes);
        self.buffer.clear();
        encode(&mut self.buffer);
        self.prefix.clear();
        put_u64(&mut self.prefix, self.buffer.len() as u64);
        self.file.write_all(&self.prefix)?;
        self.file.write_all(&self.buffer)?;
        self.bytes += (self.prefix.len() + self.buffer.len()) as u64;
        Ok(())
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    pub fn finish(self) -> Result<IndexedSpoolFile<T>> {
        let file = flushed(self.file)?;
        IndexedSpoolFile::map(file, self.offsets, None)
    }
}

#[derive(Debug)]
pub struct IndexedSpoolFile<T> {
    access: IndexedAccess,
    file: ScratchFile,
    offsets: Vec<u64>,
    saved: Option<ScratchFile>,
    _marker: PhantomData<T>,
}

#[derive(Debug)]
enum IndexedAccess {
    Mapped(memmap2::Mmap),
    Positioned(Arc<MemoryBudget>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexedState {
    pub label: String,
    pub file: (String, u64),
    pub offsets: (String, u64),
}

impl<T> IndexedSpoolFile<T> {
    fn map(file: ScratchFile, offsets: Vec<u64>, saved: Option<ScratchFile>) -> Result<Self> {
        let path = file.path().to_path_buf();
        let read = File::open(&path).at("failed to open scratch file", &path)?;
        // SAFETY: the scratch file is this build's own and is not written
        // again while mapped.
        let map = unsafe { memmap2::Mmap::map(&read) }.at("failed to map scratch file", &path)?;
        Ok(Self {
            access: IndexedAccess::Mapped(map),
            file,
            offsets,
            saved,
            _marker: PhantomData,
        })
    }

    pub fn state(&mut self, scratch: &Arc<Scratch>) -> Result<IndexedState> {
        if self.saved.is_none() {
            let mut offsets = BufWriter::new(ScratchFile::create_numbered(
                scratch,
                self.file.label(),
                &format!("{}-offsets", self.file.label()),
            )?);
            for offset in &self.offsets {
                offsets.write_all(&offset.to_le_bytes())?;
            }
            self.saved = Some(flushed(offsets)?);
        }
        let saved = self.saved.as_ref().expect("offsets saved");
        Ok(IndexedState {
            label: self.file.label().to_string(),
            file: (self.file.name(), self.file.bytes()),
            offsets: (saved.name(), saved.bytes()),
        })
    }

    pub fn files(&self) -> Vec<std::path::PathBuf> {
        std::iter::once(&self.file)
            .chain(self.saved.as_ref())
            .map(|file| file.path().to_path_buf())
            .collect()
    }

    pub fn restore(scratch: &Arc<Scratch>, state: &IndexedState) -> Result<Self> {
        let file = ScratchFile::reopen(scratch, &state.label, &state.file.0, state.file.1)?;
        let saved = ScratchFile::reopen(scratch, &state.label, &state.offsets.0, state.offsets.1)?;
        let offsets = std::fs::read(saved.path())?
            .as_chunks::<8>()
            .0
            .iter()
            .map(|offset| u64::from_le_bytes(*offset))
            .collect();
        Self::map(file, offsets, Some(saved))
    }

    pub(crate) fn use_positioned_reads(&mut self, memory: &Arc<MemoryBudget>) {
        self.access = IndexedAccess::Positioned(Arc::clone(memory));
    }

    pub fn bytes(&self) -> u64 {
        self.file.bytes()
    }

    fn truncated(&self) -> Error {
        Error::BadScratch {
            path: self.file.path().to_path_buf(),
            detail: "truncated",
        }
    }
}

impl<T: Spill> IndexedSpoolFile<T> {
    pub fn len(&self) -> usize {
        self.offsets.len()
    }

    pub fn is_empty(&self) -> bool {
        self.offsets.is_empty()
    }

    pub fn get(&self, index: usize) -> Result<T> {
        self.reader().get(index)
    }

    pub(crate) fn reader(&self) -> IndexedSpoolReader<'_, T> {
        IndexedSpoolReader {
            spool: self,
            positioned: None,
        }
    }

    fn decode(&self, mut item: &[u8]) -> Result<T> {
        let value = T::decode(&mut item)?;
        if !item.is_empty() {
            return Err(Error::BadScratch {
                path: self.file.path().to_path_buf(),
                detail: "item has trailing bytes",
            });
        }
        Ok(value)
    }
}

pub(crate) struct IndexedSpoolReader<'a, T> {
    spool: &'a IndexedSpoolFile<T>,
    positioned: Option<PositionedSpoolReader>,
}

struct PositionedSpoolReader {
    file: File,
    bytes: Vec<u8>,
    memory: Reservation,
}

impl PositionedSpoolReader {
    fn resize(&mut self, len: usize, path: &std::path::Path) -> Result<()> {
        let growth = len
            .saturating_sub(IO_BUFFER_BYTES)
            .saturating_sub(self.memory.bytes());
        if growth != 0 && !self.memory.try_grow(growth) {
            return Err(Error::OutOfResources(format!(
                "reading a {len}-byte scratch item from {} exceeds the build memory budget: raise --memory-budget-mb",
                path.display()
            )));
        }
        if len > self.bytes.capacity() {
            self.bytes = Vec::new();
            if self.bytes.try_reserve_exact(len).is_err() {
                self.memory.release_all();
                return Err(Error::OutOfResources(format!(
                    "cannot allocate {len} bytes to read {}",
                    path.display()
                )));
            }
        }
        self.bytes.resize(len, 0);
        Ok(())
    }
}

impl<T: Spill> IndexedSpoolReader<'_, T> {
    pub(crate) fn get(&mut self, index: usize) -> Result<T> {
        let spool = self.spool;
        let start = *spool.offsets.get(index).ok_or_else(|| spool.truncated())?;
        let memory = match &spool.access {
            IndexedAccess::Mapped(map) => {
                let mut input = usize::try_from(start)
                    .ok()
                    .and_then(|offset| map.get(offset..))
                    .ok_or_else(|| spool.truncated())?;
                let len = indexed_item_len(&mut input)?;
                return spool.decode(input.get(..len).ok_or_else(|| spool.truncated())?);
            }
            IndexedAccess::Positioned(memory) => memory,
        };

        let end = spool
            .offsets
            .get(index + 1)
            .copied()
            .unwrap_or_else(|| spool.bytes());
        let span = end
            .checked_sub(start)
            .filter(|span| *span > 0 && end <= spool.bytes())
            .ok_or_else(|| spool.truncated())?;
        let path = spool.file.path();
        if self.positioned.is_none() {
            self.positioned = Some(PositionedSpoolReader {
                file: File::open(path).at("failed to open scratch file", path)?,
                bytes: Vec::new(),
                memory: Reservation::empty(memory),
            });
        }
        let reader = self.positioned.as_mut().expect("positioned reader opened");
        reader
            .file
            .seek(SeekFrom::Start(start))
            .at("failed to seek scratch file", path)?;
        let mut prefix = [0; 10];
        let prefix_bytes = usize::try_from(span.min(prefix.len() as u64))?;
        reader
            .file
            .read_exact(&mut prefix[..prefix_bytes])
            .at("failed to read scratch item length", path)?;
        let mut input = &prefix[..prefix_bytes];
        let len = indexed_item_len(&mut input)?;
        let used = u64::try_from(prefix_bytes - input.len())?;
        if used.checked_add(u64::try_from(len)?) != Some(span) {
            return Err(spool.truncated());
        }
        reader.resize(len, path)?;
        reader.bytes[..input.len()].copy_from_slice(input);
        reader
            .file
            .read_exact(&mut reader.bytes[input.len()..])
            .at("failed to read scratch item", path)?;
        spool.decode(&reader.bytes)
    }
}

fn indexed_item_len(input: &mut &[u8]) -> Result<usize> {
    usize::try_from(get_u64(input)?).map_err(|_| Error::Decode("scratch item too large"))
}

macro_rules! spill_tuple_of_unsigned {
    ($first:ident: $first_ty:ty, $($name:ident: $ty:ty),+) => {
        impl Spill for ($first_ty, $($ty,)+) {
            fn encode(&self, out: &mut Vec<u8>) {
                let ($first, $($name,)+) = *self;
                put_u64(out, u64::from($first));
                $(put_u64(out, u64::from($name));)+
            }

            fn decode(input: &mut &[u8]) -> Result<Self> {
                Ok((
                    <$first_ty>::try_from(get_u64(input)?)
                        .map_err(|_| Error::Decode("scratch value out of range"))?,
                    $(<$ty>::try_from(get_u64(input)?)
                        .map_err(|_| Error::Decode("scratch value out of range"))?,)+
                ))
            }

            fn encode_after(&self, delta: &mut Delta, out: &mut Vec<u8>) {
                let ($first, $($name,)+) = *self;
                put_delta(out, delta, u64::from($first) as i64);
                $(put_u64(out, u64::from($name));)+
            }

            fn decode_after(delta: &mut Delta, input: &mut &[u8]) -> Result<Self> {
                Ok((
                    <$first_ty>::try_from(get_delta(input, delta)? as u64)
                        .map_err(|_| Error::Decode("scratch value out of range"))?,
                    $(<$ty>::try_from(get_u64(input)?)
                        .map_err(|_| Error::Decode("scratch value out of range"))?,)+
                ))
            }
        }
    };
}

spill_tuple_of_unsigned!(a: u64, b: u64);
spill_tuple_of_unsigned!(a: u64, b: u8, c: u64);

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::{
        test_support::TempDir,
        util::codec::{get_string, put_str},
    };

    fn scratch(name: &str) -> (TempDir, Arc<Scratch>) {
        let dir = TempDir::new(&format!("extsort-{name}"));
        let scratch = Scratch::create(dir.join("scratch")).expect("scratch");
        (dir, scratch)
    }

    fn pseudo_random(count: u64) -> Vec<(u64, u64)> {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        (0..count)
            .map(|index| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state % 1_000, index)
            })
            .collect()
    }

    fn sorted<T: Spill + Ord>(sorted: Sorted<T>) -> Vec<T> {
        sorted.collect::<Result<Vec<_>>>().expect("items")
    }

    fn files(scratch: &Scratch) -> usize {
        fs::read_dir(scratch.path()).expect("scratch").count()
    }

    #[test]
    fn an_owner_compression_floor_applies_to_spills_and_merges() {
        let (_dir, scratch) = scratch("compression-floor");
        let budget = MemoryBudget::unlimited();
        let houses = scratch.owner("houses");
        houses.compress_at_least(3);
        let streets = scratch.owner("streets");
        let rows = [(1_u64, 1_u64), (3, 3)];
        let control = write_run(&scratch, &streets, &rows, BLOCK_BYTES, 1).expect("street run");
        assert_eq!(control.level, 1);
        let first = write_run(&scratch, &houses, &rows, BLOCK_BYTES, 1).expect("first house run");
        let second = write_run(&scratch, &houses, &[(2_u64, 2_u64)], BLOCK_BYTES, 1)
            .expect("second house run");
        assert_eq!((first.level, second.level), (3, 3));
        let merged =
            merge::merge_into::<(u64, u64)>(&scratch, &houses, &budget, vec![first, second])
                .expect("merged houses");
        assert_eq!(merged.level, 3);
        let decoded = Merge::<(u64, u64)>::open(&scratch, vec![merged], &budget)
            .expect("open merged houses")
            .collect::<Result<Vec<_>>>()
            .expect("read merged houses");
        assert_eq!(decoded, [(1, 1), (2, 2), (3, 3)]);
        assert_eq!(scratch.level(), 1);

        assert!(scratch.raise_level(3));
        let stronger = write_run(&scratch, &houses, &rows, BLOCK_BYTES, 1).expect("pressure run");
        assert_eq!(stronger.level, 6);
    }

    #[test]
    fn a_shared_range_frame_checks_its_compressed_length() {
        struct RangedNumber(u64);

        impl Spill for RangedNumber {
            fn encode(&self, out: &mut Vec<u8>) {
                put_u64(out, self.0);
            }

            fn decode(input: &mut &[u8]) -> Result<Self> {
                Ok(Self(get_u64(input)?))
            }

            fn range_key(&self) -> Option<[u8; 8]> {
                Some(self.0.to_be_bytes())
            }
        }

        let (_dir, scratch) = scratch("range-length");
        let owner = scratch.owner("ranges");
        let items = (0..32).map(RangedNumber).collect::<Vec<_>>();
        let run = write_run(&scratch, &owner, &items, BLOCK_BYTES, 1).expect("write run");
        let path = run.state().files(&scratch).next().expect("chunk");
        let mut partitions = run.partition(&[16_u64.to_be_bytes()]);
        File::options()
            .write(true)
            .open(&path)
            .expect("open chunk")
            .write_all(&u32::MAX.to_le_bytes())
            .expect("damage length");
        let mut first = partitions[0].take().expect("first range");
        assert!(matches!(
            first.next_block(),
            Err(Error::BadScratch {
                detail: "block extends beyond its range" | "block length is out of range",
                ..
            })
        ));
        drop(first);
        assert!(path.exists());
        drop(partitions);
        assert!(!path.exists());
        assert_eq!(owner.traffic().live_bytes, 0);
    }

    #[test]
    fn in_memory_sort_writes_no_runs() {
        let (_dir, scratch) = scratch("memory");
        let mut sorter =
            ExternalSorter::new(&scratch, "pairs", &MemoryBudget::unlimited(), usize::MAX);
        let input = pseudo_random(10_000);
        for item in &input {
            sorter.push(*item).expect("push");
        }
        assert_eq!(sorter.stats().runs, 0);
        let sorted = sorted(sorter.finish().expect("finish"));
        let mut expected = input;
        expected.sort_unstable();
        assert_eq!(sorted, expected);
        assert_eq!(scratch.spilled_bytes(), 0);
    }

    #[test]
    fn a_tiny_share_spills_many_runs_and_merges_them_twice() {
        let (_dir, scratch) = scratch("spill");
        let item = std::mem::size_of::<(u64, u64)>();
        let share_of_a_few_hundred_items = 400 * item;
        let mut sorter = ExternalSorter::new(
            &scratch,
            "pairs",
            &MemoryBudget::unlimited(),
            share_of_a_few_hundred_items,
        );
        let input = pseudo_random(8_000);
        for item in &input {
            sorter.push(*item).expect("push");
        }
        let sorted = {
            let finished = sorter.finish().expect("finish");
            let runs = scratch.owner("pairs").traffic().runs;
            assert!(runs > 100, "{runs} runs");
            sorted(finished)
        };
        let mut expected = input;
        expected.sort_unstable();
        assert_eq!(sorted, expected);
        let traffic = scratch.owner("pairs").traffic();
        assert!(traffic.merge_passes >= 2, "{traffic:?}");
        assert_eq!(traffic.live_bytes, 0);
        assert_eq!(files(&scratch), 0);
    }

    #[test]
    fn many_runs_merge_in_one_pass_when_their_buffers_fit() {
        let (_dir, scratch) = scratch("one-pass");
        let budget = MemoryBudget::unlimited();
        let owner = scratch.owner("pairs");
        let input = pseudo_random(50_000);
        let runs = input
            .chunks(250)
            .map(|chunk| {
                let mut chunk = chunk.to_vec();
                chunk.sort_unstable();
                write_run(&scratch, &owner, &chunk, MIN_BLOCK_BYTES, 1).expect("run")
            })
            .collect::<Vec<_>>();
        let fan_in = merge::fan_in(&runs, 64 << 20);
        assert!(fan_in > runs.len());
        let runs = merge::premerge::<(u64, u64)>(&scratch, &owner, &budget, runs, fan_in, None)
            .expect("premerge");
        assert_eq!(runs.len(), 200);
        let merged = Merge::<(u64, u64)>::open(&scratch, runs, &budget)
            .expect("merge")
            .collect::<Result<Vec<_>>>()
            .expect("items");
        let mut expected = input;
        expected.sort_unstable();
        assert_eq!(merged, expected);
        let traffic = owner.traffic();
        assert_eq!(traffic.merges, 0);
        assert_eq!(traffic.items_read, 50_000);
        assert_eq!(traffic.live_bytes, 0);
        assert_eq!(files(&scratch), 0);
    }

    #[test]
    fn a_merge_waits_while_another_part_holds_the_shared_budget() {
        let (_dir, scratch) = scratch("merge-admission");
        let budget = MemoryBudget::new(1 << 20);
        let prepare = || {
            let mut sorter = ExternalSorter::new(&scratch, "pairs", &budget, 1 << 16)
                .merge_within(budget.limit());
            for pair in [(3_u64, 7_u64), (1, 8), (2, 5)] {
                sorter.push(pair).expect("push");
            }
            sorter.checkpoint().expect("flush the collected pairs");
            sorter.prepare_merge().expect("prepare the merge")
        };
        let first = prepare();
        let second = prepare();
        let PreparedSort::Runs(runs) = &first else {
            panic!("the prepared pairs spilled")
        };
        let held = Reservation::forced(&budget, budget.limit() - runs.read_bytes);
        let first = first.admit().ok().expect("one part fits");
        assert_eq!(budget.used(), budget.limit());
        let second = second.admit().err().expect("second part waits");
        let expected = [(1, 8), (2, 5), (3, 7)];
        assert_eq!(sorted(first.open().expect("merge first part")), expected);
        let second = second.admit().ok().expect("the first part released memory");
        assert_eq!(sorted(second.open().expect("merge second part")), expected);
        assert_eq!(budget.used(), held.bytes());
    }

    #[test]
    fn an_exclusive_merge_uses_worker_reserve_without_rewriting_runs() {
        let (_dir, scratch) = scratch("exclusive-merge");
        let budget = MemoryBudget::new(1 << 20);
        let mut sorter =
            ExternalSorter::new(&scratch, "pairs", &budget, 1 << 16).merge_within(budget.limit());
        for pair in [(3_u64, 7_u64), (1, 8), (2, 5)] {
            sorter.push(pair).expect("push");
            sorter.checkpoint().expect("flush a part");
        }
        let prepared = sorter.prepare_merge().expect("prepare the merge");
        let previously_written = scratch.spilled_bytes();
        let worker_reserve = 1 << 20;
        let held = Reservation::forced(&budget, budget.limit() + worker_reserve / 2);
        let exclusive = prepared.admit().err().expect("normal budget is in use");
        let merged = exclusive
            .admit_exclusive(worker_reserve)
            .open()
            .expect("merge");
        assert_eq!(sorted(merged), [(1, 8), (2, 5), (3, 7)]);
        assert_eq!(scratch.spilled_bytes(), previously_written);
        assert_eq!(budget.used(), held.bytes());
    }

    #[test]
    fn a_capped_fan_in_merges_the_smallest_runs_first() {
        let (_dir, scratch) = scratch("capped");
        let budget = MemoryBudget::unlimited();
        let owner = scratch.owner("pairs");
        let input = pseudo_random(30_000);
        let runs = input
            .chunks(1_000)
            .map(|chunk| {
                let mut chunk = chunk.to_vec();
                chunk.sort_unstable();
                write_run(&scratch, &owner, &chunk, MIN_BLOCK_BYTES, 1).expect("run")
            })
            .collect::<Vec<_>>();
        let share = 3 * runs
            .iter()
            .map(Run::read_bytes)
            .max()
            .expect("runs")
            .max(64 << 10);
        let fan_in = merge::fan_in(&runs, share);
        assert_eq!(fan_in, 3);
        let runs = merge::premerge::<(u64, u64)>(&scratch, &owner, &budget, runs, fan_in, None)
            .expect("premerge");
        assert_eq!(runs.len(), 3);
        let traffic = owner.traffic();
        assert_eq!(traffic.merges, 14);
        assert_eq!(traffic.max_fan_in, 3);
        let merged = Merge::<(u64, u64)>::open(&scratch, runs, &budget)
            .expect("merge")
            .collect::<Result<Vec<_>>>()
            .expect("items");
        let mut expected = input;
        expected.sort_unstable();
        assert_eq!(merged, expected);
        assert_eq!(owner.traffic().live_bytes, 0);
        assert_eq!(files(&scratch), 0);
    }

    #[test]
    fn a_run_is_removed_as_soon_as_it_is_exhausted() {
        let (_dir, scratch) = scratch("exhausted");
        let budget = MemoryBudget::unlimited();
        let owner = scratch.owner("pairs");
        let low = (0..100u64).map(|key| (key, 0)).collect::<Vec<_>>();
        let high = (1_000..60_000u64).map(|key| (key, 0)).collect::<Vec<_>>();
        let runs = [&low, &high, &high]
            .into_iter()
            .map(|items| write_run(&scratch, &owner, items, MIN_BLOCK_BYTES, 1).expect("run"))
            .collect::<Vec<_>>();
        assert_eq!(files(&scratch), 3);
        let mut merge = Merge::<(u64, u64)>::open(&scratch, runs, &budget).expect("merge");
        for _ in 0..100 {
            merge.next().expect("item").expect("item");
        }
        assert_eq!(files(&scratch), 2);
        assert_eq!(merge.count(), 2 * 59_000);
        assert_eq!(files(&scratch), 0);
        assert_eq!(scratch.live_bytes(), 0);
    }

    #[test]
    fn sorters_sharing_a_budget_stay_within_it() {
        let (_dir, scratch) = scratch("shared");
        let item = std::mem::size_of::<(u64, u64)>();
        let budget = MemoryBudget::new(64 * 1024 * item);
        let mut first = ExternalSorter::new(&scratch, "first", &budget, 48 * 1024 * item);
        let mut second = ExternalSorter::new(&scratch, "second", &budget, 48 * 1024 * item);
        let input = pseudo_random(400_000);
        for pair in input.chunks(2) {
            first.push(pair[0]).expect("push");
            second.push(pair[1]).expect("push");
        }
        assert!(
            budget.peak() <= budget.limit(),
            "peak {} over {}",
            budget.peak(),
            budget.limit()
        );
        assert!(first.stats().runs > 0 && second.stats().runs > 0);
        let first = first.finish().expect("finish");
        let mut merged = sorted(first);
        merged.extend(sorted(second.finish().expect("finish")));
        merged.sort_unstable();
        let mut expected = input;
        expected.sort_unstable();
        assert_eq!(merged, expected);
        assert_eq!(budget.used(), 0);
    }

    fn runs_beside_a_full_pool<T: Spill + Ord + Send + Sync + Clone + std::fmt::Debug + 'static>(
        name: &str,
        items: &[T],
    ) -> u64 {
        let (_dir, scratch) = scratch(name);
        let budget = MemoryBudget::new(64 << 20);
        let _node_store = Reservation::forced(&budget, 64 << 20);
        let mut sorter = ExternalSorter::new(&scratch, "items", &budget, usize::MAX);
        for item in items {
            sorter.push(item.clone()).expect("push");
        }
        let finished = sorter.finish().expect("finish");
        let runs = scratch.owner("items").traffic().runs;
        let mut expected = items.to_vec();
        expected.sort();
        assert_eq!(sorted(finished), expected);
        runs
    }

    #[test]
    fn a_full_pool_still_fills_a_buffer_before_each_run() {
        let runs = runs_beside_a_full_pool("full-pool", &pseudo_random(100_000));
        assert!((1..=10).contains(&runs), "{runs} runs");
    }

    #[test]
    fn a_full_pool_counts_items_held_not_capacity_reserved() {
        let items = (0..10_000u64)
            .rev()
            .map(|key| Wide { key, pad: [0; 63] })
            .collect::<Vec<_>>();
        let runs = runs_beside_a_full_pool("full-pool-wide", &items);
        assert!((1..=100).contains(&runs), "{runs} runs");
    }

    #[test]
    fn a_finished_spilled_sorter_holds_only_read_buffers() {
        let (_dir, scratch) = scratch("finished");
        let budget = MemoryBudget::unlimited();
        let mut sorter = ExternalSorter::new(&scratch, "pairs", &budget, 10_000);
        for item in pseudo_random(20_000) {
            sorter.push(item).expect("push");
        }
        let finished = sorter.finish().expect("finish");
        match &finished {
            Sorted::Merge(merge) => assert_eq!(budget.used(), merge.buffer_bytes()),
            Sorted::Memory(..) => panic!("spilled"),
        }
        assert_eq!(finished.count(), 20_000);
        assert_eq!(budget.used(), 0);
    }

    #[test]
    fn spool_replays_in_write_order_and_cleans_up() {
        let (_dir, scratch) = scratch("spool");
        let mut spool = Spool::create(&scratch, "items").expect("spool");
        let items = pseudo_random(200_000);
        for item in &items {
            spool.write(item).expect("write");
        }
        assert_eq!(spool.written(), 200_000);
        let back = spool
            .into_reader()
            .expect("reader")
            .collect::<Result<Vec<_>>>()
            .expect("items");
        assert_eq!(back, items);
        assert_eq!(files(&scratch), 0);
        assert_eq!(scratch.live_bytes(), 0);
    }

    #[test]
    fn a_spool_file_reads_back_as_often_as_needed() {
        let (_dir, scratch) = scratch("spool-file");
        let mut spool = Spool::create(&scratch, "items").expect("spool");
        for item in [(3u64, 1u64), (1, 2), (2, 3)] {
            spool.write(&item).expect("write");
        }
        let file = spool.finish().expect("finish");
        for _ in 0..2 {
            let items = file
                .reader()
                .expect("reader")
                .collect::<Result<Vec<_>>>()
                .expect("items");
            assert_eq!(items, vec![(3, 1), (1, 2), (2, 3)]);
        }
        assert_eq!(file.len(), 3);
        drop(file);
        assert_eq!(files(&scratch), 0);
    }

    #[test]
    fn an_indexed_spool_reads_any_item_and_counts_its_disk() {
        let (_dir, scratch) = scratch("indexed");
        let mut spool = IndexedSpool::create(&scratch, "indexed").expect("spool");
        for item in pseudo_random(1_000) {
            spool.write(&item).expect("write");
        }
        let file = spool.finish().expect("finish");
        assert_eq!(file.get(999).expect("item"), pseudo_random(1_000)[999]);
        assert_eq!(scratch.live_bytes(), file.bytes());
        drop(file);
        assert_eq!(scratch.live_bytes(), 0);
        assert_eq!(files(&scratch), 0);
    }

    #[test]
    fn a_positioned_spool_read_rejects_an_item_past_its_extent() {
        let (_dir, scratch) = scratch("indexed-extent");
        let mut spool = IndexedSpool::create(&scratch, "indexed").expect("spool");
        spool.write(&(15_u64, 4_u64)).expect("first item");
        spool.write(&(10_u64, 3_u64)).expect("second item");
        let mut file = spool.finish().expect("finish");
        file.use_positioned_reads(&MemoryBudget::unlimited());
        file.offsets[1] -= 1;
        assert!(matches!(
            file.get(0),
            Err(Error::BadScratch {
                detail: "truncated",
                ..
            })
        ));
    }

    #[test]
    fn positioned_spool_reads_admit_large_buffers_and_keep_small_reads_available() {
        #[derive(Debug, PartialEq, Eq)]
        struct Padding(usize);

        impl Spill for Padding {
            fn encode(&self, out: &mut Vec<u8>) {
                out.resize(out.len() + self.0, 0);
            }

            fn decode(input: &mut &[u8]) -> Result<Self> {
                Ok(Self(std::mem::take(input).len()))
            }
        }

        let (_dir, scratch) = scratch("indexed-memory");
        let mut spool = IndexedSpool::create(&scratch, "indexed").expect("spool");
        for len in [IO_BUFFER_BYTES, IO_BUFFER_BYTES + 1, IO_BUFFER_BYTES + 2, 4] {
            spool.write(&Padding(len)).expect("write item");
        }
        let mut file = spool.finish().expect("finish");
        let budget = MemoryBudget::new(1);
        let held = Reservation::forced(&budget, 1);
        file.use_positioned_reads(&budget);
        let mut reader = file.reader();
        let rejected = |result: Result<Padding>, len: usize| {
            let Err(Error::OutOfResources(message)) = result else {
                panic!("expected an out-of-resources error, got {result:?}");
            };
            assert_eq!(
                message,
                format!(
                    "reading a {len}-byte scratch item from {} exceeds the build memory budget: raise --memory-budget-mb",
                    file.file.path().display()
                )
            );
        };
        assert_eq!(
            reader.get(0).expect("item within worker reserve"),
            Padding(IO_BUFFER_BYTES)
        );
        rejected(reader.get(1), IO_BUFFER_BYTES + 1);
        assert_eq!(reader.get(3).expect("small item after refusal"), Padding(4));
        assert_eq!(budget.used(), held.bytes());
        drop(held);

        assert_eq!(
            reader.get(1).expect("admitted large item"),
            Padding(IO_BUFFER_BYTES + 1)
        );
        assert_eq!(budget.used(), 1);
        rejected(reader.get(2), IO_BUFFER_BYTES + 2);
        assert_eq!(
            reader.get(1).expect("reused large item"),
            Padding(IO_BUFFER_BYTES + 1)
        );
        assert_eq!(budget.used(), 1);
        drop(reader);
        assert_eq!(budget.used(), 0);
    }

    #[test]
    fn scratch_directory_is_removed_on_drop() {
        let (_dir, scratch) = scratch("drop");
        let path = scratch.path().to_path_buf();
        let mut spool = Spool::create(&scratch, "items").expect("spool");
        spool.write(&(1u64, 1u64)).expect("write");
        drop(spool);
        drop(scratch);
        assert!(!path.exists());
    }

    #[test]
    fn the_ledger_refuses_past_its_budget_and_says_what_is_live() {
        let (_dir, scratch) = scratch("ledger");
        scratch.set_budget(Some(10 << 20));
        scratch.set_stage("write records");
        let records = scratch.owner("records");
        let text = scratch.owner("text-index");
        scratch.reserve(&records, 6 << 20).expect("fits");
        scratch.reserve(&text, 3 << 20).expect("fits");
        let refused = scratch
            .reserve(&records, 2 << 20)
            .expect_err("over budget")
            .message;
        for part in [
            "stage write records",
            "records needs 2 MiB",
            "9 MiB is live",
            "records 6 MiB",
            "text-index 3 MiB",
            "scratch budget of 10 MiB",
            "it would fit in 11 MiB",
        ] {
            assert!(refused.contains(part), "{part:?} not in {refused}");
        }
        scratch.release(&records, 6 << 20);
        assert_eq!(scratch.peak_bytes(), 9 << 20);
        assert_eq!(scratch.peak_owners().get("records"), Some(&(6 << 20)));
        scratch.reserve(&records, 2 << 20).expect("fits once freed");
        assert_eq!(records.traffic().peak_bytes, 6 << 20);
    }

    #[test]
    fn a_watched_directory_counts_and_can_fail_the_next_reservation() {
        let (_dir, scratch) = scratch("watched");
        let directory = scratch.path().join("text");
        fs::create_dir_all(directory.join("segment")).expect("dir");
        fs::write(directory.join("meta.json"), vec![0; 1_000]).expect("file");
        fs::write(directory.join("segment").join("a.idx"), vec![0; 3_000]).expect("file");
        scratch.watch("text-index", &directory);
        assert_eq!(scratch.live_bytes(), 4_000);
        scratch.set_budget(Some(4_500));
        assert!(scratch.reserve(&scratch.owner("records"), 1_000).is_err());
        fs::remove_dir_all(&directory).expect("remove");
        scratch.unwatch(&directory);
        assert_eq!(scratch.live_bytes(), 0);
        scratch
            .reserve(&scratch.owner("records"), 1_000)
            .expect("fits");
    }

    #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
    struct Wide {
        key: u64,
        pad: [u64; 63],
    }

    impl Spill for Wide {
        fn encode(&self, out: &mut Vec<u8>) {
            put_u64(out, self.key);
        }

        fn decode(input: &mut &[u8]) -> Result<Self> {
            Ok(Self {
                key: get_u64(input)?,
                pad: [0; 63],
            })
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
    struct Line {
        key: u64,
        text: String,
    }

    impl Spill for Line {
        fn encode(&self, out: &mut Vec<u8>) {
            put_u64(out, self.key);
            put_str(out, &self.text);
        }

        fn decode(input: &mut &[u8]) -> Result<Self> {
            Ok(Self {
                key: get_u64(input)?,
                text: get_string(input)?,
            })
        }

        fn resident_bytes(&self) -> usize {
            std::mem::size_of::<Self>() + self.text.capacity()
        }
    }

    fn lines(first: u64, count: u64) -> Vec<Line> {
        const WORDS: [&str; 12] = [
            "king", "street", "west", "avenue", "north", "road", "toronto", "ontario", "lane",
            "drive", "court", "place",
        ];
        let mut state = first.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        (first..first + count)
            .map(|key| {
                let text = (0..12)
                    .map(|_| {
                        state ^= state << 13;
                        state ^= state >> 7;
                        state ^= state << 17;
                        WORDS[(state % WORDS.len() as u64) as usize]
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                Line { key, text }
            })
            .collect()
    }

    fn spill(scratch: &Arc<Scratch>, label: &str) -> RunSpill {
        RunSpill {
            scratch: Arc::clone(scratch),
            owner: scratch.owner(label),
            budget: MemoryBudget::unlimited(),
            share_bytes: 64 << 20,
            runs_written: Arc::new(AtomicU64::new(0)),
        }
    }

    fn batch(items: Vec<Line>) -> Batch<Line> {
        Batch {
            items,
            reservation: Reservation::empty(&MemoryBudget::unlimited()),
        }
    }

    fn run_bytes(items: &[Line], level: i32) -> u64 {
        let (_dir, scratch) = scratch("measure");
        while scratch.level() < level {
            scratch.raise_level(scratch.level());
        }
        let owner = scratch.owner("measure");
        let block = block_bytes(64 << 20);
        let wave = ((64 << 20) / 8 / (2 * block)).clamp(1, rayon::current_num_threads());
        write_run(&scratch, &owner, items, block, wave)
            .expect("run")
            .bytes
    }

    #[test]
    fn a_full_ledger_compresses_harder_then_merges_older_runs_at_that_level() {
        let older = [lines(0, 4_000), lines(10_000, 4_000)];
        let newer = lines(20_000, 30_000);
        let older_fast = older.iter().map(|run| run_bytes(run, 1)).sum::<u64>();
        let older_small = run_bytes(&older.concat(), 9);
        let newer_small = run_bytes(&newer, 9);
        let saved = older_fast - older_small;
        let room = newer_small - saved / 2;
        assert!(saved > 0 && room >= older_small + older_small / 10 && room < newer_small);

        let (_dir, scratch) = scratch("degrade");
        let writer = spill(&scratch, "lines");
        let mut runs = Vec::new();
        for run in &older {
            writer
                .write(batch(run.clone()), &mut runs)
                .expect("older run");
        }
        assert!(runs.iter().all(|run| run.level == 1));
        scratch.set_budget(Some(scratch.live_bytes() + room));
        writer
            .write(batch(newer.clone()), &mut runs)
            .expect("fits after the merge");
        assert_eq!(scratch.level(), 9);
        assert_eq!(runs.len(), 2);
        assert!(runs.iter().all(|run| run.level == 9));
        let traffic = scratch.owner("lines").traffic();
        assert_eq!(traffic.merges, 1);
        let mut expected = older.concat();
        expected.extend(newer);
        let merged = Merge::<Line>::open(&scratch, runs, &MemoryBudget::unlimited())
            .expect("merge")
            .collect::<Result<Vec<_>>>()
            .expect("items");
        assert_eq!(merged, expected);
    }

    #[test]
    fn a_full_ledger_fails_early_with_what_would_fit() {
        let (_dir, scratch) = scratch("full");
        scratch.set_stage("scan OSM objects");
        scratch.set_budget(Some(16 << 10));
        let mut sorter =
            ExternalSorter::new(&scratch, "lines", &MemoryBudget::unlimited(), 1 << 20);
        let failed = lines(0, 20_000)
            .into_iter()
            .try_for_each(|line| sorter.push(line))
            .and_then(|()| sorter.finish().map(drop));
        let Err(Error::OutOfResources(message)) = failed else {
            panic!("expected the ledger to stop the sort, got {failed:?}");
        };
        assert!(message.contains("stage scan OSM objects"), "{message}");
        assert!(message.contains("lines needs"), "{message}");
        assert!(message.contains("--scratch-budget-mb"), "{message}");
        assert_eq!(scratch.level(), 9);
        assert_eq!(scratch.live_bytes(), 0);
    }

    #[test]
    fn a_checkpointed_sorter_survives_a_failure_and_is_restored() {
        let (_dir, scratch) = scratch("checkpoint");
        let path = scratch.path().to_path_buf();
        let budget = MemoryBudget::unlimited();
        let input = pseudo_random(5_000);
        let mut sorter = ExternalSorter::new(&scratch, "pairs", &budget, 1 << 20);
        for item in &input[..3_000] {
            sorter.push(*item).expect("push");
        }
        let state = sorter.checkpoint().expect("checkpoint");
        let files = state.files(&scratch).collect::<Vec<_>>();
        assert!(!files.is_empty());
        scratch.commit(&files, b"{}").expect("commit");
        for item in &input[3_000..] {
            sorter.push(*item).expect("push");
        }
        sorter.checkpoint().expect("later runs");
        drop(sorter);
        assert!(scratch.resumable());
        assert!(files.iter().all(|file| file.exists()));
        drop(scratch);
        assert!(path.join(MANIFEST_FILE).exists(), "kept for a resume");

        let scratch = Scratch::reopen(&path, &files, 1_000).expect("reopen");
        assert_eq!(
            fs::read_dir(&path).expect("scratch").count(),
            files.len() + 1,
            "only what the checkpoint names is left, and its manifest"
        );
        let restored = ExternalSorter::<(u64, u64)>::restore(&scratch, &budget, 1 << 20, &state)
            .expect("restore");
        assert_eq!(restored.stats().items, 3_000);
        let mut expected = input[..3_000].to_vec();
        expected.sort_unstable();
        assert_eq!(sorted(restored.finish().expect("finish")), expected);
        assert!(
            scratch.retained_bytes() > 0,
            "read runs wait for a checkpoint"
        );
        scratch.commit(&[], b"{}").expect("commit");
        assert_eq!(scratch.retained_bytes(), 0);
        assert!(files.iter().all(|file| !file.exists()));
        scratch.complete();
        drop(scratch);
        assert!(!path.exists(), "a completed build leaves nothing");
    }

    #[test]
    fn retired_files_give_way_when_the_ledger_runs_short() {
        let (_dir, scratch) = scratch("reclaim");
        scratch.set_stage("write records");
        let budget = MemoryBudget::unlimited();
        let mut sorter = ExternalSorter::new(&scratch, "pairs", &budget, 1 << 20);
        for item in pseudo_random(20_000) {
            sorter.push(item).expect("push");
        }
        let state = sorter.checkpoint().expect("checkpoint");
        let files = state.files(&scratch).collect::<Vec<_>>();
        scratch.commit(&files, b"{}").expect("commit");
        assert_eq!(sorted(sorter.finish().expect("finish")).len(), 20_000);
        let retained = scratch.retained_bytes();
        assert_eq!(retained, state.bytes());
        assert_eq!(scratch.peak_retained_bytes(), retained);
        scratch.set_budget(Some(retained + scratch.live_bytes()));
        let owner = scratch.owner("pack-records");
        scratch.reserve(&owner, retained).expect("room made");
        assert_eq!(scratch.retained_bytes(), 0);
        assert!(files.iter().all(|file| !file.exists()));
        assert!(!scratch.resumable());
        assert!(!scratch.path().join(MANIFEST_FILE).exists());
        assert_eq!(scratch.voided().as_deref(), Some("write records"));
        scratch.release(&owner, retained);
    }
}
