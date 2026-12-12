use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

use fst::{IntoStreamer, Map, MapBuilder, Streamer};
use memmap2::Mmap;

use crate::{
    country::CountryCode,
    error::{Error, IoPathExt, Result},
    pack::RowIndex,
    record::PlaceLayer,
};

const MAGIC: &[u8; 8] = b"OGPLACES";
pub const FORMAT_VERSION: u32 = 1;
const HEADER_BYTES: usize = 56;
pub const ENTRY_BYTES: usize = 56;
const NO_PARENT: u32 = u32::MAX;
const NO_TIER: u8 = 0x0f;
const LIST_COUNT_BITS: u32 = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    Outline = 0,
    Dot = 1,
    Postal = 2,
    Named = 3,
}

impl Kind {
    fn of(bits: u8) -> Option<Self> {
        Some(match bits {
            0 => Self::Outline,
            1 => Self::Dot,
            2 => Self::Postal,
            3 => Self::Named,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub row: RowIndex,
    pub point: [i32; 2],
    pub bbox: [i32; 4],
    pub parent: Option<u32>,
    pub kind: Kind,
    pub tier: Option<PlaceLayer>,
    pub secondary: Option<PlaceLayer>,
    pub country: Option<CountryCode>,
    pub importance: u8,
    pub prominence: u8,
    pub reach: u16,
}

fn tier_bits(tier: Option<PlaceLayer>) -> u8 {
    tier.map_or(NO_TIER, |tier| tier as u8)
}

fn tier_of(bits: u8) -> Result<Option<PlaceLayer>> {
    if bits == NO_TIER {
        return Ok(None);
    }
    PlaceLayer::ALL
        .get(usize::from(bits))
        .copied()
        .map(Some)
        .ok_or_else(|| corrupt(&format!("names tier {bits}")))
}

fn corrupt(detail: &str) -> Error {
    Error::Inconsistent(format!("place table {detail}"))
}

impl Entry {
    fn put(&self, extent: (u32, u32), out: &mut Vec<u8>) {
        let start = out.len();
        out.extend_from_slice(&self.row.to_le_bytes());
        for value in self.point.iter().chain(&self.bbox) {
            out.extend_from_slice(&value.to_le_bytes());
        }
        out.extend_from_slice(&self.parent.unwrap_or(NO_PARENT).to_le_bytes());
        out.extend_from_slice(&extent.0.to_le_bytes());
        out.extend_from_slice(&extent.1.to_le_bytes());
        out.push(((self.kind as u8) << 4) | tier_bits(self.tier));
        out.push(self.secondary.map_or(0, |tier| tier as u8 + 1));
        out.extend_from_slice(&self.country.map_or(0, CountryCode::to_u16).to_le_bytes());
        out.push(self.importance);
        out.push(self.prominence);
        out.extend_from_slice(&self.reach.to_le_bytes());
        out.resize(start + ENTRY_BYTES, 0);
    }

    fn get(bytes: &[u8]) -> Result<(Self, (u32, u32))> {
        let u32_at = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4"));
        let i32_at = |at: usize| i32::from_le_bytes(bytes[at..at + 4].try_into().expect("4"));
        let kind = Kind::of(bytes[44] >> 4)
            .ok_or_else(|| corrupt(&format!("names kind {}", bytes[44] >> 4)))?;
        let secondary = match bytes[45] {
            0 => None,
            bits => tier_of(bits - 1)?,
        };
        let parent = u32_at(32);
        Ok((
            Self {
                row: u64::from_le_bytes(bytes[0..8].try_into().expect("8")),
                point: [i32_at(8), i32_at(12)],
                bbox: [i32_at(16), i32_at(20), i32_at(24), i32_at(28)],
                parent: (parent != NO_PARENT).then_some(parent),
                kind,
                tier: tier_of(bytes[44] & 0x0f)?,
                secondary,
                country: CountryCode::from_u16(u16::from_le_bytes([bytes[46], bytes[47]])),
                importance: bytes[48],
                prominence: bytes[49],
                reach: u16::from_le_bytes([bytes[50], bytes[51]]),
            },
            (u32_at(36), u32_at(40)),
        ))
    }
}

#[derive(Debug, Default)]
pub struct Builder {
    entries: Vec<(Entry, Vec<u32>)>,
    names: BTreeMap<String, Vec<u32>>,
}

impl Builder {
    pub fn add(&mut self, entry: Entry, extent: Vec<u32>) -> u32 {
        let id = u32::try_from(self.entries.len()).expect("fewer than 2^32 places");
        self.entries.push((entry, extent));
        id
    }

    pub fn name(&mut self, key: String, entry: u32) {
        let list = self.names.entry(key).or_default();
        if !list.contains(&entry) {
            list.push(entry);
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn write(self, path: &Path, fingerprint: u64) -> Result<()> {
        let Self { entries, names } = self;
        let mut arena = Vec::<u32>::new();
        let mut table = Vec::with_capacity(entries.len() * ENTRY_BYTES);
        for (entry, mut extent) in entries {
            extent.sort_unstable();
            extent.dedup();
            let at =
                u32::try_from(arena.len()).map_err(|_| corrupt("arena is past 2^32 tuples"))?;
            let count =
                u32::try_from(extent.len()).map_err(|_| corrupt("extent is past 2^32 tuples"))?;
            arena.extend(extent);
            entry.put((at, count), &mut table);
        }
        let mut lists = Vec::<u32>::new();
        let mut map = MapBuilder::memory();
        for (key, list) in names {
            let count = u64::try_from(list.len()).expect("usize fits u64");
            if count >= 1 << LIST_COUNT_BITS {
                return Err(corrupt(&format!("name {key:?} has {count} places")));
            }
            map.insert(&key, ((lists.len() as u64) << LIST_COUNT_BITS) | count)?;
            lists.extend(list);
        }
        let fst = map.into_inner()?;
        let temporary = path.with_extension("places-partial");
        let file = File::create(&temporary).at("failed to create the place table", &temporary)?;
        let mut out = BufWriter::new(file);
        let mut header = Vec::with_capacity(HEADER_BYTES);
        header.extend_from_slice(MAGIC);
        header.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
        header.extend_from_slice(&0u32.to_le_bytes());
        header.extend_from_slice(&fingerprint.to_le_bytes());
        for count in [
            table.len() / ENTRY_BYTES,
            arena.len(),
            lists.len(),
            fst.len(),
        ] {
            header.extend_from_slice(&(count as u64).to_le_bytes());
        }
        out.write_all(&header)?;
        out.write_all(&table)?;
        for value in arena.iter().chain(&lists) {
            out.write_all(&value.to_le_bytes())?;
        }
        out.write_all(&fst)?;
        out.into_inner()
            .map_err(std::io::IntoInnerError::into_error)?
            .sync_all()?;
        fs::rename(&temporary, path).at("failed to publish the place table", path)
    }
}

pub fn sidecar_path(pack: &Path) -> PathBuf {
    let mut name = pack.as_os_str().to_owned();
    name.push(".places");
    PathBuf::from(name)
}

#[derive(Clone)]
pub struct Reader {
    bytes: Arc<Mmap>,
    entries: usize,
    arena: usize,
    lists: usize,
    names: Map<Vec<u8>>,
}

impl std::fmt::Debug for Reader {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("places::Reader")
            .field("entries", &self.entries)
            .finish_non_exhaustive()
    }
}

impl Reader {
    pub fn open(path: &Path, fingerprint: u64) -> Result<Self> {
        let file = File::open(path).at("failed to open the place table", path)?;
        // SAFETY: the place table is written whole to a temporary name and
        // renamed into place, and nothing writes it while it is mapped.
        let bytes = unsafe { Mmap::map(&file) }.at("failed to map the place table", path)?;
        Self::of(Arc::new(bytes), fingerprint)
    }

    fn of(bytes: Arc<Mmap>, fingerprint: u64) -> Result<Self> {
        let header = bytes
            .get(..HEADER_BYTES)
            .ok_or_else(|| corrupt("is shorter than its header"))?;
        if &header[..8] != MAGIC {
            return Err(corrupt("does not start with its magic bytes"));
        }
        let u64_at = |at: usize| u64::from_le_bytes(header[at..at + 8].try_into().expect("8"));
        let version = u32::from_le_bytes(header[8..12].try_into().expect("4"));
        if version != FORMAT_VERSION {
            return Err(Error::UnsupportedFormat {
                part: "place table".into(),
                found: version,
                expected: FORMAT_VERSION,
            });
        }
        let built_for = u64_at(16);
        if built_for != fingerprint {
            return Err(corrupt(&format!(
                "was built for Pack {built_for:016x}, not this Pack {fingerprint:016x}"
            )));
        }
        let sizes = [u64_at(24), u64_at(32), u64_at(40), u64_at(48)];
        let [entries, arena, lists, fst] =
            sizes.map(|size| usize::try_from(size).unwrap_or(usize::MAX));
        let expected = entries
            .checked_mul(ENTRY_BYTES)
            .and_then(|table| table.checked_add(arena.checked_add(lists)?.checked_mul(4)?))
            .and_then(|body| body.checked_add(fst)?.checked_add(HEADER_BYTES));
        if expected != Some(bytes.len()) {
            return Err(corrupt(&format!(
                "holds {} bytes, not the {entries} places, {arena} tuples, {lists} listed places and {fst} name bytes its header says",
                bytes.len()
            )));
        }
        let names = Map::new(bytes[bytes.len() - fst..].to_vec())?;
        let reader = Self {
            bytes,
            entries,
            arena,
            lists,
            names,
        };
        reader.check()?;
        Ok(reader)
    }

    fn check(&self) -> Result<()> {
        for id in 0..self.entries {
            let (entry, (at, count)) = self.raw(id)?;
            if u64::from(at) + u64::from(count) > self.arena as u64 {
                return Err(corrupt(&format!("place {id} reaches past the tuple arena")));
            }
            if entry
                .parent
                .is_some_and(|parent| parent as usize >= self.entries)
            {
                return Err(corrupt(&format!("place {id} has a parent past the table")));
            }
        }
        let mut stream = self.names.stream();
        while let Some((key, value)) = stream.next() {
            let (at, count) = list_span(value);
            if at + count > self.lists {
                return Err(corrupt(&format!(
                    "name {:?} lists places past the table",
                    String::from_utf8_lossy(key)
                )));
            }
            for index in at..at + count {
                if self.word(self.lists_start() + index) as usize >= self.entries {
                    return Err(corrupt(&format!(
                        "name {:?} names a place past the table",
                        String::from_utf8_lossy(key)
                    )));
                }
            }
        }
        Ok(())
    }

    fn arena_start(&self) -> usize {
        HEADER_BYTES + self.entries * ENTRY_BYTES
    }

    fn lists_start(&self) -> usize {
        self.arena
    }

    fn word(&self, index: usize) -> u32 {
        let at = self.arena_start() + index * 4;
        u32::from_le_bytes(self.bytes[at..at + 4].try_into().expect("4"))
    }

    fn raw(&self, id: usize) -> Result<(Entry, (u32, u32))> {
        if id >= self.entries {
            return Err(Error::IdOutOfRange {
                what: "place",
                id: id as u64,
            });
        }
        let at = HEADER_BYTES + id * ENTRY_BYTES;
        Entry::get(&self.bytes[at..at + ENTRY_BYTES])
    }

    pub fn len(&self) -> usize {
        self.entries
    }

    pub fn is_empty(&self) -> bool {
        self.entries == 0
    }

    pub fn entry(&self, id: u32) -> Result<Entry> {
        Ok(self.raw(id as usize)?.0)
    }

    pub fn extent(&self, id: u32) -> Result<Extent<'_>> {
        let (_, (at, count)) = self.raw(id as usize)?;
        Ok(Extent {
            reader: self,
            at: at as usize,
            len: count as usize,
        })
    }

    pub fn named(&self, key: &str) -> Vec<u32> {
        self.names
            .get(key)
            .map(|value| self.list(value))
            .unwrap_or_default()
    }

    fn list(&self, value: u64) -> Vec<u32> {
        let (at, count) = list_span(value);
        (at..at + count)
            .map(|index| self.word(self.lists_start() + index))
            .collect()
    }

    pub fn names_starting(&self, prefix: &str) -> Vec<(String, Vec<u32>)> {
        let mut found = Vec::new();
        let mut stream = self
            .names
            .search(fst::Automaton::starts_with(fst::automaton::Str::new(
                prefix,
            )))
            .into_stream();
        while let Some((key, value)) = stream.next() {
            found.push((String::from_utf8_lossy(key).into_owned(), self.list(value)));
        }
        found
    }

    pub fn names(&self) -> impl Iterator<Item = (String, Vec<u32>)> + '_ {
        let mut stream = self.names.stream();
        let mut all = Vec::new();
        while let Some((key, value)) = stream.next() {
            all.push((String::from_utf8_lossy(key).into_owned(), self.list(value)));
        }
        all.into_iter()
    }

    pub fn by_row(&self, row: RowIndex) -> Result<Option<u32>> {
        let (mut low, mut high) = (0usize, self.entries);
        while low < high {
            let mid = low + (high - low) / 2;
            let held = self.raw(mid)?.0.row;
            match held.cmp(&row) {
                std::cmp::Ordering::Less => low = mid + 1,
                std::cmp::Ordering::Greater => high = mid,
                std::cmp::Ordering::Equal => return Ok(Some(mid as u32)),
            }
        }
        Ok(None)
    }
}

fn list_span(value: u64) -> (usize, usize) {
    (
        (value >> LIST_COUNT_BITS) as usize,
        (value & ((1 << LIST_COUNT_BITS) - 1)) as usize,
    )
}

#[derive(Debug, Clone, Copy)]
pub struct Extent<'a> {
    reader: &'a Reader,
    at: usize,
    len: usize,
}

impl Extent<'_> {
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn get(&self, index: usize) -> u32 {
        self.reader.word(self.at + index)
    }

