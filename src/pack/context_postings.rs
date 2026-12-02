use std::{io::Write, path::Path};

use rustc_hash::FxHashMap;
use tantivy::{
    DocId, Searcher, SegmentReader, TERMINATED,
    directory::{Directory, ManagedDirectory, MmapDirectory, TerminatingWrite, footer::Footer},
    index::SegmentId,
    schema::{Field, IndexRecordOption},
};
use tantivy_fst::{Automaton, IntoStreamer, Map, MapBuilder, Streamer, raw::Fst};

use crate::{
    container::{self, Bytes},
    error::{Error, Result},
};

pub const TERMS_SECTION: &str = "text_context/terms";
pub const POSTINGS_SECTION: &str = "text_context/postings";
pub const CONTEXT_POSTINGS_VERSION: u32 = 1;

const INLINE: u64 = 1 << 63;
const INLINE_FREQ_LIMIT: u32 = 1 << 31;
const SEGMENT_ID_BYTES: usize = 32;
const HEADER_BYTES: usize = 1 + SEGMENT_ID_BYTES + 4 + 8;
const DELTAS: u64 = 0;
const ROARING: u64 = 1;
const DELTAS_CAP: usize = 1 << 16;
const NO_RUN_COOKIE: u32 = 12346;
const RUN_COOKIE: u32 = 12347;
const NO_OFFSET_THRESHOLD: usize = 4;
const BITMAP_WORDS: usize = 1024;
const BITMAP_BYTES: usize = BITMAP_WORDS * 8;
const ARRAY_LIMIT: usize = 4096;

pub(crate) struct Built {
    pub(crate) terms: Vec<u8>,
    pub(crate) postings: Vec<u8>,
}

pub(crate) fn build(segment: Option<&SegmentReader>, field: Field) -> Result<Built> {
    let mut postings = Vec::with_capacity(HEADER_BYTES);
    let mut terms = MapBuilder::memory();
    let Some(segment) = segment else {
        postings.resize(HEADER_BYTES, 0);
        return Ok(Built {
            terms: terms.into_inner().map_err(|error| fst_error(&error))?,
            postings,
        });
    };
    let index = segment.inverted_index(field)?;
    let id = segment.segment_id().uuid_string();
    if id.len() != SEGMENT_ID_BYTES {
        return Err(Error::Inconsistent(format!(
            "segment id {id} is not {SEGMENT_ID_BYTES} characters"
        )));
    }
    postings.push(1);
    postings.extend_from_slice(id.as_bytes());
    postings.extend_from_slice(&segment.max_doc().to_le_bytes());
    postings.extend_from_slice(&index.total_num_tokens().to_le_bytes());
    let mut lists = Lists::default();
    let mut list = List::default();
    let mut stream = index.terms().stream()?;
    while stream.advance() {
        let mut block = index
            .read_block_postings_from_terminfo(stream.value(), IndexRecordOption::WithFreqs)?;
        list.clear();
        loop {
            let docs = block.docs();
            if docs.is_empty() {
                break;
            }
            let freqs = block.freqs();
            for (at, &doc) in docs.iter().enumerate() {
                list.push(doc, freqs.get(at).copied().unwrap_or(1));
            }
            block.advance();
        }
        let value = lists.add(&mut postings, &mut list)?;
        terms
            .insert(stream.key(), value)
            .map_err(|error| fst_error(&error))?;
    }
    Ok(Built {
        terms: terms.into_inner().map_err(|error| fst_error(&error))?,
        postings,
    })
}

fn fst_error(error: &tantivy_fst::Error) -> Error {
    Error::Inconsistent(format!("area word terms: {error}"))
}

#[derive(Default)]
struct List {
    first: Option<(DocId, u32)>,
    len: u64,
    last: DocId,
    bitmap: BitmapWriter,
    deltas: Vec<u8>,
    deltas_full: bool,
    exceptions: Vec<(DocId, u32)>,
    record: Vec<u8>,
    roaring: Vec<u8>,
}

impl List {
    fn clear(&mut self) {
        self.first = None;
        self.len = 0;
        self.last = 0;
        self.bitmap.clear();
        self.deltas.clear();
        self.deltas_full = false;
        self.exceptions.clear();
    }

    fn push(&mut self, doc: DocId, freq: u32) {
        if self.len == 0 {
            self.first = Some((doc, freq));
            write_varint(&mut self.deltas, u64::from(doc));
        } else if !self.deltas_full {
            write_varint(&mut self.deltas, u64::from(doc.wrapping_sub(self.last)));
            if self.deltas.len() > DELTAS_CAP {
                self.deltas_full = true;
                self.deltas.clear();
            }
        }
        self.len += 1;
        self.last = doc;
        if freq != 1 {
            self.exceptions.push((doc, freq));
        }
        self.bitmap.push(doc);
    }

    fn encode(&mut self) -> Result<Option<u64>> {
        if let (1, Some((doc, freq))) = (self.len, self.first)
            && freq < INLINE_FREQ_LIMIT
        {
            return Ok(Some(INLINE | (u64::from(freq) << 32) | u64::from(doc)));
        }
        self.roaring.clear();
        self.bitmap.finish(&mut self.roaring)?;
        let kind = if !self.deltas_full && self.deltas.len() <= self.roaring.len() {
            DELTAS
        } else {
            ROARING
        };
        self.record.clear();
        write_varint(&mut self.record, (self.len << 1) | kind);
        write_varint(&mut self.record, u64::try_from(self.exceptions.len())?);
        let mut previous = 0;
        for &(doc, freq) in &self.exceptions {
            write_varint(&mut self.record, u64::from(doc - previous));
            write_varint(&mut self.record, u64::from(freq));
            previous = doc;
        }
        if kind == DELTAS {
            self.record.extend_from_slice(&self.deltas);
        } else {
            write_varint(&mut self.record, u64::try_from(self.roaring.len())?);
            self.record.extend_from_slice(&self.roaring);
        }
        Ok(None)
    }
}

