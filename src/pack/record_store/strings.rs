use std::io::Write;

use crate::{
    container::Bytes,
    error::{Error, Result},
    util::codec::{get_u8, get_u64, put_u64, read_u64_le},
};

pub(super) const BUCKET: u64 = 8;
const SHARED_PREFIX_CAP: usize = u8::MAX as usize;
const ESCAPE: u8 = u8::MAX;
const MAX_SYMBOLS: usize = 255;
const MAX_SYMBOL_BYTES: u8 = 8;
pub(super) const TRAINING_SAMPLES: u64 = 200_000;

#[derive(Debug)]
struct Symbols {
    symbols: [[u8; 8]; 256],
    lengths: [u8; 256],
}

#[derive(Debug, Clone)]
pub(super) struct Table {
    bytes: Bytes,
    count: u64,
    symbols: std::sync::Arc<Symbols>,
    data_start: usize,
    directory_start: usize,
}

impl Table {
    pub(super) fn open(bytes: Bytes) -> Result<Self> {
        let truncated = || Error::Decode("string table is truncated");
        let count = read_u64_le(&bytes, 0).ok_or_else(truncated)?;
        let symbol_count = usize::from(*bytes.get(8).ok_or_else(truncated)?);
        if symbol_count > MAX_SYMBOLS {
            return Err(Error::Decode("string table has too many symbols"));
        }
        let symbols_start = 9;
        let lengths_start = symbols_start + symbol_count * 8;
        let data_start = lengths_start + symbol_count;
        let raw = bytes
            .get(symbols_start..lengths_start)
            .ok_or_else(truncated)?;
        let stored = bytes.get(lengths_start..data_start).ok_or_else(truncated)?;
        if stored
            .iter()
            .any(|length| *length == 0 || *length > MAX_SYMBOL_BYTES)
        {
            return Err(Error::Decode("string table has an invalid symbol"));
        }
        let mut symbols = [[0; 8]; 256];
        let mut lengths = [0; 256];
        symbols[..symbol_count].copy_from_slice(raw.as_chunks::<8>().0);
        lengths[..symbol_count].copy_from_slice(stored);
        let directory_bytes = count
            .div_ceil(BUCKET)
            .checked_add(1)
            .and_then(|entries| entries.checked_mul(8))
            .and_then(|bytes| usize::try_from(bytes).ok())
            .ok_or_else(truncated)?;
        let directory_start = bytes
            .len()
            .checked_sub(directory_bytes)
            .filter(|start| *start >= data_start)
            .ok_or_else(truncated)?;
        let table = Self {
            count,
            symbols: std::sync::Arc::new(Symbols { symbols, lengths }),
            data_start,
            directory_start,
            bytes,
        };
        let data_len = (directory_start - data_start) as u64;
        let last = count.div_ceil(BUCKET);
        if table.offset(0)? != 0 || table.offset(last)? != data_len {
            return Err(Error::Inconsistent(
                "string table does not match its directory".into(),
            ));
        }
        Ok(table)
    }

    fn bucket(&self, id: u32) -> Result<&[u8]> {
        let id = u64::from(id);
        if id >= self.count {
            return Err(Error::IdOutOfRange { what: "string", id });
        }
        let bucket = id / BUCKET;
        let range = |offset: u64| {
            usize::try_from(offset)
                .ok()
                .and_then(|offset| offset.checked_add(self.data_start))
                .filter(|at| *at <= self.directory_start)
                .ok_or(Error::Decode("string offsets are out of range"))
        };
        let start = range(self.offset(bucket)?)?;
        let end = range(self.offset(bucket + 1)?)?;
        self.bytes
            .get(start..end)
            .ok_or(Error::Decode("string offsets are out of range"))
    }

    fn offset(&self, bucket: u64) -> Result<u64> {
        let at = usize::try_from(bucket)
            .ok()
            .and_then(|bucket| bucket.checked_mul(8))
            .and_then(|at| at.checked_add(self.directory_start))
            .ok_or(Error::Decode("string bucket is out of range"))?;
        read_u64_le(&self.bytes, at).ok_or(Error::Decode("string bucket is out of range"))
    }