    pub fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        (0..self.len).map(|index| self.get(index))
    }

    pub fn contains(&self, tuple: u32) -> bool {
        self.seek(0, tuple).is_some_and(|at| self.get(at) == tuple)
    }

    fn seek(&self, from: usize, tuple: u32) -> Option<usize> {
        let mut step = 1;
        let mut low = from;
        let mut high = from;
        while high < self.len && self.get(high) < tuple {
            low = high + 1;
            high += step;
            step *= 2;
        }
        let mut high = high.min(self.len);
        while low < high {
            let mid = low + (high - low) / 2;
            if self.get(mid) < tuple {
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        (low < self.len).then_some(low)
    }

    pub fn intersects(&self, other: &Extent<'_>) -> bool {
        let (small, large) = if self.len <= other.len {
            (self, other)
        } else {
            (other, self)
        };
        let mut from = 0;
        for tuple in small.iter() {
            match large.seek(from, tuple) {
                None => return false,
                Some(at) if large.get(at) == tuple => return true,
                Some(at) => from = at,
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    fn town(row: RowIndex, tier: PlaceLayer, parent: Option<u32>) -> Entry {
        Entry {
            row,
            point: [-860_000_000, 392_000_000],
            bbox: [-861_000_000, 391_000_000, -859_000_000, 393_000_000],
            parent,
            kind: Kind::Outline,
            tier: Some(tier),
            secondary: (tier == PlaceLayer::Locality).then_some(PlaceLayer::District),
            country: CountryCode::parse("US"),
            importance: 7,
            prominence: 3,
            reach: 0,
        }
    }

    fn written(dir: &TempDir, fingerprint: u64) -> PathBuf {
        let mut builder = Builder::default();
        let state = builder.add(town(10, PlaceLayer::Region, None), vec![5, 1, 9, 3]);
        let city = builder.add(town(42, PlaceLayer::Locality, Some(state)), vec![9, 3]);
        let postal = builder.add(
            Entry {
                kind: Kind::Postal,
                tier: None,
                secondary: None,
                parent: None,
                ..town(77, PlaceLayer::Place, None)
            },
            vec![],
        );
        builder.name("indiana".into(), state);
        builder.name("in".into(), state);
        builder.name("columbus".into(), city);
        builder.name("47201".into(), postal);
        builder.name("columbus".into(), city);
        let path = dir.join("pack.places");
        builder.write(&path, fingerprint).expect("write");
        path
    }

    #[test]
    fn a_table_reads_back_as_written() {
        let dir = TempDir::new("places-round-trip");
        let reader = Reader::open(&written(&dir, 0xfeed), 0xfeed).expect("open");
        assert_eq!(reader.len(), 3);
        assert_eq!(
            reader.entry(1).unwrap(),
            town(42, PlaceLayer::Locality, Some(0))
        );
        assert_eq!(reader.entry(2).unwrap().kind, Kind::Postal);
        assert_eq!(reader.entry(2).unwrap().tier, None);
        assert_eq!(
            reader.extent(0).unwrap().iter().collect::<Vec<_>>(),
            [1, 3, 5, 9]
        );
        assert_eq!(reader.extent(1).unwrap().iter().collect::<Vec<_>>(), [3, 9]);
        assert!(reader.extent(2).unwrap().is_empty());
        assert_eq!(reader.named("columbus"), [1]);
        assert_eq!(reader.named("in"), [0]);
        assert!(reader.named("ohio").is_empty());
        assert_eq!(reader.by_row(42).unwrap(), Some(1));
        assert_eq!(reader.by_row(43).unwrap(), None);
        assert!(reader.entry(3).is_err());
    }

    #[test]
    fn a_table_for_another_pack_is_refused() {
        let dir = TempDir::new("places-fingerprint");
        let error = Reader::open(&written(&dir, 1), 2).expect_err("refused");
        assert!(error.to_string().contains("was built for Pack"), "{error}");
    }

    #[test]
    fn a_truncated_or_damaged_table_is_refused() {
        let dir = TempDir::new("places-damaged");
        let path = written(&dir, 7);
        let bytes = fs::read(&path).unwrap();
        let cut = dir.join("cut.places");
        fs::write(&cut, &bytes[..bytes.len() - 1]).unwrap();
        let error = Reader::open(&cut, 7).expect_err("truncated");
        assert!(error.to_string().contains("holds"), "{error}");

        let mut far = bytes.clone();
        let extent_count = HEADER_BYTES + 40;
        far[extent_count..extent_count + 4].copy_from_slice(&100u32.to_le_bytes());
        let damaged = dir.join("far.places");
        fs::write(&damaged, &far).unwrap();
        let error = Reader::open(&damaged, 7).expect_err("out of bounds");
        assert!(
            error.to_string().contains("past the tuple arena"),
            "{error}"
        );

        let mut parent = bytes;
        let parent_at = HEADER_BYTES + 32;
        parent[parent_at..parent_at + 4].copy_from_slice(&9u32.to_le_bytes());
        let damaged = dir.join("parent.places");
        fs::write(&damaged, &parent).unwrap();
        let error = Reader::open(&damaged, 7).expect_err("parent");
        assert!(
            error.to_string().contains("parent past the table"),
            "{error}"
        );
    }

    #[test]
    fn extents_meet_only_where_they_share_a_tuple() {
        let dir = TempDir::new("places-extents");
        let reader = Reader::open(&written(&dir, 3), 3).expect("open");
        let state = reader.extent(0).unwrap();
        let city = reader.extent(1).unwrap();
        let none = reader.extent(2).unwrap();
        assert!(state.intersects(&city) && city.intersects(&state));
        assert!(!state.intersects(&none));
        assert!(state.contains(5) && !state.contains(4) && !state.contains(10));
    }
}