#[derive(Default)]
struct BitmapWriter {
    key: Option<u16>,
    values: Vec<u16>,
    descriptions: Vec<(u16, u16, bool)>,
    body: Vec<u8>,
    ends: Vec<usize>,
}

impl BitmapWriter {
    fn clear(&mut self) {
        self.key = None;
        self.values.clear();
        self.descriptions.clear();
        self.body.clear();
        self.ends.clear();
    }

    fn push(&mut self, doc: DocId) {
        let key = (doc >> 16) as u16;
        if self.key != Some(key) {
            self.flush();
            self.key = Some(key);
        }
        self.values.push(doc as u16);
    }

    fn flush(&mut self) {
        let Some(key) = self.key else {
            return;
        };
        let card = self.values.len();
        if card == 0 {
            return;
        }
        let mut runs = Vec::new();
        let mut start = self.values[0];
        let mut last = start;
        for &value in &self.values[1..] {
            if u32::from(value) != u32::from(last) + 1 {
                runs.push((start, last - start));
                start = value;
            }
            last = value;
        }
        runs.push((start, last - start));
        let plain = if card <= ARRAY_LIMIT {
            2 * card
        } else {
            BITMAP_BYTES
        };
        let run = 2 + 4 * runs.len() < plain;
        if run {
            self.body
                .extend_from_slice(&(runs.len() as u16).to_le_bytes());
            for (start, length) in runs {
                self.body.extend_from_slice(&start.to_le_bytes());
                self.body.extend_from_slice(&length.to_le_bytes());
            }
        } else if card <= ARRAY_LIMIT {
            for value in &self.values {
                self.body.extend_from_slice(&value.to_le_bytes());
            }
        } else {
            let mut words = [0u64; BITMAP_WORDS];
            for &value in &self.values {
                words[usize::from(value / 64)] |= 1 << (value % 64);
            }
            for word in words {
                self.body.extend_from_slice(&word.to_le_bytes());
            }
        }
        self.descriptions.push((key, (card - 1) as u16, run));
        self.ends.push(self.body.len());
        self.values.clear();
    }

    fn finish(&mut self, out: &mut Vec<u8>) -> Result<()> {
        self.flush();
        let origin = out.len();
        let size = self.descriptions.len();
        let has_runs = self.descriptions.iter().any(|&(_, _, run)| run);
        if has_runs {
            let last = u32::try_from(size.saturating_sub(1))?;
            out.extend_from_slice(&(RUN_COOKIE | (last << 16)).to_le_bytes());
            let mut flags = vec![0u8; size.div_ceil(8)];
            for (index, &(_, _, run)) in self.descriptions.iter().enumerate() {
                if run {
                    flags[index / 8] |= 1 << (index % 8);
                }
            }
            out.extend_from_slice(&flags);
        } else {
            out.extend_from_slice(&NO_RUN_COOKIE.to_le_bytes());
            out.extend_from_slice(&u32::try_from(size)?.to_le_bytes());
        }
        for &(key, card, _) in &self.descriptions {
            out.extend_from_slice(&key.to_le_bytes());
            out.extend_from_slice(&card.to_le_bytes());
        }
        if !has_runs || size >= NO_OFFSET_THRESHOLD {
            let first = out.len() - origin + 4 * size;
            let mut start = 0;
            for &end in &self.ends {
                out.extend_from_slice(&u32::try_from(first + start)?.to_le_bytes());
                start = end;
            }
        }
        out.extend_from_slice(&self.body);
        Ok(())
    }
}

#[derive(Default)]
struct Lists {
    stored: FxHashMap<u64, Vec<(usize, usize)>>,
}

impl Lists {
    fn add(&mut self, postings: &mut Vec<u8>, list: &mut List) -> Result<u64> {
        if let Some(inline) = list.encode()? {
            return Ok(inline);
        }
        let record = &list.record;
        let hash = hash_bytes(record);
        let held = self.stored.entry(hash).or_default();
        let start = match held
            .iter()
            .find(|&&(start, len)| postings.get(start..start + len) == Some(record.as_slice()))
        {
            Some(&(start, _)) => start,
            None => {
                let start = postings.len();
                postings.extend_from_slice(record);
                held.push((start, record.len()));
                start
            }
        };
        Ok(u64::try_from(start - HEADER_BYTES)?)
    }
}

fn hash_bytes(bytes: &[u8]) -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = rustc_hash::FxBuildHasher.build_hasher();
    hasher.write(bytes);
    hasher.finish()
}

fn write_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn read_varint(bytes: &[u8], at: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    let mut shift = 0u32;
    loop {
        let byte = *bytes.get(*at)?;
        *at += 1;
        value |= u64::from(byte & 0x7f).checked_shl(shift)?;
        if byte & 0x80 == 0 {
            return Some(value);
        }
        shift += 7;
        if shift > 63 {
            return None;
        }
    }
}

pub(crate) fn drop_field(
    source: &MmapDirectory,
    target: &ManagedDirectory,
    file: &Path,
    field: Field,
) -> Result<()> {
    let opened = source
        .open_read(file)
        .map_err(|error| Error::Inconsistent(format!("text index file: {error}")))?;
    let (_, body) = Footer::extract_footer(opened)?;
    let body = body.read_bytes()?;
    let parts = composite_parts(body.as_slice())?;
    let mut write = target
        .open_write(file)
        .map_err(|error| Error::Inconsistent(format!("text index file: {error}")))?;
    let mut table = Vec::new();
    let mut kept = 0usize;
    let mut written = 0u64;
    let mut previous = 0u64;
    for part in parts.iter().filter(|part| part.field != field.field_id()) {
        kept += 1;
        write_vint(&mut table, written - previous);
        table.extend_from_slice(part.address);
        previous = written;
        let data = &body.as_slice()[part.data.clone()];
        write.write_all(data)?;
        written += u64::try_from(data.len())?;
    }
    let mut footer = Vec::new();
    write_vint(&mut footer, u64::try_from(kept)?);
    footer.extend_from_slice(&table);
    write.write_all(&footer)?;
    write.write_all(&u32::try_from(footer.len())?.to_le_bytes())?;
    write.terminate()?;
    Ok(())
}