    pub(super) fn get(&self, id: u32) -> Result<String> {
        let mut input = self.bucket(id)?;
        let target = usize::try_from(u64::from(id) % BUCKET)?;
        let mut entries = [(0usize, &[][..]); BUCKET as usize];
        for (position, entry) in entries.iter_mut().enumerate().take(target + 1) {
            let shared = if position == 0 {
                0
            } else {
                usize::from(get_u8(&mut input)?)
            };
            let len = usize::try_from(get_u64(&mut input)?)?;
            let (codes, rest) = input
                .split_at_checked(len)
                .ok_or(Error::Decode("string table is truncated"))?;
            *entry = (shared, codes);
            input = rest;
        }
        let mut wanted = [usize::MAX; BUCKET as usize];
        for position in (0..target).rev() {
            wanted[position] = wanted[position + 1].min(entries[position + 1].0);
        }
        let room = entries
            .iter()
            .take(target + 1)
            .map(|(shared, codes)| shared + codes.len() * 8)
            .max()
            .unwrap_or(0);
        let mut text = vec![0; room];
        let mut valid = 0;
        for ((shared, codes), want) in entries.iter().zip(wanted).take(target + 1) {
            if want <= *shared {
                continue;
            }
            if valid < *shared {
                return Err(Error::Decode("a string shares more than the one before"));
            }
            valid = self.decode(codes, &mut text, *shared, want)?;
        }
        text.truncate(valid);
        String::from_utf8(text).map_err(|_| Error::Decode("string table entry is not valid UTF-8"))
    }

    fn decode(&self, codes: &[u8], out: &mut [u8], mut at: usize, want: usize) -> Result<usize> {
        let symbols = &*self.symbols;
        let mut codes = codes.iter();
        while at < want
            && let Some(&code) = codes.next()
        {
            if code == ESCAPE {
                let literal = codes
                    .next()
                    .ok_or(Error::Decode("a compressed string ends in an escape"))?;
                *out.get_mut(at).ok_or_else(overrun)? = *literal;
                at += 1;
                continue;
            }
            let length = usize::from(symbols.lengths[usize::from(code)]);
            if length == 0 {
                return Err(Error::Decode("a compressed string names no symbol"));
            }
            *out.get_mut(at..)
                .and_then(<[u8]>::first_chunk_mut::<8>)
                .ok_or_else(overrun)? = symbols.symbols[usize::from(code)];
            at += length;
        }
        Ok(at.min(want))
    }
}

fn overrun() -> Error {
    Error::Decode("a compressed string overruns")
}

pub(super) fn shared_prefix(before: &[u8], text: &[u8]) -> usize {
    before
        .iter()
        .zip(text)
        .take_while(|(left, right)| left == right)
        .count()
        .min(SHARED_PREFIX_CAP)
}

#[derive(Debug, Default)]
pub(super) struct Sampler {
    step: u64,
    seen: u64,
    samples: Vec<Vec<u8>>,
    previous: Vec<u8>,
}

impl Sampler {
    pub(super) fn new(expected: u64) -> Self {
        Self {
            step: (expected / TRAINING_SAMPLES).max(1),
            ..Self::default()
        }
    }

    pub(super) fn push(&mut self, text: &[u8]) {
        let shared = if self.seen.is_multiple_of(BUCKET) {
            0
        } else {
            shared_prefix(&self.previous, text)
        };
        if self.seen.is_multiple_of(self.step) {
            self.samples.push(text[shared..].to_vec());
        }
        self.previous.clear();
        self.previous.extend_from_slice(text);
        self.seen += 1;
    }

    pub(super) fn train(self) -> fsst::Compressor {
        let samples: Vec<&[u8]> = self.samples.iter().map(Vec::as_slice).collect();
        fsst::Compressor::train(&samples)
    }
}

pub(super) struct Encoder<W, D> {
    compressor: fsst::Compressor,
    data: W,
    directory: D,
    written: u64,
    count: u64,
    previous: Vec<u8>,
    entry: Vec<u8>,
}

impl<W, D> std::fmt::Debug for Encoder<W, D> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Encoder")
            .field("count", &self.count)
            .field("written", &self.written)
            .finish_non_exhaustive()
    }
}

pub(super) fn header(compressor: &fsst::Compressor, count: u64) -> Vec<u8> {
    let symbols = compressor.symbol_table();
    let lengths = compressor.symbol_lengths();
    let mut out = Vec::with_capacity(9 + symbols.len() * 9);
    out.extend_from_slice(&count.to_le_bytes());
    out.push(symbols.len() as u8);
    for symbol in symbols {
        out.extend_from_slice(&symbol.to_u64().to_le_bytes());
    }
    out.extend_from_slice(lengths);
    out
}

