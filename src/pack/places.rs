use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

use std::collections::HashMap;

use fst::{IntoStreamer, Map, MapBuilder, Streamer};
use memmap2::Mmap;
use rayon::prelude::*;

use crate::{
    country::CountryCode,
    error::{Error, IoPathExt, Result},
    pack::{self, RowIndex, lookup_tables::CancelCheck},
    parse::lattice::{dictionary::admin_aliases, dictionary_key},
    record::{Layer, PlaceLayer, context::TierSet},
};

const TUPLES_PER_TASK: u32 = 4096;
const BLOCKS_PER_TASK: u64 = 16;
const NAMED_SHARE: f64 = 0.2;
const NAMED_ROW: RowIndex = RowIndex::MAX;

const MAGIC: &[u8; 8] = b"OGPLACES";
pub const FORMAT_VERSION: u32 = 4;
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
    pub row: Option<RowIndex>,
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
        out.extend_from_slice(&self.row.unwrap_or(NAMED_ROW).to_le_bytes());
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

    fn row(bytes: &[u8]) -> RowIndex {
        u64::from_le_bytes(bytes[..8].try_into().expect("8"))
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
        let row = Self::row(bytes);
        Ok((
            Self {
                row: (row != NAMED_ROW).then_some(row),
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
        let temporary = path.with_extension(format!("places-{}", uuid::Uuid::new_v4()));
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

struct Found {
    row: RowIndex,
    layer: Layer,
    point: [i32; 2],
}

#[derive(Default)]
struct Membership {
    outlines: HashMap<RowIndex, Vec<u32>>,
    chains: HashMap<RowIndex, (Vec<u32>, TierSet)>,
}

fn places_and_postcodes(pack: &pack::Reader) -> Result<Vec<Found>> {
    let records = pack.records();
    let blocks = (0..records.block_count())
        .into_par_iter()
        .map(|block| {
            let mut found = Vec::new();
            records.block_points(block, |row, layer, lon, lat, _| {
                if layer.place_layer().is_some() || layer == Layer::Postcode {
                    found.push(Found {
                        row,
                        layer,
                        point: [lon, lat],
                    });
                }
                Ok(())
            })?;
            Ok(found)
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(blocks.into_iter().flatten().collect())
}

fn membership(pack: &pack::Reader, check_cancelled: CancelCheck<'_>) -> Result<Membership> {
    let tuples = u32::try_from(pack.manifest().context_tuple_count)
        .map_err(|_| corrupt("needs fewer than 2^32 context tuples"))?;
    let parts = (0..tuples.div_ceil(TUPLES_PER_TASK))
        .into_par_iter()
        .map(|task| {
            check_cancelled()?;
            let mut part = Membership::default();
            let first = task * TUPLES_PER_TASK;
            for tuple in first..(first + TUPLES_PER_TASK).min(tuples) {
                for area in pack.tuple_enclosing(tuple)? {
                    part.outlines.entry(area).or_default().push(tuple);
                }
                for entry in pack.tuple_chain(tuple)?.entries() {
                    let (held, tiers) = part.chains.entry(entry.record_id).or_default();
                    held.push(tuple);
                    for tier in entry.tiers.iter() {
                        tiers.insert(tier);
                    }
                }
            }
            Ok(part)
        })
        .collect::<Result<Vec<_>>>()?;
    let mut all = Membership::default();
    for part in parts {
        for (area, tuples) in part.outlines {
            all.outlines.entry(area).or_default().extend(tuples);
        }
        for (record, (tuples, tiers)) in part.chains {
            let (held, union) = all.chains.entry(record).or_default();
            held.extend(tuples);
            for tier in tiers.iter() {
                union.insert(tier);
            }
        }
    }
    Ok(all)
}

pub fn name_keys(pack: &pack::Reader, row: RowIndex, layer: Layer) -> Result<Vec<String>> {
    let records = pack.records();
    let written = if layer == Layer::Postcode {
        records.postcodes(row)?
    } else {
        records.names(row)?
    };
    let mut keys = Vec::<String>::new();
    let add = |key: String, keys: &mut Vec<String>| {
        if !keys.contains(&key) {
            keys.push(key);
        }
    };
    let languages = pack.language_names(row).map(str::to_string);
    let names = written.into_iter().chain(languages).collect::<Vec<_>>();
    let shortened = if layer == Layer::Postcode {
        Vec::new()
    } else {
        names.iter().flat_map(|name| unqualified(name)).collect()
    };
    for key in names
        .into_iter()
        .chain(shortened)
        .filter_map(|name| dictionary_key(&name))
    {
        if layer != Layer::Postcode {
            for alias in admin_aliases(&key) {
                add(alias, &mut keys);
            }
        }
        add(key, &mut keys);
    }
    let codes = [pack.subdivision_code(row), pack.plate_code(row)];
    for code in codes.into_iter().flatten() {
        add_code(code, &mut keys);
        if let Some((_, local)) = code.split_once('-') {
            add_code(local, &mut keys);
        }
    }
    if layer == Layer::Country
        && let Some(code) = pack.country_code(row)
    {
        add_code(code.as_str(), &mut keys);
    }
    Ok(keys)
}

fn unqualified(name: &str) -> Vec<String> {
    let words = name.split_whitespace().collect::<Vec<_>>();
    let capital = |word: &str| word.chars().next().is_some_and(char::is_uppercase);
    let lower = |word: &str| word.chars().next().is_some_and(char::is_lowercase);
    let mut forms = Vec::new();
    if let Some(open) = words.iter().position(|word| word.starts_with('('))
        && open > 0
        && words[open..].last().is_some_and(|word| word.ends_with(')'))
    {
        forms.push(words[..open].join(" "));
    }
    if !capital(words.first().copied().unwrap_or_default()) {
        return forms;
    }
    let mut at = 1;
    while at < words.len() {
        if !lower(words[at]) {
            at += 1;
            continue;
        }
        let start = at;
        while at < words.len() && lower(words[at]) {
            at += 1;
        }
        if at < words.len() && capital(words[at]) {
            let mut kept = words[..start].to_vec();
            kept.extend_from_slice(&words[at..]);
            forms.push(kept.join(" "));
            if words[at - 1].ends_with('.') {
                forms.push(words[..start].join(" "));
            }
        }
    }
    forms
}

fn add_code(code: &str, keys: &mut Vec<String>) {
    if let Some(key) = dictionary_key(code)
        && !keys.contains(&key)
    {
        keys.push(key);
    }
}

struct Made {
    entry: Entry,
    parent: Option<RowIndex>,
    extent: Vec<u32>,
    names: Vec<String>,
}

fn made(pack: &pack::Reader, found: &Found, membership: &Membership) -> Result<Made> {
    let records = pack.records();
    let own = records.header(found.row)?.context;
    let chain = own
        .map(|reference| pack.tuple_chain(reference.tuple_id))
        .transpose()?
        .unwrap_or_default();
    let tier = found.layer.place_layer();
    let (kind, mut extent) = if found.layer == Layer::Postcode {
        (Kind::Postal, Vec::new())
    } else if let Some(outline) = membership.outlines.get(&found.row) {
        (Kind::Outline, outline.clone())
    } else {
        let held = membership.chains.get(&found.row);
        (
            Kind::Dot,
            held.map(|(tuples, _)| tuples.clone()).unwrap_or_default(),
        )
    };
    if extent.is_empty() {
        extent.extend(own.map(|reference| reference.tuple_id));
    }
    let secondary = membership
        .chains
        .get(&found.row)
        .and_then(|(_, tiers)| tiers.iter().find(|held| Some(*held) != tier));
    let country = if found.layer == Layer::Country {
        pack.country_code(found.row)
    } else {
        chain
            .country_record_id()
            .and_then(|country| pack.country_code(country))
    };
    let parent = chain
        .entries()
        .iter()
        .rev()
        .find(|entry| {
            entry.record_id != found.row
                && tier.is_none_or(|tier| entry.tiers.outermost().is_some_and(|held| held < tier))
        })
        .map(|entry| entry.record_id);
    let prominence = records.prominence(found.row)?.unwrap_or_default();
    let bbox = pack.area_bbox(found.row).unwrap_or([
        found.point[0],
        found.point[1],
        found.point[0],
        found.point[1],
    ]);
    Ok(Made {
        entry: Entry {
            row: Some(found.row),
            point: found.point,
            bbox,
            parent: None,
            kind,
            tier,
            secondary,
            country,
            importance: prominence.importance,
            prominence: prominence.to_byte(),
            reach: 0,
        },
        parent,
        extent,
        names: name_keys(pack, found.row, found.layer)?,
    })
}

#[derive(Default)]
struct Written {
    names: HashMap<(String, u32), (u32, [i32; 2])>,
    totals: HashMap<u32, u32>,
}

fn written_towns(pack: &pack::Reader, check_cancelled: CancelCheck<'_>) -> Result<Written> {
    let records = pack.records();
    let blocks = records.block_count();
    let parts = (0..blocks.div_ceil(BLOCKS_PER_TASK))
        .into_par_iter()
        .map(|task| {
            check_cancelled()?;
            let mut part = Written::default();
            let first = task * BLOCKS_PER_TASK;
            for block in first..(first + BLOCKS_PER_TASK).min(blocks) {
                let mut addresses = Vec::new();
                records.block_points(block, |row, layer, lon, lat, _| {
                    if layer == Layer::Address {
                        addresses.push((row, [lon, lat]));
                    }
                    Ok(())
                })?;
                for (row, point) in addresses {
                    let Some(tuple) = records.header(row)?.context.map(|context| context.tuple_id)
                    else {
                        continue;
                    };
                    let Some(key) = records
                        .address_locality(row)?
                        .and_then(|locality| dictionary_key(&locality))
                    else {
                        continue;
                    };
                    *part.totals.entry(tuple).or_default() += 1;
                    part.names.entry((key, tuple)).or_insert((0, point)).0 += 1;
                }
            }
            Ok(part)
        })
        .collect::<Result<Vec<_>>>()?;
    let mut all = Written::default();
    for part in parts {
        for (tuple, count) in part.totals {
            *all.totals.entry(tuple).or_default() += count;
        }
        for (key, (count, point)) in part.names {
            all.names.entry(key).or_insert((0, point)).0 += count;
        }
    }
    Ok(all)
}

fn named_entries(written: Written) -> Vec<(String, Entry, Vec<u32>)> {
    let Written { names, totals } = written;
    let mut kept = BTreeMap::<String, (Vec<u32>, (u32, [i32; 2]))>::new();
    for ((key, tuple), (count, point)) in names {
        let total = totals.get(&tuple).copied().unwrap_or(count);
        if f64::from(count) < f64::from(total) * NAMED_SHARE {
            continue;
        }
        let (extent, best) = kept.entry(key).or_default();
        extent.push(tuple);
        if count > best.0 {
            *best = (count, point);
        }
    }
    kept.into_iter()
        .map(|(key, (extent, (_, point)))| {
            let entry = Entry {
                row: None,
                point,
                bbox: [point[0], point[1], point[0], point[1]],
                parent: None,
                kind: Kind::Named,
                tier: None,
                secondary: None,
                country: None,
                importance: 0,
                prominence: 0,
                reach: 0,
            };
            (key, entry, extent)
        })
        .collect()
}

pub fn build(pack: &pack::Reader) -> Result<Builder> {
    build_while(pack, &|| Ok(()))
}

pub(crate) fn build_while(
    pack: &pack::Reader,
    check_cancelled: CancelCheck<'_>,
) -> Result<Builder> {
    let found = places_and_postcodes(pack)?;
    let membership = membership(pack, check_cancelled)?;
    let made = found
        .par_iter()
        .map(|found| {
            check_cancelled()?;
            made(pack, found, &membership)
        })
        .collect::<Result<Vec<_>>>()?;
    drop(membership);
    let rows = made
        .iter()
        .map(|made| made.entry.row.unwrap_or(NAMED_ROW))
        .collect::<Vec<_>>();
    let mut builder = Builder::default();
    for Made {
        mut entry,
        parent,
        extent,
        names,
    } in made
    {
        entry.parent = parent
            .and_then(|parent| rows.binary_search(&parent).ok())
            .map(|at| u32::try_from(at).expect("fewer than 2^32 places"));
        let id = builder.add(entry, extent);
        for key in names {
            builder.name(key, id);
        }
    }
    for (key, entry, extent) in named_entries(written_towns(pack, check_cancelled)?) {
        let id = builder.add(entry, extent);
        builder.name(key, id);
    }
    Ok(builder)
}

pub fn load(pack: &pack::Reader) -> Result<Reader> {
    let path = sidecar_path(pack.path());
    let fingerprint = pack.container().fingerprint();
    if let Ok(table) = Reader::open(&path, fingerprint) {
        return Ok(table);
    }
    let started = std::time::Instant::now();
    build(pack)?
        .write(&path, fingerprint)
        .map_err(|error| {
            Error::Inconsistent(format!(
                "the place table {} is missing or out of date and could not be written ({error}); run `open-geocode pack places --pack {}` where the Pack's folder is writable",
                path.display(),
                pack.path().display()
            ))
        })?;
    eprintln!(
        "built the place table {} in {:.1} s",
        path.display(),
        started.elapsed().as_secs_f64()
    );
    Reader::open(&path, fingerprint)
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
        Entry::get(self.entry_bytes(id)?)
    }

    fn entry_bytes(&self, id: usize) -> Result<&[u8]> {
        if id >= self.entries {
            return Err(Error::IdOutOfRange {
                what: "place",
                id: id as u64,
            });
        }
        let at = HEADER_BYTES + id * ENTRY_BYTES;
        Ok(&self.bytes[at..at + ENTRY_BYTES])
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

    pub fn exact(&self, name: &str) -> Vec<u32> {
        dictionary_key(name).map_or_else(Vec::new, |key| self.named(&key))
    }

    pub fn within(&self, name: &str, container: u32) -> Result<Vec<u32>> {
        let container = self.extent(container)?;
        let mut found = Vec::new();
        for entry in self.exact(name) {
            if self.extent(entry)?.intersects(&container) {
                found.push(entry);
            }
        }
        Ok(found)
    }

    pub fn holds(&self, entry: u32, tuple: u32) -> Result<bool> {
        Ok(self.extent(entry)?.contains(tuple))
    }

    pub fn prefix(&self, prefix: &str, near: Option<[i32; 2]>, limit: usize) -> Result<Vec<u32>> {
        let Some(key) = dictionary_key(prefix) else {
            return Ok(Vec::new());
        };
        let mut stream = self
            .names
            .search(fst::Automaton::starts_with(fst::automaton::Str::new(&key)))
            .into_stream();
        let mut heap = std::collections::BinaryHeap::new();
        let mut seen = std::collections::HashSet::new();
        while let Some((_, value)) = stream.next() {
            for id in self.list(value) {
                if !seen.insert(id) {
                    continue;
                }
                let entry = self.entry(id)?;
                let away = near.map_or(0, |[lon, lat]| {
                    crate::util::geo::haversine_m(
                        f64::from(lon) / 1e7,
                        f64::from(lat) / 1e7,
                        f64::from(entry.point[0]) / 1e7,
                        f64::from(entry.point[1]) / 1e7,
                    ) as u64
                });
                heap.push((std::cmp::Reverse(entry.importance), away, id));
                if heap.len() > limit {
                    heap.pop();
                }
            }
        }
        Ok(heap
            .into_sorted_vec()
            .into_iter()
            .map(|(_, _, id)| id)
            .collect())
    }

    pub fn by_row(&self, row: RowIndex) -> Result<Option<u32>> {
        let (mut low, mut high) = (0usize, self.entries);
        while low < high {
            let mid = low + (high - low) / 2;
            let held = Entry::row(self.entry_bytes(mid)?);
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
            row: Some(row),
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
    fn sparse_place_rows_round_trip_through_the_row_index() {
        let dir = TempDir::new("sparse-places");
        let path = dir.join("pack.places");
        let mut builder = Builder::default();
        for index in 0..128 {
            builder.add(town(index * 19 + 1, PlaceLayer::Locality, None), vec![]);
        }
        builder.write(&path, 42).expect("write");
        let table = Reader::open(&path, 42).expect("open");
        for row in 0..=128 * 19 {
            let expected = (row % 19 == 1).then_some((row / 19) as u32);
            assert_eq!(table.by_row(row).expect("lookup"), expected);
        }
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

    #[test]
    fn lookups_answer_by_name_container_prefix_and_tuple() {
        let dir = TempDir::new("places-lookups");
        let mut builder = Builder::default();
        let indiana = builder.add(town(10, PlaceLayer::Region, None), vec![1, 3, 5, 9]);
        let ohio = builder.add(town(11, PlaceLayer::Region, None), vec![20, 21]);
        let in_indiana = builder.add(town(42, PlaceLayer::Locality, Some(indiana)), vec![3, 9]);
        let in_ohio = builder.add(
            Entry {
                importance: 9,
                ..town(43, PlaceLayer::Locality, Some(ohio))
            },
            vec![21],
        );
        let near = builder.add(
            Entry {
                point: [-850_000_000, 400_000_000],
                ..town(44, PlaceLayer::Locality, Some(ohio))
            },
            vec![20],
        );
        for (key, entry) in [
            ("indiana", indiana),
            ("columbus", in_indiana),
            ("columbus", in_ohio),
            ("columbia", near),
        ] {
            builder.name(key.into(), entry);
        }
        let path = dir.join("lookups.places");
        builder.write(&path, 5).expect("write");
        let table = Reader::open(&path, 5).expect("open");

        assert_eq!(table.exact("Columbus"), [in_indiana, in_ohio]);
        assert_eq!(table.within("COLUMBUS", indiana).unwrap(), [in_indiana]);
        assert_eq!(table.within("columbus", ohio).unwrap(), [in_ohio]);
        assert!(table.within("ohio", indiana).unwrap().is_empty());
        assert_eq!(
            table.prefix("colum", None, 3).unwrap(),
            [in_ohio, in_indiana, near]
        );
        assert_eq!(
            table
                .prefix("colum", Some([-850_000_000, 400_000_000]), 2)
                .unwrap(),
            [in_ohio, near],
        );
        assert!(table.holds(in_indiana, 9).unwrap() && !table.holds(in_indiana, 5).unwrap());
    }

    mod from_a_pack {
        use super::*;
        use crate::record::{
            ObjectType,
            PlaceLayer::{Locality, Neighbourhood, Region},
        };
        use crate::search::test_corpus::{address_record, chain, corpus, place, write_located};

        fn enclosed(
            tiers: &[(PlaceLayer, RowIndex)],
            enclosing: &[RowIndex],
        ) -> Option<crate::pack::RecordContext> {
            let mut context = chain(tiers)?;
            context.enclosing = enclosing.to_vec();
            Some(context)
        }

        #[test]
        fn each_place_holds_the_tuples_its_outline_or_town_slot_covers() {
            let mut rows = HashMap::new();
            let dir = corpus("places-from-a-pack", |writer| {
                let indiana = place(
                    writer,
                    Region,
                    "Indiana",
                    ObjectType::Relation,
                    1,
                    [-86.1, 39.8],
                    None,
                );
                let ohio = place(
                    writer,
                    Region,
                    "Ohio",
                    ObjectType::Relation,
                    2,
                    [-83.0, 40.0],
                    None,
                );
                let town = place(
                    writer,
                    Locality,
                    "Columbus",
                    ObjectType::Relation,
                    3,
                    [-85.92, 39.2],
                    enclosed(&[(Region, indiana)], &[indiana]),
                );
                let namesake = place(
                    writer,
                    Neighbourhood,
                    "Columbus",
                    ObjectType::Node,
                    4,
                    [-83.1, 40.1],
                    enclosed(&[(Region, ohio)], &[ohio]),
                );
                let first = write_located(
                    writer,
                    address_record("osm:node:10", "100", "Main Street", None, None),
                    [-85.92, 39.2],
                    enclosed(&[(Region, indiana), (Locality, town)], &[town, indiana]),
                );
                write_located(
                    writer,
                    address_record("osm:node:11", "5", "Elm Street", None, None),
                    [-83.1, 40.1],
                    enclosed(&[(Region, ohio), (Neighbourhood, namesake)], &[ohio]),
                );
                rows.extend([
                    ("indiana", indiana),
                    ("ohio", ohio),
                    ("town", town),
                    ("namesake", namesake),
                    ("house", first),
                ]);
            });
            let pack = pack::Reader::open(&dir).expect("pack");
            let path = dir.join("table.places");
            build(&pack).expect("build").write(&path, 9).expect("write");
            let table = Reader::open(&path, 9).expect("open");
            let id = |name: &str| table.by_row(rows[name]).unwrap().expect(name);
            let tuple_of = |row: RowIndex| {
                pack.records()
                    .header(row)
                    .unwrap()
                    .context
                    .unwrap()
                    .tuple_id
            };
            let house = tuple_of(rows["house"]);

            let mut columbus = table.named("columbus");
            columbus.sort_unstable();
            let mut expected = vec![id("town"), id("namesake")];
            expected.sort_unstable();
            assert_eq!(
                columbus, expected,
                "a namesake neighbourhood leaves the town in place"
            );

            let town = table.entry(id("town")).unwrap();
            assert_eq!((town.kind, town.tier), (Kind::Outline, Some(Locality)));
            assert_eq!(town.parent, Some(id("indiana")));
            assert_eq!(
                table.extent(id("town")).unwrap().iter().collect::<Vec<_>>(),
                [house]
            );
            assert!(table.extent(id("indiana")).unwrap().contains(house));

            let namesake = table.entry(id("namesake")).unwrap();
            assert_eq!(namesake.kind, Kind::Dot);
            let elm = table.extent(id("namesake")).unwrap();
            assert_eq!(elm.len(), 1);
            assert!(table.extent(id("ohio")).unwrap().contains(elm.get(0)));

            let indiana = table.extent(id("indiana")).unwrap();
            let within = table
                .named("columbus")
                .into_iter()
                .filter(|&entry| table.extent(entry).unwrap().intersects(&indiana))
                .collect::<Vec<_>>();
            assert_eq!(within, [id("town")]);
        }

        #[test]
        fn a_searcher_builds_a_missing_or_stale_table_beside_the_pack() {
            let dir = corpus("places-load", |writer| {
                place(
                    writer,
                    Region,
                    "Indiana",
                    ObjectType::Relation,
                    1,
                    [-86.1, 39.8],
                    None,
                );
            });
            let pack = pack::Reader::open(&dir).expect("pack");
            let path = sidecar_path(pack.path());
            let searcher = crate::search::TextSearcher::open(&dir).expect("searcher");
            assert_eq!(searcher.place_table().exact("indiana").len(), 1);
            assert!(path.exists(), "written beside the Pack");

            Builder::default().write(&path, 1).expect("stale");
            assert!(Reader::open(&path, pack.container().fingerprint()).is_err());
            let searcher = crate::search::TextSearcher::open(&dir).expect("searcher");
            assert_eq!(searcher.place_table().len(), 1, "rebuilt for this Pack");
        }

        #[test]
        fn a_tagger_opens_without_a_table_and_never_writes_one() {
            use crate::parse::lattice::{LatticeTagger, PlaceNesting};
            let dir = corpus("places-tagger", |writer| {
                let indiana = place(
                    writer,
                    Region,
                    "Indiana",
                    ObjectType::Relation,
                    1,
                    [-86.1, 39.8],
                    None,
                );
                let town = place(
                    writer,
                    Locality,
                    "Columbus",
                    ObjectType::Relation,
                    2,
                    [-85.92, 39.2],
                    enclosed(&[(Region, indiana)], &[indiana]),
                );
                let mut house =
                    address_record("osm:node:10", "100", "Main Street", Some("Columbus"), None);
                house.address.region = Some("Indiana".to_string());
                write_located(
                    writer,
                    house,
                    [-85.92, 39.2],
                    enclosed(&[(Region, indiana), (Locality, town)], &[town, indiana]),
                );
            });
            let pack = pack::Reader::open(&dir).expect("pack");
            let path = sidecar_path(pack.path());
            std::fs::remove_file(&path).expect("the table the build left behind");
            let nesting = || {
                let tagger = LatticeTagger::open(&dir).expect("tagger");
                tagger.parse("100 main street, columbus, indiana")[0].nesting
            };

            assert_eq!(nesting(), PlaceNesting::Unchecked);
            assert!(!path.exists(), "no table is written beside the Pack");

            build(&pack)
                .expect("build")
                .write(&path, pack.container().fingerprint())
                .expect("write");
            assert_eq!(nesting(), PlaceNesting::Nested);
        }

        #[test]
        fn a_town_name_written_on_most_addresses_of_a_tuple_names_that_tuple() {
            let mut rows = HashMap::new();
            let dir = corpus("places-named", |writer| {
                let utah = place(
                    writer,
                    Region,
                    "Utah",
                    ObjectType::Relation,
                    1,
                    [-111.9, 40.6],
                    None,
                );
                let tellerton = place(
                    writer,
                    Locality,
                    "Tellerton",
                    ObjectType::Relation,
                    2,
                    [-111.94, 40.66],
                    enclosed(&[(Region, utah)], &[utah]),
                );
                let chain =
                    || enclosed(&[(Region, utah), (Locality, tellerton)], &[tellerton, utah]);
                for (id, locality) in [
                    (10, "Stone Lake City"),
                    (11, "Stone Lake City"),
                    (12, "Stone Lake City"),
                    (13, "Tellerton"),
                    (14, "Tellerton"),
                    (15, "Tellerton"),
                    (16, "Tellerton"),
                    (17, "Tellerton"),
                    (18, "Tellerton"),
                    (19, "Tellerton"),
                    (20, "Marrow"),
                ] {
                    let row = write_located(
                        writer,
                        address_record(
                            &format!("osm:node:{id}"),
                            "6101",
                            "Wren Court",
                            Some(locality),
                            Some("84123"),
                        ),
                        [-111.94, 40.66],
                        chain(),
                    );
                    rows.insert(id, row);
                }
                place(
                    writer,
                    Neighbourhood,
                    "Woodland Acres",
                    ObjectType::Node,
                    3,
                    [-111.9, 40.6],
                    enclosed(&[(Region, utah)], &[utah]),
                );
            });
            let pack = pack::Reader::open(&dir).expect("pack");
            let path = dir.join("named.places");
            build(&pack).expect("build").write(&path, 4).expect("write");
            let table = Reader::open(&path, 4).expect("open");
            let tuple = pack
                .records()
                .header(rows[&10])
                .unwrap()
                .context
                .unwrap()
                .tuple_id;
            let named = |key: &str| {
                table
                    .named(key)
                    .into_iter()
                    .filter(|&id| table.entry(id).unwrap().kind == Kind::Named)
                    .collect::<Vec<_>>()
            };
            let [stone_lake] = named("stone lake city")[..] else {
                panic!("one written town");
            };
            assert!(
                table.holds(stone_lake, tuple).unwrap(),
                "three of eleven is past the share"
            );
            assert!(named("marrow").is_empty(), "one of eleven is not");
            assert_eq!(table.entry(stone_lake).unwrap().row, None);
            assert!(table.exact("wa").is_empty(), "initials are no name");
        }

        #[test]
        fn a_town_named_with_a_qualifier_goes_by_its_shorter_names() {
            let mut rows = HashMap::new();
            let dir = corpus("places-qualified", |writer| {
                for (id, name) in [
                    (1, "Feldmark am Weiher"),
                    (2, "Brockel (QX)"),
                    (3, "Radlingen b. Aarstedt"),
                    (4, "Rio de Tellmoor"),
                    (5, "New Tellmoor City"),
                ] {
                    let row = place(
                        writer,
                        Locality,
                        name,
                        ObjectType::Relation,
                        id,
                        [8.0, 47.0],
                        None,
                    );
                    rows.insert(id, row);
                }
            });
            let pack = pack::Reader::open(&dir).expect("pack");
            let path = dir.join("qualified.places");
            build(&pack).expect("build").write(&path, 4).expect("write");
            let table = Reader::open(&path, 4).expect("open");
            let rows_named = |key: &str| {
                table
                    .named(key)
                    .into_iter()
                    .filter_map(|id| table.entry(id).unwrap().row)
                    .collect::<Vec<_>>()
            };
            assert_eq!(rows_named("feldmark weiher"), [rows[&1]]);
            assert!(
                rows_named("feldmark").is_empty(),
                "a connector is no 'near'"
            );
            assert_eq!(rows_named("brockel"), [rows[&2]]);
            assert_eq!(rows_named("radlingen aarstedt"), [rows[&3]]);
            assert_eq!(rows_named("radlingen"), [rows[&3]]);
            assert_eq!(rows_named("rio tellmoor"), [rows[&4]]);
            assert!(rows_named("rio").is_empty());
            assert!(rows_named("new city").is_empty(), "capitalised words stay");
        }
    }
}
