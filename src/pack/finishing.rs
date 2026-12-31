use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use crate::{
    container::Container,
    error::{BuildCancelled, Error, IoPathExt, Result},
    extsort::{ExternalSorter, Scratch, Spill},
    ids,
    memory::Budget,
    pack::{
        self, BuildStats, InGeneration, Manifest, Merging, NewSection, SealedPack, Writer, places,
    },
    records,
    search::{famed, prefix_lists, structured},
    text_index::{MergedFiles, open_text_index},
    util::ordered::map_in_order,
};

const BLOCKS_PER_TASK: u64 = 64;

pub(crate) type Check<'a> = &'a (dyn Fn() -> Result<()> + Sync);

pub(crate) type Step<'s> = Box<dyn FnOnce() -> Result<()> + Send + 's>;

pub(crate) struct Work<'a> {
    pub(crate) scratch: &'a Arc<Scratch>,
    pub(crate) memory: &'a Arc<Budget>,
    pub(crate) sorter_bytes: usize,
    pub(crate) check: Check<'a>,
}

impl Work<'_> {
    pub(crate) fn check(&self) -> Result<()> {
        (self.check)()
    }

    pub(crate) fn sorter<T: Spill + Ord + Send + Sync + 'static>(
        &self,
        label: &'static str,
    ) -> ExternalSorter<T> {
        ExternalSorter::new(self.scratch, label, self.memory, self.sorter_bytes)
    }

    pub(crate) fn over_blocks<T: Send>(
        &self,
        records: &records::Reader,
        read: impl Fn(u64, &mut Vec<T>) -> Result<()> + Sync,
        take: impl FnMut(Vec<T>) -> Result<()>,
    ) -> Result<()> {
        let blocks = records.block_count();
        map_in_order(
            (0..blocks).step_by(BLOCKS_PER_TASK as usize),
            |first| {
                self.check()?;
                let mut found = Vec::new();
                for block in first..(first + BLOCKS_PER_TASK).min(blocks) {
                    read(block, &mut found)?;
                }
                Ok(found)
            },
            take,
        )
    }
}

#[derive(Default)]
pub(crate) struct Halt(AtomicBool);

impl Halt {
    pub(crate) fn check(&self) -> Result<()> {
        if self.0.load(Ordering::Relaxed) {
            return Err(BuildCancelled.into());
        }
        Ok(())
    }

    pub(crate) fn side_by_side(
        &self,
        here: impl FnOnce() -> Result<()>,
        steps: Vec<Step<'_>>,
    ) -> Result<()> {
        let watched = |result: Result<()>| {
            if result.is_err() {
                self.0.store(true, Ordering::Relaxed);
            }
            result
        };
        let mut results = steps.iter().map(|_| Ok(())).collect::<Vec<_>>();
        let slots = results.iter_mut().zip(steps);
        let first = if rayon::current_thread_index().is_some() {
            rayon::in_place_scope(|scope| {
                for (slot, step) in slots {
                    scope.spawn(move |_| *slot = watched(step()));
                }
                watched(here())
            })
        } else {
            std::thread::scope(|scope| {
                for (slot, step) in slots {
                    scope.spawn(move || *slot = watched(step()));
                }
                watched(here())
            })
        };
        let mut stopped = Ok(());
        for result in std::iter::once(first).chain(results) {
            match result {
                Err(Error::Cancelled) => stopped = Err(Error::Cancelled),
                result => result?,
            }
        }
        stopped
    }
}

pub(crate) struct Lookups {
    sections: Vec<NewSection>,
    text: Option<(u64, MergedFiles)>,
    places: places::Builder,
    files: PathBuf,
}

