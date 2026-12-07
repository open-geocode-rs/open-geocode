use std::sync::Arc;

use rayon::prelude::*;
use rustc_hash::FxHashMap;

use crate::{
    error::{Error, Result},
    extsort::{IndexedSpool, IndexedSpoolFile, IndexedState, Scratch, Spill},
    util::codec::{get_u64, put_u64},
};

const CHUNK_ITEMS: usize = 64;
const MAP_BATCH_CHUNKS_PER_WORKER: usize = 4;

pub(crate) trait Entry: Spill {
    fn encode_following(&self, previous: Option<&Self>, out: &mut Vec<u8>) {
        let _ = previous;
        self.encode(out);
    }

    fn decode_following(previous: Option<&Self>, input: &mut &[u8]) -> Result<Self> {
        let _ = previous;
        Self::decode(input)
    }
}

struct Chunk<T>(Vec<T>);

impl<T: Entry> Spill for Chunk<T> {
    fn encode(&self, out: &mut Vec<u8>) {
        put_u64(out, self.0.len() as u64);
        let mut previous = None;
        for item in &self.0 {
            item.encode_following(previous, out);
            previous = Some(item);
        }
    }

    fn decode(input: &mut &[u8]) -> Result<Self> {
        let count = usize::try_from(get_u64(input)?)?;
        if count > CHUNK_ITEMS {
            return Err(Error::Decode("book chunk holds too many items"));
        }
        let mut items: Vec<T> = Vec::with_capacity(count);
        for _ in 0..count {
            let item = T::decode_following(items.last(), input)?;
            items.push(item);
        }
        Ok(Self(items))
    }
}

pub(crate) struct Book<T> {
    spool: IndexedSpool<Chunk<T>>,
    chunk: Vec<u8>,
    previous: Option<T>,
    len: u64,
}

impl<T: Entry> Book<T> {
    pub(crate) fn create(scratch: &Arc<Scratch>, label: &str) -> Result<Self> {
        Ok(Self {
            spool: IndexedSpool::create(scratch, label)?,
            chunk: Vec::new(),
            previous: None,
            len: 0,
        })
    }

    pub(crate) fn next_position(&self) -> u64 {
        self.len
    }

    pub(crate) fn push(&mut self, item: T) -> Result<u64> {
        self.push_using(item, T::encode_following)
    }

    pub(crate) fn push_using(
        &mut self,
        item: T,
        encode: impl FnOnce(&T, Option<&T>, &mut Vec<u8>),
    ) -> Result<u64> {
        encode(&item, self.previous.as_ref(), &mut self.chunk);
        self.previous = Some(item);
        self.len += 1;
        if self.len.is_multiple_of(CHUNK_ITEMS as u64) {
            self.flush_chunk(CHUNK_ITEMS as u64)?;
        }
        Ok(self.len - 1)
    }

    fn flush_chunk(&mut self, count: u64) -> Result<()> {
        self.spool.write_encoded(|out| {
            put_u64(out, count);
            out.extend_from_slice(&self.chunk);
        })?;
        self.chunk.clear();
        self.previous = None;
        Ok(())
    }

    pub(crate) fn finish(mut self) -> Result<BookFile<T>> {
        let remaining = self.len % CHUNK_ITEMS as u64;
        if remaining != 0 {
            self.flush_chunk(remaining)?;
        }
        Ok(BookFile {
            file: self.spool.finish()?,
        })
    }
}

pub(crate) struct BookFile<T> {
    file: IndexedSpoolFile<Chunk<T>>,
}

impl<T> BookFile<T> {
    pub(crate) fn state(&mut self, scratch: &Arc<Scratch>) -> Result<IndexedState> {
        self.file.state(scratch)
    }

    pub(crate) fn files(&self) -> Vec<std::path::PathBuf> {
        self.file.files()
    }

    pub(crate) fn restore(scratch: &Arc<Scratch>, state: &IndexedState) -> Result<Self> {
        Ok(Self {
            file: IndexedSpoolFile::restore(scratch, state)?,
        })
    }
}

impl<T: Entry> BookFile<T> {
    fn chunk(&self, index: usize) -> Result<Vec<T>> {
        if index >= self.file.len() {
            return Err(Error::Decode("book position is past its end"));
        }
        Ok(self.file.get(index)?.0)
    }
}

pub(crate) struct Lookup<T>(FxHashMap<u64, T>);

impl<T> Lookup<T> {
    pub(crate) fn get(&self, at: u64) -> Result<&T> {
        self.0
            .get(&at)
            .ok_or(Error::Decode("book position is past its chunk"))
    }
}

fn chunk_of(at: u64) -> u64 {
    at / CHUNK_ITEMS as u64
}