struct CompositePart<'a> {
    field: u32,
    address: &'a [u8],
    data: std::ops::Range<usize>,
}

fn composite_parts(body: &[u8]) -> Result<Vec<CompositePart<'_>>> {
    let malformed = || Error::Decode("a text index composite file is malformed");
    let end = body.len().checked_sub(4).ok_or_else(malformed)?;
    let footer_len = usize::try_from(u32::from_le_bytes(
        body[end..].try_into().map_err(|_| malformed())?,
    ))?;
    let footer_start = end.checked_sub(footer_len).ok_or_else(malformed)?;
    let footer = &body[footer_start..end];
    let mut at = 0;
    let count = read_vint(footer, &mut at).ok_or_else(malformed)?;
    let mut parts: Vec<CompositePart<'_>> = Vec::new();
    let mut offset = 0usize;
    for _ in 0..count {
        offset = offset
            .checked_add(usize::try_from(
                read_vint(footer, &mut at).ok_or_else(malformed)?,
            )?)
            .ok_or_else(malformed)?;
        let address_start = at;
        let field = footer
            .get(at..at + 4)
            .and_then(|bytes| bytes.try_into().ok())
            .map(u32::from_le_bytes)
            .ok_or_else(malformed)?;
        at += 4;
        read_vint(footer, &mut at).ok_or_else(malformed)?;
        if let Some(last) = parts.last_mut() {
            last.data.end = offset;
        }
        parts.push(CompositePart {
            field,
            address: &footer[address_start..at],
            data: offset..footer_start,
        });
    }
    if parts
        .iter()
        .any(|part| part.data.start > part.data.end || part.data.end > footer_start)
    {
        return Err(malformed());
    }
    Ok(parts)
}

fn read_vint(bytes: &[u8], at: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    let mut shift = 0u32;
    loop {
        let byte = *bytes.get(*at)?;
        *at += 1;
        value |= u64::from(byte & 0x7f).checked_shl(shift)?;
        if byte & 0x80 != 0 {
            return Some(value);
        }
        shift += 7;
        if shift > 63 {
            return None;
        }
    }
}

fn write_vint(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value % 128) as u8;
        value /= 128;
        if value == 0 {
            out.push(byte | 0x80);
            return;
        }
        out.push(byte);
    }
}

pub struct ContextPostings {
    terms: Map<Bytes>,
    data: Bytes,
    segment: Option<SegmentId>,
    max_doc: DocId,
    total_tokens: u64,
}

impl std::fmt::Debug for ContextPostings {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ContextPostings")
            .field("terms", &self.terms.len())
            .field("bytes", &self.data.len())
            .finish()
    }
}

impl ContextPostings {
    pub fn open(container: &container::Container) -> Result<Self> {
        Self::from_bytes(
            container.section(TERMS_SECTION, CONTEXT_POSTINGS_VERSION)?,
            &container.section(POSTINGS_SECTION, CONTEXT_POSTINGS_VERSION)?,
        )
    }

    pub(crate) fn from_bytes(terms: Bytes, postings: &Bytes) -> Result<Self> {
        let terms = Map::from(
            Fst::new(terms).map_err(|_| Error::Decode("area word terms are not a valid map"))?,
        );
        let header = postings
            .as_slice()
            .get(..HEADER_BYTES)
            .ok_or(Error::Decode(
                "area word postings are shorter than their header",
            ))?;
        let segment = match header[0] {
            0 => None,
            1 => {
                let id = std::str::from_utf8(&header[1..=SEGMENT_ID_BYTES])
                    .ok()
                    .and_then(|id| SegmentId::from_uuid_string(id).ok())
                    .ok_or(Error::Decode("area word postings name no valid segment"))?;
                Some(id)
            }
            _ => return Err(Error::Decode("area word postings have an unknown flag")),
        };
        let at = 1 + SEGMENT_ID_BYTES;
        let max_doc = u32::from_le_bytes(
            header[at..at + 4]
                .try_into()
                .map_err(|_| Error::Decode("area word postings have no document count"))?,
        );
        let total_tokens = u64::from_le_bytes(
            header[at + 4..at + 12]
                .try_into()
                .map_err(|_| Error::Decode("area word postings have no token count"))?,
        );
        Ok(Self {
            terms,
            data: postings.slice(HEADER_BYTES..postings.len()),
            segment,
            max_doc,
            total_tokens,
        })
    }

    pub fn check(&self, searcher: &Searcher) -> Result<()> {
        let segments = searcher
            .segment_readers()
            .iter()
            .map(|segment| (segment.segment_id(), segment.max_doc()))
            .collect::<Vec<_>>();
        let held = self.segment.map(|segment| (segment, self.max_doc));
        if segments.as_slice() != held.as_slice() {
            return Err(Error::Inconsistent(
                "area word postings belong to another text index".into(),
            ));
        }
        Ok(())
    }

    pub fn total_tokens(&self) -> u64 {
        self.total_tokens
    }

    pub fn doc_freq(&self, key: &[u8]) -> Result<u64> {
        self.terms
            .get(key)
            .map_or(Ok(0), |value| self.value_doc_freq(value))
    }

    fn value_doc_freq(&self, value: u64) -> Result<u64> {
        if value & INLINE != 0 {
            return Ok(1);
        }
        let mut at = usize::try_from(value)?;
        read_varint(self.data.as_slice(), &mut at)
            .map(|header| header >> 1)
            .ok_or(Error::Decode("an area word posting list is truncated"))
    }

    pub fn visit<A: Automaton>(
        &self,
        automaton: A,
        from: &[u8],
        until: Option<&[u8]>,
        visit: &mut dyn FnMut(&[u8], u64) -> Result<bool>,
    ) -> Result<()> {
        let builder = self.terms.search(automaton).ge(from);
        let builder = match until {
            Some(until) => builder.lt(until),
            None => builder,
        };
        let mut stream = builder.into_stream();
        while let Some((key, value)) = stream.next() {
            if !visit(key, value)? {
                break;
            }
        }
        Ok(())
    }

