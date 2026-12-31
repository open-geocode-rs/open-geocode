use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Instant,
};

use tempfile::NamedTempFile;

use super::{Engine, Footprint, assets, encode_rows, query, read_places};
use crate::{
    error::{BuildCancelled, Result},
    extsort::{Owner, Scratch},
    memory::MemoryBudget,
    resources,
};

#[derive(Clone, Copy)]
pub(in crate::builder) struct EarlyAllowance {
    pub workers: usize,
    pub build_memory: usize,
    pub scratch_bytes: u64,
}

pub(in crate::builder) struct EarlyQuery {
    cancel: Arc<AtomicBool>,
    thread: Option<JoinHandle<Option<Captured>>>,
}

impl EarlyQuery {
    pub(in crate::builder) fn start(
        release: String,
        cache: PathBuf,
        scratch: &Arc<Scratch>,
        memory: &Arc<MemoryBudget>,
        allowance: EarlyAllowance,
        footprint: Footprint,
    ) -> Option<Self> {
        if allowance.scratch_bytes == 0 {
            return None;
        }
        let path = footprint.cache_path(&cache, &release);
        if path
            .as_ref()
            .is_some_and(|path| path.try_exists().unwrap_or(true))
        {
            return None;
        }
        let engine = Engine::admit(allowance.workers, memory, allowance.build_memory)?;
        let scratch = Arc::clone(scratch);
        let cancel = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::clone(&cancel);
        let thread = thread::Builder::new()
            .name("overture-query".into())
            .spawn(move || {
                let check = || {
                    if cancelled.load(Ordering::Relaxed) {
                        return Err(BuildCancelled.into());
                    }
                    scratch.check_cancelled()
                };
                check().ok()?;
                let urls = match assets(&release, &footprint.bounds, &check) {
                    Ok(urls) => urls,
                    Err(error) => {
                        return Some(Captured {
                            footprint: footprint.key,
                            rows: None,
                            query: Err(error),
                        });
                    }
                };
                let destination = path.as_ref().map(|_| cache.as_path());
                let rows = TemporaryRows::create(destination, &scratch, allowance.scratch_bytes)?;
                capture_rows(&footprint, rows, |emit| {
                    if urls.is_empty() {
                        return Ok(());
                    }
                    read_places(
                        &query(&urls, &footprint.bounds, &engine),
                        scratch.path(),
                        &check,
                        emit,
                    )
                })
            })
            .ok()?;
        Some(Self {
            cancel,
            thread: Some(thread),
        })
    }

    pub(super) fn wait(mut self) -> Option<Captured> {
        self.thread
            .take()
            .expect("early Overture thread")
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    }

    #[cfg(test)]
    pub(super) fn from_rows(
        footprint: &Footprint,
        scratch: &Arc<Scratch>,
        cache: Option<&Path>,
        limit: u64,
        rows: &[String],
        outcome: Result<()>,
    ) -> Self {
        let file = TemporaryRows::create(cache, scratch, limit).expect("candidate spool");
        let captured = capture_rows(footprint, file, |emit| {
            for row in rows {
                emit(row)?;
            }
            outcome
        });
        Self {
            cancel: Arc::new(AtomicBool::new(false)),
            thread: Some(thread::spawn(move || captured)),
        }
    }
}

impl Drop for EarlyQuery {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            drop(thread.join());
        }
    }
}

fn capture_rows(
    footprint: &Footprint,
    rows: TemporaryRows,
    read: impl FnOnce(&mut dyn FnMut(&str) -> Result<()>) -> Result<()>,
) -> Option<Captured> {
    let mut encoder = encode_rows(rows).ok()?;
    let result = read(&mut |line| {
        if footprint.cutlines.is_empty() || footprint.includes(&serde_json::from_str(line)?) {
            writeln!(encoder, "{line}")?;
        }
        Ok(())
    });
    if encoder.get_ref().failed {
        return None;
    }
    Some(Captured {
        footprint: footprint.key,
        rows: Some(encoder.finish().ok()?),
        query: result,
    })
}

pub(super) struct Captured {
    pub(super) footprint: u128,
    pub(super) rows: Option<TemporaryRows>,
    pub(super) query: Result<()>,
}

pub(super) struct TemporaryRows {
    pub(super) file: NamedTempFile,
    space: Space,
    failed: bool,
}

impl TemporaryRows {
    fn create(cache: Option<&Path>, scratch: &Arc<Scratch>, limit: u64) -> Option<Self> {
        let (root, limit, tracked) = if let Some(cache) = cache {
            let free = resources::free_disk(cache)? / 10 * 9;
            fs::create_dir_all(cache).ok()?;
            (cache, limit.min(free), None)
        } else {
            (
                scratch.path(),
                limit,
                Some(TrackedScratch {
                    scratch: Arc::clone(scratch),
                    owner: scratch.owner("overture-query"),
                }),
            )
        };
        let file = NamedTempFile::new_in(root).ok()?;
        Some(Self {
            file,
            space: Space {
                tracked,
                limit,
                bytes: 0,
            },
            failed: false,
        })
    }
}

impl Write for TemporaryRows {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let size = buffer.len() as u64;
        let space = &mut self.space;
        if size > space.limit.saturating_sub(space.bytes) {
            self.failed = true;
            return Err(io::Error::other(
                "early Overture rows exceeded their scratch allowance",
            ));
        }
        if let Some(tracked) = &space.tracked {
            tracked
                .scratch
                .try_reserve(&tracked.owner, size)
                .map_err(|error| {
                    self.failed = true;
                    io::Error::other(error.message)
                })?;
        }
        let started = Instant::now();
        let written = self.file.write(buffer);
        let done = written.as_ref().map_or(0, |written| *written as u64);
        if let Some(tracked) = &space.tracked {
            tracked.scratch.release(&tracked.owner, size - done);
            tracked
                .scratch
                .record_file_write(&tracked.owner, done, started.elapsed());
        }
        space.bytes += done;
        self.failed |= written.is_err();
        written
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

struct TrackedScratch {
    scratch: Arc<Scratch>,
    owner: Arc<Owner>,
}

struct Space {
    tracked: Option<TrackedScratch>,
    limit: u64,
    bytes: u64,
}

impl Drop for Space {
    fn drop(&mut self) {
        if let Some(tracked) = &self.tracked {
            tracked.scratch.release(&tracked.owner, self.bytes);
        }
    }
}
