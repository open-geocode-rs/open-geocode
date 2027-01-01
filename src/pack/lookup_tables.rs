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
    memory::MemoryBudget,
    pack::{
        self, BuildStats, InGeneration, Manifest, Merging, NewSection, SealedPack, Writer, ids,
        places, records,
        text_index::{MergedFiles, open_text_index},
    },
    search::{famed, prefix_lists, structured},
    util::ordered::map_in_order,
};

const BLOCKS_PER_TASK: u64 = 64;

pub(crate) type CancelCheck<'a> = &'a (dyn Fn() -> Result<()> + Sync);

pub(crate) type Step<'s> = Box<dyn FnOnce() -> Result<()> + Send + 's>;

pub(crate) struct SectionBuild<'a> {
    pub(crate) scratch: &'a Arc<Scratch>,
    pub(crate) memory: &'a Arc<MemoryBudget>,
    pub(crate) sorter_bytes: usize,
    pub(crate) check_cancelled: CancelCheck<'a>,
}

impl SectionBuild<'_> {
    pub(crate) fn check_cancelled(&self) -> Result<()> {
        (self.check_cancelled)()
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
                self.check_cancelled()?;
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
    pub(crate) fn check_cancelled(&self) -> Result<()> {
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

pub(crate) struct LookupTables {
    sections: Vec<NewSection>,
    text: Option<(u64, MergedFiles)>,
    places: places::Builder,
    files: PathBuf,
}

impl LookupTables {
    pub(crate) fn build(
        pack: &Path,
        text: Option<Merging>,
        section_build: &SectionBuild<'_>,
    ) -> Result<Self> {
        let files = pack.with_file_name("structured.tmp");
        if files.exists() {
            std::fs::remove_dir_all(&files).at("failed to remove", &files)?;
        }
        let pack = &Arc::new(pack::Reader::open(pack)?);
        let halt = Halt::default();
        let check_cancelled = || {
            section_build.check_cancelled()?;
            halt.check_cancelled()
        };
        let section_build = &SectionBuild {
            check_cancelled: &check_cancelled,
            ..*section_build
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
                sections.extend(structured::sections(pack, &index, &files, section_build)?);
                Ok(())
            },
            vec![
                Box::new(|| {
                    ids = Some(ids::section(pack, section_build)?);
                    Ok(())
                }),
                Box::new(|| {
                    prefixes = Some(prefix_lists::section(pack, section_build)?);
                    Ok(())
                }),
                Box::new(|| {
                    famed = Some(famed::section(pack, section_build)?);
                    Ok(())
                }),
                Box::new(|| {
                    table = places::build_while(pack, section_build.check_cancelled)?;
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
        let lookup_tables = LookupTables::build(
            &sealed.path(),
            None,
            &SectionBuild {
                scratch: &scratch,
                memory: &memory,
                sorter_bytes,
                check_cancelled: &|| scratch.check_cancelled(),
            },
        )?;
        lookup_tables.add_to(&mut sealed, &mut stats, Vec::new(), Vec::new())?;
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
                while halt.check_cancelled().is_ok() {
                    std::thread::yield_now();
                }
                halt.check_cancelled()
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