impl Lookups {
    pub(crate) fn read(pack: &Path, text: Option<Merging>, work: &Work<'_>) -> Result<Self> {
        let files = pack.with_file_name("structured.tmp");
        if files.exists() {
            std::fs::remove_dir_all(&files).at("failed to remove", &files)?;
        }
        let pack = &Arc::new(pack::Reader::open(pack)?);
        let halt = Halt::default();
        let check = || {
            work.check()?;
            halt.check()
        };
        let work = &Work {
            check: &check,
            ..*work
        };
        let mut sections = Vec::new();
        let mut merged = None;
        let (mut ids, mut prefixes, mut famed) = (None, None, None);
        let mut table = places::Builder::default();
        halt.side_by_side(
            || {
                let index = match text {
                    Some(text) => {
                        let text = text.into_merged()?;
                        sections = text.sections;
                        merged = Some((text.bytes, text.files));
                        text.index
                    }
                    None => open_text_index(pack.container())?,
                };
                sections.extend(structured::sections(pack, &index, &files, work)?);
                Ok(())
            },
            vec![
                Box::new(|| {
                    ids = Some(ids::section(pack, work)?);
                    Ok(())
                }),
                Box::new(|| {
                    prefixes = Some(prefix_lists::section(pack, work)?);
                    Ok(())
                }),
                Box::new(|| {
                    famed = Some(famed::section(pack, work)?);
                    Ok(())
                }),
                Box::new(|| {
                    table = places::build_while(pack, work.check)?;
                    Ok(())
                }),
            ],
        )?;
        sections.extend([ids, prefixes, famed].into_iter().flatten());
        Ok(Self {
            sections,
            text: merged,
            places: table,
            files,
        })
    }

    pub(crate) fn add_to(
        self,
        sealed: &mut SealedPack,
        stats: &mut BuildStats,
        before: Vec<NewSection>,
        after: Vec<NewSection>,
    ) -> Result<()> {
        sealed.add_sections(before.into_iter().chain(self.sections).chain(after))?;
        stats.sections = sealed.section_bytes();
        stats.bytes = sealed.bytes();
        if let Some((bytes, merged)) = self.text {
            stats.text_index_bytes = bytes;
            merged.remove()?;
        }
        std::fs::remove_dir_all(&self.files).at("failed to remove", &self.files)?;
        let path = sealed.path();
        let fingerprint = Container::open(&path)?.fingerprint();
        self.places.write(&places::sidecar_path(&path), fingerprint)
    }
}

impl InGeneration<Writer> {
    pub fn finish(self) -> Result<Manifest> {
        let scratch = Arc::clone(self.scratch());
        let memory = Arc::clone(&self.memory);
        let sorter_bytes = self.sorter_bytes;
        let (mut sealed, mut stats) = self.seal()?;
        let lookups = Lookups::read(
            &sealed.path(),
            None,
            &Work {
                scratch: &scratch,
                memory: &memory,
                sorter_bytes,
                check: &|| scratch.check_cancelled(),
            },
        )?;
        lookups.add_to(&mut sealed, &mut stats, Vec::new(), Vec::new())?;
        sealed.publish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_real_failure_is_reported_and_stops_the_other_steps() {
        let halt = Halt::default();
        let mut finished = false;
        let failed = halt.side_by_side(
            || {
                while halt.check().is_ok() {
                    std::thread::yield_now();
                }
                halt.check()
            },
            vec![
                Box::new(|| {
                    finished = true;
                    Ok(())
                }),
                Box::new(|| Err(Error::Decode("a broken step"))),
            ],
        );
        assert!(matches!(failed, Err(Error::Decode("a broken step"))));
        assert!(finished);
        let cancelled = Halt::default().side_by_side(|| Err(BuildCancelled.into()), Vec::new());
        assert!(matches!(cancelled, Err(Error::Cancelled)));
    }

    #[test]
    fn steps_run_inside_a_pool_of_one_worker() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .expect("pool");
        let (mut here, mut beside) = (0, 0);
        pool.install(|| {
            Halt::default().side_by_side(
                || {
                    here = rayon::current_num_threads();
                    Ok(())
                },
                vec![Box::new(|| {
                    beside = rayon::current_num_threads();
                    Ok(())
                })],
            )
        })
        .expect("steps");
        assert_eq!((here, beside), (1, 1));
    }
}
