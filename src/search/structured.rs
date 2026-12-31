mod by_cell;
pub(crate) mod keys;
mod packed;
mod places;

use std::{
    cmp::Ordering,
    fs,
    io::{BufWriter, Read, Seek, SeekFrom, Write},
    path::Path,
    sync::{Arc, OnceLock},
};

use fst::{IntoStreamer, Map, MapBuilder, Streamer};
use memmap2::Mmap;
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use tantivy::{DocId, Index};
use xxhash_rust::xxh3::xxh3_64_with_seed;

use self::{
    by_cell::{CellStreets, CellStreetsWriter},
    keys::KeySource,
    packed::{List, decode_ascending, encode_ascending, encode_list},
    places::{PlaceTable, PlaceTableWriter, encode_cells},
};
use crate::{
    container::{Bytes, Container},
    error::{Error, IoPathExt, Result},
    extsort::{ExternalSorter, Sorted, Spill},
    memory::{MemoryBudget, Reservation},
    pack::{self, Content, NewSection, lookup_tables::SectionBuild},
    util::{
        codec::{get_bytes, put_bytes},
        ordered::map_in_order,
    },
};

pub(crate) const SEPARATOR: u8 = 0x1f;
const CELL_TAG: u8 = b'C';
const PLACE_TAG: u8 = b'P';
const STREET_TAG: u8 = b'Z';
const CHUNK_DOCUMENTS: u32 = 4096;
const META_FILE: &str = "meta.json";
const STREET_FILE: &str = "streets.fst";
const LISTS_FILE: &str = "docs.u32";
const DOC_CELLS_FILE: &str = "doc-cells.u32";
const PLACE_FILE: &str = "places.fst";
const PLACE_RECORDS_FILE: &str = "places.rec";
const PLACE_CELLS_FILE: &str = "places.u32";
const CELL_STREET_FILE: &str = "cell-streets.fst";
pub(crate) const SECTIONS: [(&str, &str); 7] = [
    ("streets/meta", META_FILE),
    ("streets/keys", STREET_FILE),
    ("streets/lists", LISTS_FILE),
    ("gazetteer/names", PLACE_FILE),
    ("gazetteer/places", PLACE_RECORDS_FILE),
    ("gazetteer/cells", PLACE_CELLS_FILE),
    ("streets/by_cell", CELL_STREET_FILE),
];
const SECTION_VERSION: u32 = 2;
const LENGTH_BITS: u32 = 24;
pub(crate) const PLACE_CELLS: usize = 4096;
pub(crate) const AREA_CELLS: usize = 1024;

const ROW_E7: i64 = 90_000;
pub(crate) const ROWS: u32 = 20_000;
const EQUATOR_COLUMNS: f64 = 40_000.0;

pub(crate) fn columns(row: u32) -> u32 {
    static COLUMNS: OnceLock<Vec<u32>> = OnceLock::new();
    COLUMNS.get_or_init(|| {
        (0..ROWS)
            .map(|row| {
                let middle = (f64::from(row) + 0.5) * ROW_E7 as f64 / 1e7 - 90.0;
                ((EQUATOR_COLUMNS * middle.to_radians().cos()).floor() as u32).max(1)
            })
            .collect()
    })[row.min(ROWS - 1) as usize]
}

fn row_of(lat: i32) -> u32 {
    ((i64::from(lat) + 900_000_000) / ROW_E7).clamp(0, i64::from(ROWS) - 1) as u32
}

fn column_of(row: u32, lon: i32) -> u32 {
    let count = i64::from(columns(row));
    ((i64::from(lon) + 1_800_000_000) * count / 3_600_000_000).clamp(0, count - 1) as u32
}

pub(crate) fn cell(lon: i32, lat: i32) -> u32 {
    let row = row_of(lat);
    (row << 16) | column_of(row, lon)
}

pub(crate) fn cell_box(cell: u32) -> [i32; 4] {
    let (row, column) = (cell >> 16, i64::from(cell & 0xFFFF));
    let count = i64::from(columns(row));
    let south = i64::from(row) * ROW_E7 - 900_000_000;
    let west = column * 3_600_000_000 / count - 1_800_000_000;
    let east = (column + 1) * 3_600_000_000 / count - 1_800_000_000;
    [
        west as i32,
        south as i32,
        east.min(i64::from(i32::MAX)) as i32,
        (south + ROW_E7).min(i64::from(i32::MAX)) as i32,
    ]
}

pub(crate) fn ring(cell: u32) -> Vec<u32> {
    let mut cells = neighbours(cell).collect::<Vec<_>>();
    cells.sort_unstable();
    cells.dedup();
    cells
}

