use std::sync::Arc;

use rayon::prelude::*;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};

use crate::{
    error::{Error, Result},
    extsort::{IndexedSpool, IndexedSpoolFile, IndexedSpoolReader, IndexedState, Scratch, Spill},
    memory::MemoryBudget,
    util::{
        codec::{get_u64, put_u64},
        ordered::map_in_order,
    },
};

const CHUNK_ITEMS: usize = 64;
const CHUNKS_PER_TASK: usize = 16;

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
            parts: vec![Part {
                start: 0,
                items: self.len,
                file: self.spool.finish()?,
            }],
        })
    }
}

pub(crate) struct BookFile<T> {
    parts: Vec<Part<T>>,
}

struct Part<T> {
    start: u64,
    items: u64,
    file: IndexedSpoolFile<Chunk<T>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BookState {
    parts: Vec<PartState>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PartState {
    items: u64,
    file: IndexedState,
}

impl<T> BookFile<T> {
    pub(crate) fn join(books: impl IntoIterator<Item = Self>) -> Self {
        Self::of(
            books
                .into_iter()
                .flat_map(|book| book.parts)
                .map(|part| (part.items, part.file)),
        )
    }

    fn of(files: impl IntoIterator<Item = (u64, IndexedSpoolFile<Chunk<T>>)>) -> Self {
        let mut start = 0;
        Self {
            parts: files
                .into_iter()
                .map(|(items, file)| {
                    let part = Part { start, items, file };
                    start += items;
                    part
                })
                .collect(),
        }
    }

    pub(crate) fn bytes(&self) -> u64 {
        self.parts.iter().map(|part| part.file.bytes()).sum()
    }

    pub(crate) fn use_positioned_reads(&mut self, memory: &Arc<MemoryBudget>) {
        for part in &mut self.parts {
            part.file.use_positioned_reads(memory);
        }
    }

    pub(crate) fn state(&mut self, scratch: &Arc<Scratch>) -> Result<BookState> {
        let parts = self
            .parts
            .iter_mut()
            .map(|part| {
                Ok(PartState {
                    items: part.items,
                    file: part.file.state(scratch)?,
                })
            })
            .collect::<Result<_>>()?;
        Ok(BookState { parts })
    }

    pub(crate) fn files(&self) -> Vec<std::path::PathBuf> {
        self.parts
            .iter()
            .flat_map(|part| part.file.files())
            .collect()
    }

    pub(crate) fn restore(scratch: &Arc<Scratch>, state: &BookState) -> Result<Self> {
        let files = state
            .parts
            .iter()
            .map(|part| Ok((part.items, IndexedSpoolFile::restore(scratch, &part.file)?)))
            .collect::<Result<Vec<_>>>()?;
        Ok(Self::of(files))
    }

    fn chunk_of(&self, at: u64) -> (usize, u64) {
        let part = self
            .parts
            .partition_point(|part| part.start <= at)
            .saturating_sub(1);
        let start = self.parts.get(part).map_or(0, |part| part.start);
        (part, (at - start) / CHUNK_ITEMS as u64)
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

impl<T: Entry + Send + Sync> BookFile<T> {
    pub(crate) fn lookup(&self, mut positions: Vec<u64>) -> Result<Lookup<T>> {
        positions.sort_unstable();
        positions.dedup();
        let same_chunk = |left: &u64, right: &u64| self.chunk_of(*left) == self.chunk_of(*right);
        let rows = positions
            .par_chunk_by(same_chunk)
            .map_init(
                || None,
                |reader, requested| self.lookup_chunk(reader, requested),
            )
            .collect::<Result<Vec<_>>>();
        let rows = match rows {
            Err(Error::OutOfResources(_)) => positions
                .chunk_by(same_chunk)
                .map(|requested| self.lookup_chunk(&mut None, requested))
                .collect::<Result<Vec<_>>>()?,
            rows => rows?,
        };
        Ok(Lookup(rows.into_iter().flatten().collect()))
    }

    fn lookup_chunk<'a>(
        &'a self,
        reader: &mut Option<(usize, IndexedSpoolReader<'a, Chunk<T>>)>,
        requested: &[u64],
    ) -> Result<Vec<(u64, T)>> {
        let (at_part, index) = self.chunk_of(requested[0]);
        let past_end = Error::Decode("book position is past its end");
        let Some(part) = self.parts.get(at_part) else {
            return Err(past_end);
        };
        let Some(chunk) = usize::try_from(index)
            .ok()
            .filter(|&chunk| chunk < part.file.len())
        else {
            return Err(past_end);
        };
        if reader.as_ref().is_some_and(|(open, _)| *open != at_part) {
            *reader = None;
        }
        let (_, reader) = reader.get_or_insert_with(|| (at_part, part.file.reader()));
        let items = reader.get(chunk)?.0;
        let start = part.start + index * CHUNK_ITEMS as u64;
        let mut requested = requested.iter().copied().peekable();
        Ok(items
            .into_iter()
            .zip(start..)
            .filter_map(|(item, at)| requested.next_if_eq(&at).map(|at| (at, item)))
            .collect())
    }

    pub(crate) fn map_items<R: Send>(
        &self,
        map: impl Fn(u64, T) -> R + Sync,
        mut take: impl FnMut(R) -> Result<()>,
    ) -> Result<()> {
        map_in_order(
            self.parts.iter().flat_map(|part| {
                (0..part.file.len())
                    .step_by(CHUNKS_PER_TASK)
                    .map(move |first| (part, first))
            }),
            |(part, first)| part.map_chunks(first, &map),
            |mapped| mapped.into_iter().try_for_each(&mut take),
        )
    }
}

impl<T: Entry> Part<T> {
    fn map_chunks<R>(&self, first: usize, map: &impl Fn(u64, T) -> R) -> Result<Vec<R>> {
        let mut reader = self.file.reader();
        let mut mapped = Vec::with_capacity(CHUNKS_PER_TASK * CHUNK_ITEMS);
        for index in first..(first + CHUNKS_PER_TASK).min(self.file.len()) {
            let items = reader.get(index)?.0;
            let offset = u64::try_from(index * CHUNK_ITEMS)?;
            if items.len() as u64 != self.items.saturating_sub(offset).min(CHUNK_ITEMS as u64) {
                return Err(Error::Decode("a book chunk holds the wrong count of items"));
            }
            mapped.extend(
                items
                    .into_iter()
                    .zip(self.start + offset..)
                    .map(|(item, at)| map(at, item)),
            );
        }
        Ok(mapped)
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
    fn joined_books_number_their_items_as_one() {
        let dir = TempDir::new("book-joined");
        let scratch = Scratch::create(dir.join("scratch")).expect("scratch");
        let chunk = CHUNK_ITEMS as u64;
        let counts = [chunk + 6, 0, 1, 20 * chunk, 3];
        let total = counts.iter().sum::<u64>();
        let mut value = 0;
        let mut joined = BookFile::join(counts.map(|count| {
            let mut book = Book::create(&scratch, "book").expect("book");
            for _ in 0..count {
                book.push(Number(value * 7)).expect("push");
                value += 1;
            }
            book.finish().expect("finish")
        }));
        let state = joined.state(&scratch).expect("state");
        let restored = BookFile::restore(&scratch, &state).expect("restore");
        let mut positioned = BookFile::restore(&scratch, &state).expect("restore");
        positioned.use_positioned_reads(&MemoryBudget::unlimited());
        for book in [&joined, &restored, &positioned] {
            let mut read = Vec::new();
            book.map_items(
                |at, Number(value)| (at, value),
                |row| {
                    read.push(row);
                    Ok(())
                },
            )
            .expect("items");
            assert_eq!(read, (0..total).map(|at| (at, at * 7)).collect::<Vec<_>>());
            let lookup = book.lookup((0..total).rev().collect()).expect("lookup");
            for at in 0..total {
                assert_eq!(lookup.get(at).expect("item"), &Number(at * 7));
            }
            assert!(matches!(
                book.lookup(vec![total + chunk]),
                Err(Error::Decode("book position is past its end"))
            ));
        }
        assert!(matches!(
            BookFile::<Number>::join([]).lookup(vec![0]),
            Err(Error::Decode("book position is past its end"))
        ));
    }

    #[test]
    fn positioned_lookup_reads_the_requested_rows_across_chunks() {
        let dir = TempDir::new("book-positioned");
        let scratch = Scratch::create(dir.join("scratch")).expect("scratch");
        let mut book = Book::create(&scratch, "book").expect("book");
        let boundary = CHUNK_ITEMS as u64;
        let last = 2 * boundary + 2;
        for at in 0..=last {
            book.push(Number(at * 7)).expect("write book");
        }
        let mut book = book.finish().expect("finish");
        book.use_positioned_reads(&MemoryBudget::unlimited());
        let positions = [last, boundary, 0, boundary + 2, boundary];
        let lookup = book.lookup(positions.to_vec()).expect("lookup");
        let values = positions.map(|at| lookup.get(at).expect("requested row").0);
        assert_eq!(values, positions.map(|at| at * 7));
        assert!(matches!(
            lookup.get(boundary + 1),
            Err(Error::Decode("book position is past its chunk"))
        ));
    }

    #[test]
    fn positioned_lookup_reuses_headroom_for_large_chunks() {
        const PADDING: usize = 32 << 10;

        struct Padded(u64);

        impl Spill for Padded {
            fn encode(&self, out: &mut Vec<u8>) {
                out.extend_from_slice(&self.0.to_le_bytes());
                out.resize(out.len() + PADDING, 0);
            }

            fn decode(input: &mut &[u8]) -> Result<Self> {
                let (value, rest) = input
                    .split_at_checked(8 + PADDING)
                    .ok_or(Error::Decode("padded address is truncated"))?;
                *input = rest;
                Ok(Self(u64::from_le_bytes(
                    value[..8].try_into().expect("eight bytes"),
                )))
            }
        }

        impl Entry for Padded {}

        let dir = TempDir::new("book-positioned-contention");
        let scratch = Scratch::create(dir.join("scratch")).expect("scratch");
        let mut book = Book::create(&scratch, "book").expect("book");
        for at in 0..4 * CHUNK_ITEMS {
            book.push(Padded(at as u64)).expect("write book");
        }
        let mut book = book.finish().expect("finish");
        let budget = MemoryBudget::new(1_600_000);
        book.use_positioned_reads(&budget);

        let mut held = book.parts[0].file.reader();
        let mut waiting = book.parts[0].file.reader();
        assert_eq!(held.get(0).expect("first chunk").0[0].0, 0);
        assert!(matches!(waiting.get(1), Err(Error::OutOfResources(_))));
        drop(held);
        assert_eq!(
            waiting.get(1).expect("second chunk with headroom").0[0].0,
            CHUNK_ITEMS as u64
        );
        drop(waiting);

        let positions =
            [0, 1, CHUNK_ITEMS, 2 * CHUNK_ITEMS, 4 * CHUNK_ITEMS - 1].map(|at| at as u64);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .expect("build pool");
        let lookup = pool
            .install(|| book.lookup(positions.to_vec()))
            .expect("large chunks fit in turn");
        assert_eq!(
            positions.map(|at| lookup.get(at).expect("requested row").0),
            positions
        );
        let _held = crate::memory::Reservation::forced(&budget, budget.limit());
        assert!(matches!(
            pool.install(|| book.lookup(positions.to_vec())),
            Err(Error::OutOfResources(_))
        ));
    }

    #[test]
    fn traversal_reports_a_later_bad_chunk_after_earlier_rows() {
        let dir = TempDir::new("book-traversal");
        let scratch = Scratch::create(dir.join("scratch")).expect("scratch");
        let book = BookFile::of(
            [
                vec![Number(3), Number(8)],
                vec![Number(13)],
                vec![Number(21); CHUNK_ITEMS + 1],
            ]
            .map(|items| {
                let count = items.len() as u64;
                let mut spool = IndexedSpool::create(&scratch, "book").expect("book");
                spool.write(&Chunk(items)).expect("chunk");
                (count, spool.finish().expect("part"))
            }),
        );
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