    pub fn doc_freq_of(&self, value: u64) -> Result<u64> {
        self.value_doc_freq(value)
    }

    pub fn segment_matches(&self, segment: &SegmentReader) -> bool {
        self.segment == Some(segment.segment_id()) && self.max_doc == segment.max_doc()
    }

    pub fn max_doc(&self) -> DocId {
        self.max_doc
    }

    pub fn get(&self, key: impl AsRef<[u8]>) -> Option<u64> {
        self.terms.get(key)
    }

    pub fn cursor(&self, value: u64) -> Result<Cursor> {
        let malformed = || Error::Decode("an area word posting list is malformed");
        let limit = self.max_doc;
        if value & INLINE != 0 {
            let doc = (value & u64::from(u32::MAX)) as DocId;
            let freq = ((value & !INLINE) >> 32) as u32;
            let mut cursor = Cursor {
                data: self.data.clone(),
                doc: 0,
                floor: 0,
                limit,
                len: 1,
                freqs: Freqs {
                    next: (freq != 1).then_some((doc, freq)),
                    at: 0,
                    left: 0,
                },
                body: Body::Single(Some(doc)),
            };
            cursor.advance();
            return Ok(cursor);
        }
        let bytes = self.data.as_slice();
        let mut at = usize::try_from(value)?;
        let header = read_varint(bytes, &mut at).ok_or_else(malformed)?;
        let len = u32::try_from(header >> 1)?;
        let exceptions = u32::try_from(read_varint(bytes, &mut at).ok_or_else(malformed)?)?;
        let exceptions_at = at;
        for _ in 0..exceptions {
            read_varint(bytes, &mut at).ok_or_else(malformed)?;
            read_varint(bytes, &mut at).ok_or_else(malformed)?;
        }
        let body = match header & 1 {
            DELTAS => Body::Deltas {
                at,
                left: len,
                previous: 0,
                started: false,
            },
            _ => {
                let roaring_len =
                    usize::try_from(read_varint(bytes, &mut at).ok_or_else(malformed)?)?;
                let end = at.checked_add(roaring_len).ok_or_else(malformed)?;
                if end > bytes.len() {
                    return Err(malformed());
                }
                Body::Roaring(Box::new(
                    Roaring::open(bytes, at, end).ok_or_else(malformed)?,
                ))
            }
        };
        let mut freqs = Freqs {
            next: None,
            at: exceptions_at,
            left: exceptions,
        };
        freqs.pull(bytes, 0);
        let mut cursor = Cursor {
            data: self.data.clone(),
            doc: 0,
            floor: 0,
            limit,
            len,
            freqs,
            body,
        };
        cursor.advance();
        Ok(cursor)
    }
}

struct Freqs {
    next: Option<(DocId, u32)>,
    at: usize,
    left: u32,
}

impl Freqs {
    fn pull(&mut self, bytes: &[u8], previous: DocId) {
        self.next = None;
        if self.left == 0 {
            return;
        }
        self.left -= 1;
        let mut at = self.at;
        let decoded = read_varint(bytes, &mut at).zip(read_varint(bytes, &mut at));
        self.at = at;
        if let Some((delta, freq)) = decoded
            && let Some(doc) = u64::from(previous)
                .checked_add(delta)
                .and_then(|doc| DocId::try_from(doc).ok())
            && let Ok(freq) = u32::try_from(freq)
        {
            self.next = Some((doc, freq));
        } else {
            self.left = 0;
        }
    }
}

enum Body {
    Single(Option<DocId>),
    Deltas {
        at: usize,
        left: u32,
        previous: DocId,
        started: bool,
    },
    Roaring(Box<Roaring>),
}

pub struct Cursor {
    data: Bytes,
    doc: DocId,
    floor: DocId,
    limit: DocId,
    len: u32,
    freqs: Freqs,
    body: Body,
}

impl std::fmt::Debug for Cursor {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Cursor")
            .field("doc", &self.doc)
            .field("doc_freq", &self.len)
            .finish()
    }
}

impl Cursor {
    pub fn doc(&self) -> DocId {
        self.doc
    }

    pub fn doc_freq(&self) -> u32 {
        self.len
    }

    pub fn advance(&mut self) -> DocId {
        if self.doc == TERMINATED {
            return TERMINATED;
        }
        let floor = self.floor;
        let found = self.next_from(floor);
        self.settle(found)
    }

    pub fn seek(&mut self, target: DocId) -> DocId {
        if self.doc == TERMINATED || target <= self.doc {
            return self.doc;
        }
        let found = self.next_from(target);
        self.settle(found)
    }

    fn settle(&mut self, found: Option<DocId>) -> DocId {
        self.doc = match found {
            Some(doc) if doc < self.limit => doc,
            _ => TERMINATED,
        };
        self.floor = self.doc.saturating_add(1);
        self.doc
    }

    fn next_from(&mut self, target: DocId) -> Option<DocId> {
        let bytes = self.data.as_slice();
        match &mut self.body {
            Body::Single(doc) => {
                let found = doc.take();
                found.filter(|doc| *doc >= target)
            }
            Body::Deltas {
                at,
                left,
                previous,
                started,
            } => loop {
                if *left == 0 {
                    return None;
                }
                *left -= 1;
                let delta = read_varint(bytes, at)?;
                let doc = if *started {
                    u64::from(*previous).checked_add(delta)?
                } else {
                    delta
                };
                let doc = DocId::try_from(doc).ok()?;
                *started = true;
                *previous = doc;
                if doc >= target {
                    return Some(doc);
                }
            },
            Body::Roaring(roaring) => roaring.seek(bytes, target),
        }
    }

    pub fn term_freq(&mut self) -> u32 {
        let bytes = self.data.as_slice();
        while let Some((doc, freq)) = self.freqs.next {
            if doc > self.doc {
                break;
            }
            if doc == self.doc {
                return freq;
            }
            self.freqs.pull(bytes, doc);
        }
        1
    }