fn neighbours(cell: u32) -> impl Iterator<Item = u32> {
    let (row, column) = (cell >> 16, cell & 0xFFFF);
    let count = u64::from(columns(row));
    (row.saturating_sub(1)..=(row + 1).min(ROWS - 1)).flat_map(move |near| {
        let near_count = u64::from(columns(near));
        let first = u64::from(column) * near_count / count;
        let last = ((u64::from(column) + 1) * near_count).div_ceil(count);
        (first as i64 - 1..=last as i64).map(move |at| {
            let wrapped = at.rem_euclid(near_count as i64) as u32;
            (near << 16) | wrapped
        })
    })
}

pub(crate) fn box_cells(extent: [i32; 4], limit: usize) -> Option<Vec<u32>> {
    let mut cells = Vec::new();
    for (row, west, east) in box_rows(extent) {
        for column in west..=east {
            if cells.len() == limit {
                return None;
            }
            cells.push((row << 16) | column);
        }
    }
    Some(cells)
}

pub(crate) fn box_rows(extent: [i32; 4]) -> impl Iterator<Item = (u32, u32, u32)> {
    let [west, south, east, north] = extent;
    (row_of(south)..=row_of(north))
        .map(move |row| (row, column_of(row, west), column_of(row, east)))
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Meta {
    segments: Vec<(String, u32)>,
    max_doc: u32,
    keyed_documents: u64,
    street_keys: u64,
    second_street_keys: u64,
    place_keys: u64,
    capped_places: u64,
    place_cells: [u64; 4],
    cell_street_keys: u64,
    cell_street_names: u64,
    shared_street_lists: u64,
    entries: u64,
}

pub struct StructuredIndex {
    streets: Map<Bytes>,
    lists: Bytes,
    places: Map<Bytes>,
    place_records: Bytes,
    place_table: PlaceTable,
    place_cells: Bytes,
    cell_streets: CellStreets,
}

pub(crate) const LAYER_ADDRESS: u8 = 1;
pub(crate) const LAYER_INTERPOLATION: u8 = 2;
pub(crate) const LAYER_STREET: u8 = 3;
pub(crate) const LAYER_POI: u8 = 4;

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

impl std::fmt::Debug for StructuredIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StructuredIndex")
            .field("street_keys", &self.streets.len())
            .field("place_keys", &self.places.len())
            .field("street_cells", &self.cell_streets.len())
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StreetList {
    pub(crate) country: String,
    street: String,
    docs: List,
}

impl StreetList {
    pub(crate) fn len(&self) -> usize {
        self.docs.len()
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Place {
    pub(crate) country: String,
    pub(crate) extent: [i32; 4],
    cells: Option<List>,
}

impl Place {
    pub(crate) fn capped(&self) -> bool {
        self.cells.is_none()
    }

    pub(crate) fn cell_count(&self) -> usize {
        self.cells.as_ref().map_or(0, |cells| cells.len())
    }
}

type Visit<'a> = dyn FnMut(&[u8], &[u8], u64) + 'a;

fn map_file(path: &Path) -> Result<Mmap> {
    let file = fs::File::open(path).at("failed to open", path)?;
    // SAFETY: a build's scratch file, written before it is mapped and
    // removed after the Pack holds it.
    Ok(unsafe { Mmap::map(&file)? })
}

fn country_wanted(countries: &[String], country: &[u8]) -> bool {
    countries.is_empty()
        || countries
            .iter()
            .any(|wanted| wanted.as_bytes().eq_ignore_ascii_case(country))
}

impl StructuredIndex {
    pub fn open(container: &Container) -> Result<Option<Self>> {
        if !container.sections().contains_key(SECTIONS[0].0) {
            return Ok(None);
        }
        let section = |at: usize| container.section(SECTIONS[at].0, SECTION_VERSION);
        let place_records = section(4)?;
        Ok(Some(Self {
            streets: Map::new(section(1)?)?,
            lists: section(2)?,
            places: Map::new(section(3)?)?,
            place_table: PlaceTable::open(&place_records)?,
            place_records,
            place_cells: section(5)?,
            cell_streets: CellStreets::open(section(6)?)?,
        }))
    }

    pub(crate) fn street_lists(&self, street: &str, countries: &[String]) -> Vec<StreetList> {
        let mut found = self.street_lists_keyed(street, countries);
        for other in direction_spellings(street) {
            for list in self.street_lists_keyed(&other, countries) {
                if !found.contains(&list) {
                    found.push(list);
                }
            }
        }
        found
    }

    fn street_lists_keyed(&self, street: &str, countries: &[String]) -> Vec<StreetList> {
        let mut found = Vec::new();
        scan(
            &self.streets,
            street,
            countries,
            &mut |named, country, value| {
                let (Ok(offset), Ok(len)) = (
                    usize::try_from(value >> LENGTH_BITS),
                    usize::try_from(value & ((1 << LENGTH_BITS) - 1)),
                ) else {
                    return;
                };
                if let Some(docs) = List::open(&self.lists, offset, len) {
                    found.push(StreetList {
                        country: String::from_utf8_lossy(country).into_owned(),
                        street: String::from_utf8_lossy(named).into_owned(),
                        docs,
                    });
                }
            },
        );
        found
    }

    pub(crate) fn list_doc(&self, list: &StreetList, index: usize) -> DocId {
        list.docs.get(&self.lists, index)
    }

    pub(crate) fn places(&self, name: &str, countries: &[String]) -> Vec<Place> {
        let mut found = Vec::new();
        scan(&self.places, name, countries, &mut |_, country, value| {
            let Some(entry) = self
                .place_table
                .get(&self.place_records, &self.place_cells, value)
            else {
                return;
            };
            found.push(Place {
                country: String::from_utf8_lossy(country).into_owned(),
                extent: entry.extent,
                cells: entry.cells,
            });
        });
        found
    }

    pub(super) fn place_ring(&self, place: &Place) -> impl Iterator<Item = u32> + '_ {
        place
            .cells
            .into_iter()
            .flat_map(|cells| cells.values(&self.place_cells))
            .flat_map(neighbours)
    }

    pub(crate) fn place_holds(&self, place: &Place, cell: u32, lon: i32, lat: i32) -> bool {
        let Some(cells) = place.cells else {
            let [west, south, east, north] = place.extent;
            return (west..=east).contains(&lon) && (south..=north).contains(&lat);
        };
        let at = |index: usize| cells.get(&self.place_cells, index);
        neighbours(cell).any(|near| {
            let (mut low, mut high) = (0, cells.len());
            while low < high {
                let middle = (low + high) / 2;
                match at(middle).cmp(&near) {
                    std::cmp::Ordering::Less => low = middle + 1,
                    std::cmp::Ordering::Greater => high = middle,
                    std::cmp::Ordering::Equal => return true,
                }
            }
            false
        })
    }

    pub(crate) fn streets_in(&self, cells: &[u32], countries: &[String]) -> Vec<String> {
        self.cell_streets
            .streets_in(cells, |country| country_wanted(countries, country))
    }
}

pub(super) fn cell_ranges(
    len: usize,
    cell_of: impl Fn(usize) -> u32,
) -> impl FnMut(u32, u32) -> (usize, usize) {
    let mut previous = 0;
    let mut low = 0;
    let mut next = None;
    let mut bound = move |wanted: u32| {
        if wanted < previous {
            low = 0;
            next = None;
        }
        previous = wanted;
        if next.is_some_and(|cell| cell >= wanted) {
            return low;
        }
        next = None;
        let mut high = len;
        while low < high {
            let middle = (low + high) / 2;
            let cell = cell_of(middle);
            if cell < wanted {
                low = middle + 1;
            } else {
                high = middle;
                next = Some(cell);
            }
        }
        low
    };
    move |first, last| (bound(first), bound(last.saturating_add(1)))
}

fn scan(map: &Map<Bytes>, word: &str, countries: &[String], visit: &mut Visit<'_>) {
    let mut lower = word.as_bytes().to_vec();
    lower.push(SEPARATOR);
    let mut upper = lower.clone();
    *upper.last_mut().expect("separator pushed") = SEPARATOR + 1;
    let mut stream = map.range().ge(&lower).lt(&upper).into_stream();
    while let Some((key, value)) = stream.next() {
        if let Some(at) = key.iter().rposition(|byte| *byte == SEPARATOR)
            && country_wanted(countries, &key[at + 1..])
        {
            visit(&key[..at], &key[at + 1..], value);
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Keyed {
    pub(crate) cell: u32,
    pub(crate) countries: Vec<String>,
    pub(crate) streets: Vec<String>,
    pub(crate) canonical: Vec<String>,
    pub(crate) second_keys: u64,
    pub(crate) names: Vec<String>,
    pub(crate) areas: Vec<u32>,
    pub(crate) cells: Vec<u32>,
}

struct AreaNames {
    names: Vec<String>,
    pairs: Vec<(u32, u32)>,
}

impl AreaNames {
    fn new(lists: Vec<(String, Vec<u32>)>) -> Self {
        let mut names = Vec::with_capacity(lists.len());
        let mut pairs = Vec::new();
        for (name, areas) in lists {
            let index = names.len() as u32;
            names.push(name);
            pairs.extend(areas.into_iter().map(|area| (area, index)));
        }
        pairs.par_sort_unstable();
        pairs.dedup();
        Self { names, pairs }
    }

    fn of(&self, area: u32) -> impl Iterator<Item = &str> {
        let from = self.pairs.partition_point(|(id, _)| *id < area);
        self.pairs[from..]
            .iter()
            .take_while(move |(id, _)| *id == area)
            .map(|(_, index)| self.names[*index as usize].as_str())
    }
}

struct Chunk {
    cells: Vec<u32>,
    entries: Vec<Entry>,
    keyed: u64,
    second_keys: u64,
}

#[derive(Default)]
struct KeyedValues {
    key: Vec<u8>,
    values: FxHashMap<Vec<u8>, Vec<u32>>,
}

impl KeyedValues {
    fn add(&mut self, tag: u8, [first, second]: [&str; 2], values: &[u32]) {
        self.key.clear();
        self.key.push(tag);
        self.key.extend_from_slice(first.as_bytes());
        self.key.push(SEPARATOR);
        self.key.extend_from_slice(second.as_bytes());
        if let Some(held) = self.values.get_mut(&self.key) {
            add_values(held, values);
        } else {
            self.values.insert(self.key.clone(), values.to_vec());
        }
    }

    fn into_entries(self) -> Vec<Entry> {
        self.values
            .into_iter()
            .map(|(key, mut values)| {
                sort_unique(&mut values);
                Entry::new(&key, &values)
            })
            .collect()
    }
}

fn add_values(held: &mut Vec<u32>, values: &[u32]) {
    if !held.ends_with(values) {
        held.extend_from_slice(values);
    }
}

fn sort_unique(values: &mut Vec<u32>) {
    values.sort_unstable();
    values.dedup();
}

fn key_chunk(source: &KeySource, areas: &AreaNames, begin: DocId, end: DocId) -> Result<Chunk> {
    let mut cells = Vec::with_capacity((end - begin) as usize);
    let (mut keyed_documents, mut second_keys) = (0, 0);
    let mut keyed_values = KeyedValues::default();
    let mut area_cells = FxHashMap::<(u32, usize), Vec<u32>>::default();
    let mut countries = Vec::<String>::new();
    for doc in begin..end {
        let keyed = source.keys(doc)?;
        cells.push(keyed.cell);
        keyed_documents += u64::from(!keyed.streets.is_empty());
        second_keys += keyed.second_keys;
        for country in keyed.countries {
            for street in &keyed.streets {
                keyed_values.add(STREET_TAG, [street, &country], &[doc]);
            }
            if keyed.cells.is_empty() {
                continue;
            }
            for street in &keyed.canonical {
                keyed_values.add(CELL_TAG, [&country, street], &keyed.cells);
            }
            for name in &keyed.names {
                keyed_values.add(PLACE_TAG, [name, &country], &keyed.cells);
            }
            if keyed.areas.is_empty() {
                continue;
            }
            let index = countries.iter().position(|held| *held == country);
            let index = index.unwrap_or_else(|| {
                countries.push(country);
                countries.len() - 1
            });
            for &area in &keyed.areas {
                add_values(area_cells.entry((area, index)).or_default(), &keyed.cells);
            }
        }
    }
    for ((area, index), mut cells) in area_cells {
        sort_unique(&mut cells);
        for name in areas.of(area) {
            keyed_values.add(PLACE_TAG, [name, &countries[index]], &cells);
        }
    }
    Ok(Chunk {
        cells,
        entries: keyed_values.into_entries(),
        keyed: keyed_documents,
        second_keys,
    })
}

pub(crate) fn sections(
    pack: &Arc<pack::Reader>,
    index: &Index,
    out: &Path,
    section_build: &SectionBuild<'_>,
) -> Result<Vec<NewSection>> {
    fs::create_dir_all(out).at("failed to create", out)?;
    build(
        KeySource::open(Arc::clone(pack), index)?,
        out,
        section_build,
    )?;
    Ok(SECTIONS
        .iter()
        .map(|(name, file)| NewSection {
            name: (*name).into(),
            version: SECTION_VERSION,
            content: Content::File(out.join(file)),
        })
        .collect())
}

fn build(source: KeySource, out: &Path, section_build: &SectionBuild<'_>) -> Result<()> {
    let segments = source.segments();
    let max_doc = segments
        .iter()
        .try_fold(0u32, |total, (_, count)| total.checked_add(*count))
        .ok_or_else(|| Error::Inconsistent("more documents than a u32 holds".into()))?;
    let areas = AreaNames::new(source.area_names());
    let mut meta = Meta {
        segments,
        max_doc,
        ..Meta::default()
    };
    let mut keys = section_build.sorter("structured-keys");
    let mut doc_cells =
        BufWriter::with_capacity(1 << 20, fs::File::create(out.join(DOC_CELLS_FILE))?);
    map_in_order(
        (0..max_doc).step_by(CHUNK_DOCUMENTS as usize),
        |first| {
            section_build.check_cancelled()?;
            key_chunk(
                &source,
                &areas,
                first,
                first.saturating_add(CHUNK_DOCUMENTS).min(max_doc),
            )
        },
        |chunk| {
            for cell in &chunk.cells {
                doc_cells.write_all(&cell.to_le_bytes())?;
            }
            meta.keyed_documents += chunk.keyed;
            meta.second_street_keys += chunk.second_keys;
            chunk
                .entries
                .into_iter()
                .try_for_each(|entry| keys.push(entry))
        },
    )?;
    doc_cells.flush()?;
    drop((doc_cells, source, areas));
    merge(
        keys.finish()?,
        section_build.sorter("structured-cells"),
        section_build.memory,
        out,
        &mut meta,
    )?;
    fs::write(out.join(META_FILE), serde_json::to_vec_pretty(&meta)?)?;
    fs::remove_file(out.join(DOC_CELLS_FILE))?;
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
struct Entry {
    prefix: u64,
    key_len: usize,
    bytes: Box<[u8]>,
}

impl Entry {
    const PREFIX_BYTES: usize = size_of::<u64>();

    fn new(key: &[u8], values: &[u32]) -> Self {
        let mut packed = Vec::new();
        encode_ascending(&mut packed, values);
        Self::of(key, &packed)
    }

    fn of(key: &[u8], packed: &[u8]) -> Self {
        let mut prefix = [0; Self::PREFIX_BYTES];
        let cached = key.len().min(Self::PREFIX_BYTES);
        prefix[..cached].copy_from_slice(&key[..cached]);
        Self {
            prefix: u64::from_be_bytes(prefix),
            key_len: key.len(),
            bytes: [key, packed].concat().into_boxed_slice(),
        }
    }

    fn key(&self) -> &[u8] {
        &self.bytes[..self.key_len]
    }

    fn packed(&self) -> &[u8] {
        &self.bytes[self.key_len..]
    }

    fn read_values(&self, out: &mut Vec<u32>) -> Result<()> {
        decode_ascending(self.packed(), usize::MAX, out)
            .ok_or(Error::Decode("a structured key's values are corrupt"))
    }

    fn cmp_key(&self, other: &Self) -> Ordering {
        self.prefix.cmp(&other.prefix).then_with(|| {
            match (
                self.key().get(Self::PREFIX_BYTES..),
                other.key().get(Self::PREFIX_BYTES..),
            ) {
                (Some(left), Some(right)) => left.cmp(right),
                _ => self.key_len.cmp(&other.key_len),
            }
        })
    }
}

impl Ord for Entry {
    fn cmp(&self, other: &Self) -> Ordering {
        self.cmp_key(other)
            .then_with(|| self.packed().cmp(other.packed()))
    }
}

impl PartialOrd for Entry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Spill for Entry {
    fn encode(&self, out: &mut Vec<u8>) {
        put_bytes(out, self.key());
        put_bytes(out, self.packed());
    }

    fn decode(input: &mut &[u8]) -> Result<Self> {
        Ok(Self::of(get_bytes(input)?, get_bytes(input)?))
    }

    fn resident_bytes(&self) -> usize {
        std::mem::size_of::<Self>() + self.bytes.len()
    }
}

struct SharedLists {
    out: fs::File,
    back: fs::File,
    pending: Vec<u8>,
    flushed: u64,
    seen: FxHashMap<u64, u64>,
    memory: Reservation,
    shared: u64,
}

impl SharedLists {
    fn create(path: &Path, memory: &Arc<MemoryBudget>) -> Result<Self> {
        let out = fs::File::create(path)?;
        Ok(Self {
            back: fs::File::open(path)?,
            out,
            pending: Vec::new(),
            flushed: 0,
            seen: FxHashMap::default(),
            memory: Reservation::empty(memory),
            shared: 0,
        })
    }

    fn place(&mut self, encoded: &[u8], len: usize) -> Result<u64> {
        let hash = xxh3_64_with_seed(encoded, len as u64);
        if let Some(&offset) = self.seen.get(&hash)
            && self.holds(offset, encoded)?
        {
            self.shared += 1;
            return Ok(offset);
        }
        let offset = self.flushed + self.pending.len() as u64;
        self.pending.extend_from_slice(encoded);
        if self.pending.len() >= 1 << 20 {
            self.flush()?;
        }
        let capacity = self.seen.capacity();
        self.seen.entry(hash).or_insert(offset);
        if let Some(grown) = self.seen.capacity().checked_sub(capacity) {
            self.memory
                .force_grow(grown * (std::mem::size_of::<(u64, u64)>() + 1));
        }
        Ok(offset)
    }

    fn holds(&mut self, offset: u64, encoded: &[u8]) -> Result<bool> {
        if let Some(at) = offset.checked_sub(self.flushed) {
            let at = usize::try_from(at)?;
            return Ok(self.pending.get(at..at + encoded.len()) == Some(encoded));
        }
        self.flush()?;
        if offset + encoded.len() as u64 > self.flushed {
            return Ok(false);
        }
        let mut held = vec![0; encoded.len()];
        self.back.seek(SeekFrom::Start(offset))?;
        self.back.read_exact(&mut held)?;
        Ok(held == encoded)
    }

    fn flush(&mut self) -> Result<()> {
        self.out.write_all(&self.pending)?;
        self.flushed += self.pending.len() as u64;
        self.pending.clear();
        Ok(())
    }

    fn finish(mut self) -> Result<u64> {
        self.flush()?;
        Ok(self.shared)
    }
}

struct Writers {
    streets: MapBuilder<BufWriter<fs::File>>,
    places: MapBuilder<BufWriter<fs::File>>,
    lists: SharedLists,
    place_table: PlaceTableWriter,
    place_cells: BufWriter<fs::File>,
    place_offset: u64,
    cell_streets: CellStreetsWriter,
    cell_names: ExternalSorter<(u64, u64)>,
    encoded: Vec<u8>,
    sizes: Vec<u32>,
    doc_cells: Mmap,
}

impl Writers {
    fn cell_of(&self, doc: DocId) -> u32 {
        let at = doc as usize * 4;
        self.doc_cells
            .get(at..at + 4)
            .map_or(0, |bytes| u32_at(bytes, 0))
    }

    fn flush(&mut self, key: &[u8], docs: &mut Vec<DocId>, meta: &mut Meta) -> Result<()> {
        sort_unique(docs);
        meta.entries += docs.len() as u64;
        let rest = &key[1..];
        match key[0] {
            STREET_TAG => {
                let mut placed = docs
                    .iter()
                    .map(|doc| (self.cell_of(*doc), *doc))
                    .collect::<Vec<_>>();
                placed.sort_unstable();
                placed.truncate((1 << LENGTH_BITS) - 1);
                let ordered = placed.iter().map(|(_, doc)| *doc).collect::<Vec<_>>();
                self.encoded.clear();
                encode_list(&mut self.encoded, &ordered)?;
                let offset = self.lists.place(&self.encoded, ordered.len())?;
                if offset >> (u64::BITS - LENGTH_BITS) != 0 {
                    return Err(Error::Inconsistent(
                        "street lists outgrow their key values".into(),
                    ));
                }
                self.streets
                    .insert(rest, (offset << LENGTH_BITS) | ordered.len() as u64)?;
                meta.street_keys += 1;
            }
            PLACE_TAG => {
                let [mut west, mut south, mut east, mut north] =
                    [i32::MAX, i32::MAX, i32::MIN, i32::MIN];
                for cell in docs.iter() {
                    let [w, s, e, n] = cell_box(*cell);
                    (west, south, east, north) =
                        (west.min(w), south.min(s), east.max(e), north.max(n));
                }
                let start = self.place_offset;
                let long = if docs.len() <= PLACE_CELLS {
                    self.encoded.clear();
                    let long = encode_cells(&mut self.encoded, docs)?;
                    self.place_cells.write_all(&self.encoded)?;
                    self.place_offset += self.encoded.len() as u64;
                    long
                } else {
                    meta.capped_places += 1;
                    false
                };
                self.place_table
                    .push([west, south, east, north], start, long)?;
                self.places.insert(rest, meta.place_keys)?;
                meta.place_keys += 1;
                self.sizes.push(docs.len() as u32);
            }
            CELL_TAG => {
                if let Some(at) = rest.iter().position(|byte| *byte == SEPARATOR) {
                    let name = self.cell_streets.name(&rest[..at], &rest[at + 1..])?;
                    for cell in docs.iter() {
                        self.cell_names.push((u64::from(*cell), u64::from(name)))?;
                    }
                    meta.cell_street_names += 1;
                    meta.cell_street_keys += docs.len() as u64;
                }
            }
            _ => {}
        }
        docs.clear();
        Ok(())
    }
}

fn merge(
    entries: Sorted<Entry>,
    cell_names: ExternalSorter<(u64, u64)>,
    memory: &Arc<MemoryBudget>,
    out: &Path,
    meta: &mut Meta,
) -> Result<()> {
    let create = |name: &str| -> Result<BufWriter<fs::File>> {
        Ok(BufWriter::with_capacity(
            1 << 20,
            fs::File::create(out.join(name))?,
        ))
    };
    let mut writers = Writers {
        streets: MapBuilder::new(create(STREET_FILE)?)?,
        places: MapBuilder::new(create(PLACE_FILE)?)?,
        lists: SharedLists::create(&out.join(LISTS_FILE), memory)?,
        place_table: PlaceTableWriter::new(fs::File::create(out.join(PLACE_RECORDS_FILE))?),
        place_cells: create(PLACE_CELLS_FILE)?,
        place_offset: 0,
        cell_streets: CellStreetsWriter::new(fs::File::create(out.join(CELL_STREET_FILE))?),
        cell_names,
        encoded: Vec::new(),
        sizes: Vec::new(),
        doc_cells: map_file(&out.join(DOC_CELLS_FILE))?,
    };
    let mut current: Option<Entry> = None;
    let mut docs = Vec::<DocId>::new();
    for entry in entries {
        let entry = entry?;
        if let Some(held) = current.take_if(|held| held.cmp_key(&entry) != Ordering::Equal) {
            writers.flush(held.key(), &mut docs, meta)?;
        }
        entry.read_values(&mut docs)?;
        current.get_or_insert(entry);
    }
    if let Some(held) = current {
        writers.flush(held.key(), &mut docs, meta)?;
    }
    let Writers {
        streets,
        places,
        lists,
        place_table,
        mut place_cells,
        place_offset,
        cell_streets,
        cell_names,
        mut sizes,
        ..
    } = writers;
    meta.shared_street_lists = lists.finish()?;
    let (street_and_place, by_cell) = rayon::join(
        || -> Result<()> {
            place_table.finish(place_offset)?;
            place_cells.flush()?;
            streets.finish()?;
            places.finish()?;
            sizes.par_sort_unstable();
            Ok(())
        },
        || finish_cell_streets(cell_streets, cell_names),
    );
    street_and_place?;
    by_cell?;
    if let Some(&largest) = sizes.last() {
        let at = |share: f64| u64::from(sizes[((sizes.len() - 1) as f64 * share) as usize]);
        meta.place_cells = [at(0.5), at(0.9), at(0.99), u64::from(largest)];
    }
    Ok(())
}

fn finish_cell_streets(
    mut cell_streets: CellStreetsWriter,
    cell_names: ExternalSorter<(u64, u64)>,
) -> Result<()> {
    let mut cell = None;
    let mut names = Vec::new();
    for pair in cell_names.finish()? {
        let (at, name) = pair?;
        let narrow = |value: u64| {
            u32::try_from(value).map_err(|_| Error::Inconsistent("street cell out of range".into()))
        };
        let (at, name) = (narrow(at)?, narrow(name)?);
        if cell != Some(at) {
            if let Some(held) = cell {
                cell_streets.cell(held, &names)?;
            }
            names.clear();
            cell = Some(at);
        }
        if names.last() != Some(&name) {
            names.push(name);
        }
    }
    if let Some(held) = cell {
        cell_streets.cell(held, &names)?;
    }
    cell_streets.finish()
}

const DIRECTION_WORDS: [&str; 16] = [
    "n",
    "s",
    "e",
    "w",
    "ne",
    "nw",
    "se",
    "sw",
    "north",
    "south",
    "east",
    "west",
    "northeast",
    "northwest",
    "southeast",
    "southwest",
];

fn direction_spellings(street: &str) -> Vec<String> {
    let words = street.split_whitespace().collect::<Vec<_>>();
    let is_direction = |word: &str| DIRECTION_WORDS.contains(&word);
    let mut out = Vec::new();
    match (words.first(), words.last()) {
        (Some(first), _) if words.len() > 2 && is_direction(first) => {
            out.push(words[1..].join(" "));
        }
        (_, Some(last)) if words.len() > 2 && is_direction(last) => {
            out.push(words[..words.len() - 1].join(" "));
        }
        (Some(_), Some(_)) if !words.iter().any(|word| is_direction(word)) => {
            for direction in DIRECTION_WORDS {
                out.push(format!("{direction} {street}"));
                out.push(format!("{street} {direction}"));
            }
        }
        _ => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn cell_ranges_skip_empty_runs_and_keep_all_ties_across_overlapping_boxes() {
        let cells = [2, 2, 4, 500, 501, 501, 501, 800];
        let reads = std::cell::Cell::new(0);
        let mut range = cell_ranges(cells.len(), |at| {
            reads.set(reads.get() + 1);
            cells[at]
        });
        for (first, last) in
            (0..=900)
                .map(|n| (n, n))
                .chain([(3, 501), (0, 4), (2, 2), (800, 900), (501, 501)])
        {
            assert_eq!(
                range(first, last),
                (
                    cells.partition_point(|&cell| cell < first),
                    cells.partition_point(|&cell| cell <= last)
                )
            );
        }
        assert!(reads.get() < 100, "{} reads over sparse cells", reads.get());
        let mut empty = cell_ranges(0, |_| unreachable!());
        assert_eq!(empty(5, 7), (0, 0));
    }

    #[test]
    fn structured_keys_keep_byte_order_and_their_values_through_scratch() {
        let long = (0..300).map(|at| 5 + at * at).collect::<Vec<_>>();
        let mut expected: Vec<(&[u8], Vec<u32>)> = vec![
            (b"Zstra\xc3\x9fe\x1fde", vec![7]),
            (b"Cus\x1fElm Street", long),
            (b"Cus\x1fElm Place", vec![3, u32::MAX]),
            (b"Cus\x1fElm\0\0", vec![1]),
            (b"Cus\x1fElm\0", vec![4]),
            (b"Cus\x1fElm", vec![5]),
            (b"Cus\x1fElm\0\x01", vec![1]),
            (b"Pa\x1fus", vec![6]),
        ];
        let mut entries = expected
            .iter()
            .map(|(key, values)| Entry::new(key, values))
            .collect::<Vec<_>>();
        let mut encoded = Vec::new();
        for entry in &entries {
            entry.encode(&mut encoded);
        }
        let mut input = encoded.as_slice();
        let mut restored = (0..expected.len())
            .map(|_| Entry::decode(&mut input).expect("key from scratch"))
            .collect::<Vec<_>>();
        expected.sort_unstable();
        entries.sort_unstable();
        restored.sort_unstable();
        let actual = entries
            .iter()
            .map(|entry| {
                let mut values = Vec::new();
                entry.read_values(&mut values).expect("values");
                (entry.key(), values)
            })
            .collect::<Vec<_>>();
        assert_eq!(actual, expected);
        assert_eq!(restored, entries);
    }

    #[test]
    fn a_chunk_has_one_entry_a_key_with_each_value_once() {
        let mut keyed = KeyedValues::default();
        for (cells, name) in [
            ([9, 4], "elm"),
            ([9, 4], "elm"),
            ([4, 7], "elm"),
            ([1, 1], "oak"),
        ] {
            keyed.add(PLACE_TAG, [name, "us"], &cells);
        }
        let mut entries = keyed.into_entries();
        entries.sort_unstable();
        assert_eq!(
            entries,
            [
                Entry::new(b"Pelm\x1fus", &[4, 7, 9]),
                Entry::new(b"Poak\x1fus", &[1]),
            ]
        );
    }

    #[test]
    fn a_ring_holds_its_cell_and_the_cells_around_it() {
        for (lon, lat) in [
            (0, 0),
            (-1_234_567_890, 451_234_567),
            (1_799_999_999, 600_000_000),
        ] {
            let at = cell(lon, lat);
            let ring = ring(at);
            assert!(ring.contains(&at));
            assert!((9..=12).contains(&ring.len()), "{}", ring.len());
            let [west, south, east, north] = cell_box(at);
            assert!((west..=east).contains(&lon) && (south..=north).contains(&lat));
            for (step_lon, step_lat) in [
                (east - west, 0),
                (0, north - south),
                (west - east, south - north),
            ] {
                let near = cell(lon.saturating_add(step_lon), lat.saturating_add(step_lat));
                assert!(ring.contains(&near), "{near} of {at}");
            }
        }
    }

    #[test]
    fn a_ring_wraps_at_both_edges_even_where_the_grid_narrows() {
        for row in [0, 1, ROWS / 4, ROWS / 2, ROWS - 2, ROWS - 1] {
            let first = row << 16;
            let last = first | (columns(row) - 1);
            for (at, across) in [(first, last), (last, first)] {
                let near = neighbours(at).collect::<Vec<_>>();
                assert!(near.contains(&across));
                assert!(near.iter().all(|&other| {
                    let row = other >> 16;
                    row < ROWS && (other & 0xFFFF) < columns(row)
                }));
                assert_eq!(near.iter().collect::<BTreeSet<_>>().len(), near.len());
            }
        }
    }

    #[test]
    fn identical_street_lists_share_one_copy() {
        let dir = crate::test_support::TempDir::new("structured-lists");
        let path = dir.join("lists");
        let mut lists = SharedLists::create(&path, &MemoryBudget::unlimited()).expect("create");
        let mut placed = Vec::new();
        let long = (0..129).collect::<Vec<u32>>();
        for (round, values) in [vec![1], vec![1, 2], long.clone(), vec![1], long, vec![2, 1]]
            .into_iter()
            .enumerate()
        {
            let mut encoded = Vec::new();
            encode_list(&mut encoded, &values).expect("encodes");
            if round == 4 {
                lists.flush().expect("flush");
            }
            let offset = lists.place(&encoded, values.len()).expect("place");
            placed.push((offset, values));
        }
        assert_eq!(placed[3].0, placed[0].0);
        assert_eq!(placed[4].0, placed[2].0);
        assert_ne!(placed[5].0, placed[1].0);
        assert_eq!(lists.finish().expect("finish"), 2);
        let data = fs::read(&path).expect("read");
        for (offset, values) in placed {
            let list = List::open(&data, offset as usize, values.len()).expect("list");
            assert_eq!(list.values(&data).collect::<Vec<_>>(), values);
        }
    }

    #[test]
    fn a_box_has_the_cells_of_its_corners() {
        let extent = [-794_000_000, 436_000_000, -793_000_000, 437_000_000];
        let cells = box_cells(extent, 1_000).expect("small box");
        assert!(cells.contains(&cell(extent[0], extent[1])));
        assert!(cells.contains(&cell(extent[2], extent[3])));
        assert!(box_cells(extent, 4).is_none());
    }
}