impl<T: Entry + Send + Sync> BookFile<T> {
    pub(crate) fn lookup(&self, mut positions: Vec<u64>) -> Result<Lookup<T>> {
        positions.sort_unstable();
        positions.dedup();
        let rows = positions
            .par_chunk_by(|left, right| chunk_of(*left) == chunk_of(*right))
            .map(|requested| {
                let index = chunk_of(requested[0]);
                let items = self.chunk(
                    usize::try_from(index)
                        .map_err(|_| Error::Decode("book position is past its end"))?,
                )?;
                let start = index * CHUNK_ITEMS as u64;
                let mut requested = requested.iter().copied().peekable();
                Ok(items
                    .into_iter()
                    .zip(start..)
                    .filter_map(|(item, at)| requested.next_if_eq(&at).map(|at| (at, item)))
                    .collect::<Vec<_>>())
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Lookup(rows.into_iter().flatten().collect()))
    }

    pub(crate) fn map_items<R: Send>(
        &self,
        map: impl Fn(u64, T) -> R + Sync,
        mut take: impl FnMut(R) -> Result<()>,
    ) -> Result<()> {
        let batch = rayon::current_num_threads().saturating_mul(MAP_BATCH_CHUNKS_PER_WORKER);
        let chunks = self.file.len();
        let mut position = 0_u64;
        for first in (0..chunks).step_by(batch) {
            let decoded = (first..first.saturating_add(batch).min(chunks))
                .into_par_iter()
                .map(|index| self.chunk(index))
                .collect::<Vec<_>>();
            let positioned = decoded
                .into_iter()
                .map(|chunk| {
                    let chunk = chunk?;
                    let start = position;
                    position = position
                        .checked_add(u64::try_from(chunk.len())?)
                        .ok_or(Error::Decode("book position is out of range"))?;
                    Ok((start, chunk))
                })
                .collect::<Vec<_>>();
            let mapped = positioned
                .into_par_iter()
                .map(|chunk: Result<(u64, Vec<T>)>| {
                    chunk.map(|(start, items)| {
                        items
                            .into_iter()
                            .zip(start..)
                            .map(|(item, at)| map(at, item))
                            .collect::<Vec<_>>()
                    })
                })
                .collect::<Vec<_>>();
            for chunk in mapped {
                for item in chunk? {
                    take(item)?;
                }
            }
        }
        Ok(())
    }
}

impl<T> std::fmt::Debug for BookFile<T> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("BookFile").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct Number(u64);

    impl Spill for Number {
        fn encode(&self, out: &mut Vec<u8>) {
            put_u64(out, self.0);
        }

        fn decode(input: &mut &[u8]) -> Result<Self> {
            Ok(Self(get_u64(input)?))
        }
    }

    impl Entry for Number {
        fn encode_following(&self, previous: Option<&Self>, out: &mut Vec<u8>) {
            put_u64(out, self.0 - previous.map_or(0, |previous| previous.0));
        }

        fn decode_following(previous: Option<&Self>, input: &mut &[u8]) -> Result<Self> {
            Ok(Self(
                get_u64(input)? + previous.map_or(0, |previous| previous.0),
            ))
        }
    }

    #[test]
    fn reads_items_back_by_position_and_in_order() {
        let dir = TempDir::new("book");
        let scratch = Scratch::create(dir.join("scratch")).expect("scratch");
        let mut book = Book::create(&scratch, "book").expect("book");
        let count = CHUNK_ITEMS as u64 * 3 + 5;
        for value in 0..count {
            assert_eq!(book.push(Number(value * 7)).expect("push"), value);
        }
        let book = book.finish().expect("finish");
        let positions = [count - 1, 0, 1, CHUNK_ITEMS as u64, 0];
        let lookup = book.lookup(positions.to_vec()).expect("lookup");
        for at in positions {
            assert_eq!(lookup.get(at).expect("pick"), &Number(at * 7));
        }
        assert!(matches!(
            book.lookup(vec![count + CHUNK_ITEMS as u64]),
            Err(Error::Decode("book position is past its end"))
        ));
        let short = book.lookup(vec![count]).expect("the last chunk exists");
        assert!(matches!(
            short.get(count),
            Err(Error::Decode("book position is past its chunk"))
        ));
        assert!(matches!(
            lookup.get(2),
            Err(Error::Decode("book position is past its chunk"))
        ));
        let mut all = Vec::new();
        let mut mapped_positions = Vec::new();
        book.map_items(
            |at, item| (at, item),
            |(at, item)| {
                mapped_positions.push(at);
                all.push(item);
                Ok(())
            },
        )
        .expect("items");
        assert_eq!(mapped_positions, (0..count).collect::<Vec<_>>());
        assert_eq!(
            all,
            (0..count)
                .map(|value| Number(value * 7))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn traversal_reports_a_later_bad_chunk_after_earlier_rows() {
        let dir = TempDir::new("book-traversal");
        let scratch = Scratch::create(dir.join("scratch")).expect("scratch");
        let mut spool = IndexedSpool::create(&scratch, "book").expect("book");
        for items in [
            vec![Number(3), Number(8)],
            vec![Number(13)],
            vec![Number(21); CHUNK_ITEMS + 1],
        ] {
            spool.write(&Chunk(items)).expect("chunk");
        }
        let book = BookFile {
            file: spool.finish().expect("book"),
        };
        let mut rows = Vec::new();
        let error = book
            .map_items(
                |at, Number(value)| (at, value),
                |row| {
                    rows.push(row);
                    Ok(())
                },
            )
            .expect_err("the final chunk is invalid");
        assert!(matches!(
            error,
            Error::Decode("book chunk holds too many items")
        ));
        assert_eq!(rows, [(0, 3), (1, 8), (2, 13)]);

        let error = book
            .map_items(
                |at, Number(value)| (at, value),
                |_| Err(Error::Decode("reader stopped at the first row")),
            )
            .expect_err("the reader stopped before the invalid chunk");
        assert!(matches!(
            error,
            Error::Decode("reader stopped at the first row")
        ));
    }
}