    pub fn fill(&mut self, words: &mut [u64]) {
        let bytes = self.data.as_slice();
        if self.doc == TERMINATED {
            return;
        }
        set_bit(words, self.doc);
        if let Body::Roaring(roaring) = &mut self.body {
            roaring.fill(bytes, words);
            self.doc = TERMINATED;
            return;
        }
        while self.advance() != TERMINATED {
            set_bit(words, self.doc);
        }
    }
}

fn set_bit(words: &mut [u64], doc: DocId) {
    if let Some(word) = words.get_mut((doc / 64) as usize) {
        *word |= 1 << (doc % 64);
    }
}

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    bytes
        .get(at..at.checked_add(2)?)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    bytes
        .get(at..at.checked_add(4)?)
        .and_then(|quad| quad.try_into().ok())
        .map(u32::from_le_bytes)
}

fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
    bytes
        .get(at..at.checked_add(8)?)
        .and_then(|eight| eight.try_into().ok())
        .map(u64::from_le_bytes)
}

enum Offsets {
    Table(usize),
    Walked([usize; NO_OFFSET_THRESHOLD - 1]),
}

struct Roaring {
    start: usize,
    end: usize,
    size: usize,
    runs: Option<usize>,
    descriptions: usize,
    offsets: Offsets,
    index: usize,
    key: u32,
    container: Container,
}

enum Container {
    Array {
        at: usize,
        len: usize,
        next: usize,
    },
    Bitmap {
        at: usize,
        word: usize,
        bits: u64,
    },
    Run {
        at: usize,
        runs: usize,
        run: usize,
        next: u32,
        last: u32,
    },
    Empty,
}

impl Roaring {
    fn open(bytes: &[u8], start: usize, end: usize) -> Option<Self> {
        let bytes = bytes.get(..end)?;
        let cookie = u32_at(bytes, start)?;
        let (size, runs, descriptions) = if cookie & 0xffff == RUN_COOKIE {
            let size = usize::try_from(cookie >> 16).ok()? + 1;
            let runs = start + 4;
            (size, Some(runs), runs.checked_add(size.div_ceil(8))?)
        } else if cookie == NO_RUN_COOKIE {
            let size = usize::try_from(u32_at(bytes, start + 4)?).ok()?;
            (size, None, start + 8)
        } else {
            return None;
        };
        let after_descriptions = descriptions.checked_add(size.checked_mul(4)?)?;
        if after_descriptions > end {
            return None;
        }
        let offsets = if runs.is_none() || size >= NO_OFFSET_THRESHOLD {
            if after_descriptions.checked_add(size.checked_mul(4)?)? > end {
                return None;
            }
            Offsets::Table(after_descriptions)
        } else {
            let mut walked = [0; NO_OFFSET_THRESHOLD - 1];
            let mut at = after_descriptions;
            for (index, slot) in walked.iter_mut().enumerate().take(size) {
                *slot = at;
                at = at.checked_add(container_bytes(bytes, runs, descriptions, index, at)?)?;
            }
            Offsets::Walked(walked)
        };
        let mut roaring = Self {
            start,
            end,
            size,
            runs,
            descriptions,
            offsets,
            index: 0,
            key: 0,
            container: Container::Empty,
        };
        roaring.load(bytes, 0);
        Some(roaring)
    }

    fn load(&mut self, bytes: &[u8], index: usize) {
        self.index = index;
        self.container = Container::Empty;
        if index >= self.size {
            return;
        }
        let Some(loaded) = self.container_at(bytes, index) else {
            self.index = self.size;
            return;
        };
        self.key = loaded.0;
        self.container = loaded.1;
    }

    fn container_at(&self, bytes: &[u8], index: usize) -> Option<(u32, Container)> {
        let key = u32::from(u16_at(bytes, self.descriptions + 4 * index)?) << 16;
        let at = match self.offsets {
            Offsets::Table(table) => self
                .start
                .checked_add(usize::try_from(u32_at(bytes, table + 4 * index)?).ok()?)?,
            Offsets::Walked(walked) => *walked.get(index)?,
        };
        let size = container_bytes(bytes, self.runs, self.descriptions, index, at)?;
        if at.checked_add(size)? > self.end {
            return None;
        }
        let card = usize::from(u16_at(bytes, self.descriptions + 4 * index + 2)?) + 1;
        let container = if is_run(bytes, self.runs, index)? {
            let runs = usize::from(u16_at(bytes, at)?);
            let (next, last) = run_bounds(bytes, at + 2, 0).unwrap_or((1, 0));
            Container::Run {
                at: at + 2,
                runs,
                run: 0,
                next,
                last,
            }
        } else if card > ARRAY_LIMIT {
            Container::Bitmap {
                at,
                word: 0,
                bits: u64_at(bytes, at)?,
            }
        } else {
            Container::Array {
                at,
                len: card,
                next: 0,
            }
        };
        Some((key, container))
    }

    fn seek(&mut self, bytes: &[u8], target: DocId) -> Option<DocId> {
        let wanted = target & 0xffff_0000;
        if wanted > self.key && self.index < self.size {
            let mut low = self.index + 1;
            let mut high = self.size;
            while low < high {
                let middle = low + (high - low) / 2;
                let key = u32::from(u16_at(bytes, self.descriptions + 4 * middle)?) << 16;
                if key < wanted {
                    low = middle + 1;
                } else {
                    high = middle;
                }
            }
            self.load(bytes, low);
        }
        loop {
            if self.index >= self.size {
                return None;
            }
            let low = if self.key == wanted {
                target & 0xffff
            } else if self.key > wanted {
                0
            } else {
                u32::MAX
            };
            if low != u32::MAX {
                match seek_container(bytes, &mut self.container, low) {
                    Some(value) if self.key | value >= target => return Some(self.key | value),
                    Some(_) => continue,
                    None => {}
                }
            }
            self.load(bytes, self.index + 1);
        }
    }