impl<W: Write, D: Write> Encoder<W, D> {
    pub(super) fn new(compressor: fsst::Compressor, data: W, directory: D) -> Self {
        Self {
            compressor,
            data,
            directory,
            written: 0,
            count: 0,
            previous: Vec::new(),
            entry: Vec::new(),
        }
    }

    pub(super) fn push(&mut self, text: &[u8]) -> Result<()> {
        self.entry.clear();
        if self.count.is_multiple_of(BUCKET) {
            self.directory.write_all(&self.written.to_le_bytes())?;
            self.previous.clear();
        } else {
            let shared = shared_prefix(&self.previous, text);
            self.entry.push(shared as u8);
            self.previous.truncate(shared);
        }
        let shared = self.previous.len();
        let codes = self.compressor.compress(&text[shared..]);
        put_u64(&mut self.entry, codes.len() as u64);
        self.entry.extend_from_slice(&codes);
        self.data.write_all(&self.entry)?;
        self.written += self.entry.len() as u64;
        self.count += 1;
        self.previous.clear();
        self.previous.extend_from_slice(text);
        Ok(())
    }

    pub(super) fn finish(mut self) -> Result<(W, D, u64)> {
        self.directory.write_all(&self.written.to_le_bytes())?;
        Ok((self.data, self.directory, self.count))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{container, test_support::TempDir};

    fn table(strings: &[&str]) -> Table {
        let mut sampler = Sampler::new(strings.len() as u64);
        for text in strings {
            sampler.push(text.as_bytes());
        }
        let compressor = sampler.train();
        let head = header(&compressor, strings.len() as u64);
        let mut encoder = Encoder::new(compressor, Vec::new(), Vec::new());
        for text in strings {
            encoder.push(text.as_bytes()).expect("push");
        }
        let (data, directory, count) = encoder.finish().expect("finish");
        assert_eq!(count, strings.len() as u64);
        let root = TempDir::new("string-table");
        let path = root.join("pack.ogp");
        let mut pack = container::Writer::create(&path).expect("pack");
        pack.add("strings", 1, &[head, data, directory].concat())
            .expect("section");
        pack.finish().expect("pack finish");
        let container = container::Container::open(&path).expect("open");
        Table::open(container.section("strings", 1).expect("section")).expect("table")
    }

    #[test]
    fn front_coded_buckets_read_back_every_string() {
        let mut strings: Vec<String> = (0..100)
            .map(|index| format!("Rue de la Paix {index:03}"))
            .collect();
        strings.extend([
            String::new(),
            "Ålborg".into(),
            "東京都".into(),
            "東京駅".into(),
        ]);
        strings.push("x".repeat(300));
        strings.push(format!("{}y", "x".repeat(300)));
        strings.sort();
        let refs: Vec<&str> = strings.iter().map(String::as_str).collect();
        let table = table(&refs);
        assert_eq!(table.count, strings.len() as u64);
        for (id, text) in strings.iter().enumerate() {
            assert_eq!(&table.get(id as u32).expect("string"), text, "string {id}");
        }
        assert!(table.get(strings.len() as u32).is_err());
    }

    #[test]
    fn bucket_edges_and_an_empty_table_read_back() {
        for count in [0, 1, 15, 16, 17, 32, 33] {
            let strings: Vec<String> = (0..count).map(|index| format!("{index:04}")).collect();
            let refs: Vec<&str> = strings.iter().map(String::as_str).collect();
            let table = table(&refs);
            for (id, text) in strings.iter().enumerate() {
                assert_eq!(&table.get(id as u32).expect("string"), text);
            }
            assert!(table.get(count).is_err());
        }
    }

    #[test]
    fn a_compressed_string_cannot_name_a_missing_symbol() {
        let table = table(&["only"]);
        let mut out = [0; 16];
        assert!(table.decode(&[ESCAPE], &mut out, 0, usize::MAX).is_err());
        assert!(table.decode(&[254], &mut out, 0, usize::MAX).is_err());
        let end = table
            .decode(&[ESCAPE, b'a'], &mut out, 0, usize::MAX)
            .expect("literal");
        assert_eq!(&out[..end], b"a");
    }
}