    fn fill(&mut self, bytes: &[u8], words: &mut [u64]) {
        while self.index < self.size {
            let base = self.key;
            match &mut self.container {
                Container::Array { at, len, next } => {
                    for position in *next..*len {
                        if let Some(value) = u16_at(bytes, *at + 2 * position) {
                            set_bit(words, base | u32::from(value));
                        }
                    }
                }
                Container::Bitmap { at, .. } => {
                    let first = (base / 64) as usize;
                    for word in 0..BITMAP_WORDS {
                        if let (Some(target), Some(bits)) =
                            (words.get_mut(first + word), u64_at(bytes, *at + 8 * word))
                        {
                            *target |= bits;
                        }
                    }
                }
                Container::Run { at, runs, .. } => {
                    for run in 0..*runs {
                        let (Some(start), Some(length)) = (
                            u16_at(bytes, *at + 4 * run),
                            u16_at(bytes, *at + 4 * run + 2),
                        ) else {
                            break;
                        };
                        let start = base | u32::from(start);
                        set_range(words, start, start.saturating_add(u32::from(length)));
                    }
                }
                Container::Empty => {}
            }
            self.load(bytes, self.index + 1);
        }
    }
}

fn set_range(words: &mut [u64], first: DocId, last: DocId) {
    let (first_word, last_word) = ((first / 64) as usize, (last / 64) as usize);
    let low = u64::MAX << (first % 64);
    let high = u64::MAX >> (63 - last % 64);
    for (index, word) in words
        .iter_mut()
        .enumerate()
        .take(last_word + 1)
        .skip(first_word)
    {
        let mut mask = u64::MAX;
        if index == first_word {
            mask &= low;
        }
        if index == last_word {
            mask &= high;
        }
        *word |= mask;
    }
}

fn run_bounds(bytes: &[u8], at: usize, run: usize) -> Option<(u32, u32)> {
    let start = u16_at(bytes, at + 4 * run)?;
    let length = u16_at(bytes, at + 4 * run + 2)?;
    Some((u32::from(start), u32::from(start.saturating_add(length))))
}

fn is_run(bytes: &[u8], runs: Option<usize>, index: usize) -> Option<bool> {
    match runs {
        Some(runs) => Some(bytes.get(runs + index / 8)? & (1 << (index % 8)) != 0),
        None => Some(false),
    }
}

fn container_bytes(
    bytes: &[u8],
    runs: Option<usize>,
    descriptions: usize,
    index: usize,
    at: usize,
) -> Option<usize> {
    if is_run(bytes, runs, index)? {
        return Some(2 + 4 * usize::from(u16_at(bytes, at)?));
    }
    let card = usize::from(u16_at(bytes, descriptions + 4 * index + 2)?) + 1;
    Some(if card > ARRAY_LIMIT {
        BITMAP_BYTES
    } else {
        2 * card
    })
}

fn seek_container(bytes: &[u8], container: &mut Container, low: u32) -> Option<u32> {
    match container {
        Container::Array { at, len, next } => {
            if *next < *len && u32::from(u16_at(bytes, *at + 2 * *next)?) < low {
                let mut step = 1;
                let mut bound = *next;
                while bound + step < *len
                    && u32::from(u16_at(bytes, *at + 2 * (bound + step))?) < low
                {
                    bound += step;
                    step *= 2;
                }
                let mut first = bound + 1;
                let mut past = (bound + step + 1).min(*len);
                while first < past {
                    let middle = first + (past - first) / 2;
                    if u32::from(u16_at(bytes, *at + 2 * middle)?) < low {
                        first = middle + 1;
                    } else {
                        past = middle;
                    }
                }
                *next = first;
            }
            if *next >= *len {
                return None;
            }
            let value = u32::from(u16_at(bytes, *at + 2 * *next)?);
            *next += 1;
            Some(value)
        }
        Container::Bitmap { at, word, bits } => {
            let wanted = (low / 64) as usize;
            if wanted > *word {
                *word = wanted;
                *bits = u64_at(bytes, *at + 8 * wanted)?;
            }
            if wanted == *word {
                *bits &= u64::MAX << (low % 64);
            }
            loop {
                if *bits != 0 {
                    let bit = bits.trailing_zeros();
                    *bits &= *bits - 1;
                    return Some((*word as u32) * 64 + bit);
                }
                *word += 1;
                if *word >= BITMAP_WORDS {
                    return None;
                }
                *bits = u64_at(bytes, *at + 8 * *word)?;
            }
        }
        Container::Run {
            at,
            runs,
            run,
            next,
            last,
        } => loop {
            if *run >= *runs {
                return None;
            }
            if low > *last {
                let mut first = *run + 1;
                let mut past = *runs;
                while first < past {
                    let middle = first + (past - first) / 2;
                    if run_bounds(bytes, *at, middle)?.1 < low {
                        first = middle + 1;
                    } else {
                        past = middle;
                    }
                }
                *run = first;
                if first >= *runs {
                    return None;
                }
                (*next, *last) = run_bounds(bytes, *at, first)?;
            }
            let value = (*next).max(low);
            if value > *last {
                *run += 1;
                if *run < *runs {
                    (*next, *last) = run_bounds(bytes, *at, *run)?;
                }
                continue;
            }
            *next = value + 1;
            return Some(value);
        },
        Container::Empty => None,
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, fs};

    use tantivy::{
        DocSet, Index, IndexWriter, TantivyDocument, Term,
        index::SegmentComponent,
        postings::Postings,
        schema::{STRING, Schema, TextFieldIndexing, TextOptions},
    };

    use super::*;
    use crate::test_support::TempDir;

    fn postings_of(lists: &[Vec<(DocId, u32)>], max_doc: DocId) -> ContextPostings {
        let (terms, data) = parts_of(lists, max_doc);
        ContextPostings::from_bytes(Bytes::new(terms), &Bytes::new(data)).expect("postings")
    }

    fn parts_of(lists: &[Vec<(DocId, u32)>], max_doc: DocId) -> (Vec<u8>, Vec<u8>) {
        let mut data = vec![0u8; HEADER_BYTES];
        data[0] = 1;
        data[1..=SEGMENT_ID_BYTES]
            .copy_from_slice(SegmentId::generate_random().uuid_string().as_bytes());
        data[1 + SEGMENT_ID_BYTES..5 + SEGMENT_ID_BYTES].copy_from_slice(&max_doc.to_le_bytes());
        let mut terms = MapBuilder::memory();
        let mut stored = Lists::default();
        let mut list = List::default();
        for (at, docs) in lists.iter().enumerate() {
            list.clear();
            for &(doc, freq) in docs {
                list.push(doc, freq);
            }
            let value = stored.add(&mut data, &mut list).expect("list");
            terms.insert(format!("t{at:04}"), value).expect("term");
        }
        (terms.into_inner().expect("terms"), data)
    }

    fn cursor(postings: &ContextPostings, at: usize) -> Cursor {
        let value = postings.get(format!("t{at:04}")).expect("term");
        postings.cursor(value).expect("cursor")
    }

    fn walk(mut cursor: Cursor) -> Vec<(DocId, u32)> {
        let mut found = Vec::new();
        while cursor.doc() != TERMINATED {
            found.push((cursor.doc(), cursor.term_freq()));
            cursor.advance();
        }
        found
    }

    fn lists() -> Vec<Vec<(DocId, u32)>> {
        let ones = |docs: &mut dyn Iterator<Item = DocId>| docs.map(|doc| (doc, 1)).collect();
        vec![
            vec![(7, 1)],
            vec![(9, 3)],
            ones(&mut [1, 5, 40, 41, 42].into_iter()),
            ones(&mut (0..200_000)),
            ones(&mut (3..140_000).step_by(2)),
            ones(&mut (65_530..65_545)),
            ones(&mut (0..40).map(|at| at * 70_001)),
            ones(&mut (0..3).map(|at| at * 65_536 + 5)),
            (0..5_000)
                .map(|at| (at * 3, if at % 7 == 0 { 2 + at % 5 } else { 1 }))
                .collect(),
            ones(&mut (100..20_000).filter(|doc| doc % 1_000 < 900)),
            ones(&mut (0..200_000)),
        ]
    }

    #[test]
    fn cursors_walk_every_document_with_its_frequency() {
        let lists = lists();
        let postings = postings_of(&lists, 3_000_000);
        for (at, docs) in lists.iter().enumerate() {
            let cursor = cursor(&postings, at);
            assert_eq!(cursor.doc_freq() as usize, docs.len(), "list {at}");
            assert_eq!(walk(cursor), *docs, "list {at}");
            assert_eq!(
                postings
                    .doc_freq(format!("t{at:04}").as_bytes())
                    .expect("doc freq"),
                docs.len() as u64
            );
        }
        assert_eq!(postings.doc_freq(b"absent").expect("doc freq"), 0);
    }

    #[test]
    fn seeks_land_on_the_first_document_at_or_after_the_target() {
        let lists = lists();
        let postings = postings_of(&lists, 3_000_000);
        for (at, docs) in lists.iter().enumerate() {
            let mut state = 0x9e37_79b9u32;
            let mut targets = (0..300)
                .map(|_| {
                    state ^= state << 13;
                    state ^= state >> 17;
                    state ^= state << 5;
                    state % 3_000_000
                })
                .collect::<Vec<_>>();
            targets.extend(docs.iter().map(|&(doc, _)| doc).step_by(97));
            targets.extend(docs.iter().map(|&(doc, _)| doc + 1).step_by(89));
            targets.sort_unstable();
            let mut seeking = cursor(&postings, at);
            for target in targets {
                let expected = docs
                    .iter()
                    .map(|&(doc, _)| doc)
                    .find(|&doc| doc >= target.max(seeking.doc()))
                    .unwrap_or(TERMINATED);
                assert_eq!(seeking.seek(target), expected, "list {at} target {target}");
                if expected != TERMINATED {
                    let freq = docs
                        .iter()
                        .find(|&&(doc, _)| doc == expected)
                        .expect("doc")
                        .1;
                    assert_eq!(seeking.term_freq(), freq);
                }
            }
        }
    }

    #[test]
    fn equal_lists_are_stored_once_and_single_documents_inline() {
        let lists = lists();
        let postings = postings_of(&lists, 3_000_000);
        let value = |at: usize| postings.get(format!("t{at:04}")).expect("term");
        assert_eq!(value(3), value(10));
        assert_ne!(value(3), value(4));
        assert_ne!(value(0) & INLINE, 0);
        assert_ne!(value(1) & INLINE, 0);
        assert_eq!(walk(cursor(&postings, 1)), vec![(9, 3)]);
        let unshared = postings_of(&lists[..10], 3_000_000);
        assert_eq!(postings.data.len(), unshared.data.len());
    }

    #[test]
    fn runs_take_a_few_bytes_where_blocks_take_one_per_document() {
        let long = vec![(0..1_000_000).map(|doc| (doc, 1)).collect::<Vec<_>>()];
        let postings = postings_of(&long, 1_000_000);
        assert!(postings.data.len() < 400, "{} bytes", postings.data.len());
    }

    #[test]
    fn fill_sets_every_document_and_nothing_past_the_last() {
        let lists = lists();
        let postings = postings_of(&lists, 3_000_000);
        for (at, docs) in lists.iter().enumerate() {
            let mut words = vec![0u64; 3_000_000usize.div_ceil(64)];
            cursor(&postings, at).fill(&mut words);
            let filled = (0..3_000_000u32)
                .filter(|&doc| words[(doc / 64) as usize] & (1 << (doc % 64)) != 0)
                .collect::<Vec<_>>();
            let expected = docs.iter().map(|&(doc, _)| doc).collect::<Vec<_>>();
            assert_eq!(filled, expected, "list {at}");
        }
    }

    #[test]
    fn documents_past_the_index_end_are_never_returned() {
        let postings = postings_of(&[(0..100).map(|doc| (doc * 10, 1)).collect()], 55);
        let docs = walk(cursor(&postings, 0));
        assert_eq!(docs.last().map(|&(doc, _)| doc), Some(50));
    }

    #[test]
    fn malformed_lists_are_errors_or_end_early_without_panicking() {
        let lists = lists();
        let (terms, data) = parts_of(&lists, 3_000_000);
        let data = data[HEADER_BYTES..].to_vec();
        for cut in [0, 1, 3, 9, 20, data.len() / 2] {
            for flip in [0u8, 0xff, 0x80] {
                let mut broken = data.clone();
                if let Some(byte) = broken.get_mut(cut) {
                    *byte ^= flip;
                }
                let mut bytes = vec![0u8; HEADER_BYTES];
                bytes[1 + SEGMENT_ID_BYTES..5 + SEGMENT_ID_BYTES]
                    .copy_from_slice(&3_000_000u32.to_le_bytes());
                bytes.extend_from_slice(&broken);
                let broken =
                    ContextPostings::from_bytes(Bytes::new(terms.clone()), &Bytes::new(bytes))
                        .expect("header");
                for at in 2..lists.len() {
                    let Some(value) = broken.get(format!("t{at:04}")) else {
                        continue;
                    };
                    if let Ok(mut cursor) = broken.cursor(value) {
                        let mut previous = None;
                        while cursor.doc() != TERMINATED {
                            assert!(previous < Some(cursor.doc()));
                            previous = Some(cursor.doc());
                            cursor.advance();
                        }
                    }
                }
            }
        }
        assert!(
            ContextPostings::from_bytes(Bytes::new(Vec::new()), &Bytes::new(vec![1; 3])).is_err()
        );
    }

    fn area_index(dir: &Path) -> (Index, Field, Field) {
        let mut builder = Schema::builder();
        let area = builder.add_text_field(
            "area",
            TextOptions::default().set_indexing_options(
                TextFieldIndexing::default()
                    .set_tokenizer("default")
                    .set_index_option(IndexRecordOption::WithFreqs)
                    .set_fieldnorms(false),
            ),
        );
        let layer = builder.add_text_field("layer", STRING);
        let index = Index::create_in_dir(dir, builder.build()).expect("index");
        let mut writer: IndexWriter = index
            .writer_with_num_threads(1, 20_000_000)
            .expect("writer");
        for doc in 0..3_000u32 {
            let mut document = TantivyDocument::default();
            let mut words = vec!["denmark"];
            if doc % 3 == 0 {
                words.push("aarhus");
            }
            if doc % 3 == 1 {
                words.extend(["odense", "odense"]);
            }
            if doc == 77 {
                words.push("skagen");
            }
            document.add_text(area, words.join(" "));
            document.add_text(layer, if doc % 2 == 0 { "address" } else { "street" });
            writer.add_document(document).expect("add");
        }
        writer.commit().expect("commit");
        (index, area, layer)
    }

    #[test]
    fn built_postings_match_the_segment_they_came_from() {
        let dir = TempDir::new("context-postings-build");
        let (index, area, _) = area_index(&dir);
        let searcher = index.reader().expect("reader").searcher();
        let segment = searcher.segment_reader(0);
        let built = build(Some(segment), area).expect("build");
        let postings =
            ContextPostings::from_bytes(Bytes::new(built.terms), &Bytes::new(built.postings))
                .expect("postings");
        postings.check(&searcher).expect("same segment");
        assert_eq!(
            postings.total_tokens(),
            segment
                .inverted_index(area)
                .expect("index")
                .total_num_tokens()
        );
        let mut held = BTreeMap::new();
        for word in ["denmark", "aarhus", "odense", "skagen"] {
            let term = Term::from_field_text(area, word);
            let mut theirs = segment
                .inverted_index(area)
                .expect("index")
                .read_postings(&term, IndexRecordOption::WithFreqs)
                .expect("read")
                .expect("postings");
            let mut expected = Vec::new();
            while theirs.doc() != TERMINATED {
                expected.push((theirs.doc(), theirs.term_freq()));
                theirs.advance();
            }
            let value = postings.get(word).expect("term");
            assert_eq!(walk(postings.cursor(value).expect("cursor")), expected);
            held.insert(word, value);
        }
        assert_ne!(held["skagen"] & INLINE, 0);
    }

    #[test]
    fn dropping_a_field_keeps_the_others_readable() {
        let dir = TempDir::new("context-postings-drop");
        let (index, area, layer) = area_index(&dir);
        let segment = index.searchable_segments().expect("segments").remove(0);
        drop(index);
        let compact = dir.join("compact");
        fs::create_dir(&compact).expect("compact dir");
        let source = MmapDirectory::open(&*dir).expect("source");
        let target =
            ManagedDirectory::wrap(Box::new(MmapDirectory::open(&compact).expect("target")))
                .expect("managed");
        let files = [
            SegmentComponent::Postings,
            SegmentComponent::Terms,
            SegmentComponent::Positions,
        ]
        .map(|component| segment.relative_path(component));
        for file in &files {
            drop_field(&source, &target, file, area).expect("drop");
        }
        drop((source, target));
        for file in &files {
            assert!(
                fs::metadata(compact.join(file)).expect("compact").len()
                    < fs::metadata(dir.join(file)).expect("original").len()
                    || file.extension().is_some_and(|extension| extension == "pos")
            );
            fs::rename(compact.join(file), dir.join(file)).expect("replace");
        }
        let index = Index::open_in_dir(&*dir).expect("reopen");
        let searcher = index.reader().expect("reader").searcher();
        let segment = searcher.segment_reader(0);
        assert_eq!(
            segment
                .inverted_index(area)
                .expect("area")
                .doc_freq(&Term::from_field_text(area, "denmark"))
                .expect("freq"),
            0
        );
        assert_eq!(
            searcher
                .doc_freq(&Term::from_field_text(layer, "address"))
                .expect("layer"),
            1_500
        );
    }
}
