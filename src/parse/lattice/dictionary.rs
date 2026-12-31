mod spill;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt,
    sync::{Arc, LazyLock, OnceLock},
};

use crate::{
    error::{Error, Result},
    util::{
        bits::{self, BitWriter},
        codec::{read_u32_le, read_u64_le},
    },
};
use fst::{
    Map, MapBuilder, Streamer,
    raw::{Fst, Node, Output},
};
use rustc_hash::FxHashMap;

use unicode_script::{Script, UnicodeScript};

use super::{CountryCode, dictionary_key, is_numeral, is_unspaced, mask_numerals};
use crate::{
    container::{Bytes, Container, Writer},
    extsort::Scratch,
    memory::MemoryBudget,
    record::RowIndex,
    record::context::{AdminContextTuple, RecordContext},
    record::{AddressComponents, PlaceLayer, Record},
};

pub const DICTIONARY_VERSION: u32 = 4;
pub const AREAS_SECTION: &str = "parse/areas";
pub const AREA_IDS_SECTION: &str = "parse/area_ids";
pub const NESTING_SECTION: &str = "parse/nesting";
pub const NESTING_VERSION: u32 = 5;
const NESTING_BLOCK: usize = 128;
const NESTING_ENTRY: usize = 13;
const NESTING_HEADER: usize = 8;
pub const REGION_GROUPS_SECTION: &str = "parse/region_groups";
pub const REGIONS_SECTION: &str = "parse/regions";
pub const REGION_IDS_SECTION: &str = "parse/region_ids";
const STATED_REGION_SHARE: f64 = 0.2;
const MAX_AREAS_PER_NAME: usize = 64;
const COUNT_BITS: u32 = 40;
const COUNT_MASK: u64 = (1 << COUNT_BITS) - 1;
const LEVELS_SHIFT: u32 = 56;
const STREET_TYPE_SHARE: f64 = 0.002;
const MIN_STREET_TYPE_NAMES: u64 = 20;
const MIN_UNIT_WORD_VALUES: u64 = 20;

const STREET_TYPE_WORDS: &str = include_str!("data/street_words.txt");
const UNIT_WORDS: &str = include_str!("data/unit_words.txt");
const LIBPOSTAL_UNIT_TYPES: &str = include_str!("data/unit_types.txt");
const LIBPOSTAL_PO_BOXES: &str = include_str!("data/po_boxes.txt");
const LIBPOSTAL_LEVEL_TYPES: &str = include_str!("data/level_types.txt");
const LIBPOSTAL_BUILDING_TYPES: &str = include_str!("data/building_types.txt");
pub(super) const LIBPOSTAL_STREET_TYPES: &str = include_str!("data/street_types.txt");
pub(super) const LIBPOSTAL_DIRECTIONALS: &str = include_str!("data/directionals.txt");
const LIBPOSTAL_STAIRCASES: &str = include_str!("data/staircases.txt");
const LIBPOSTAL_ENTRANCES: &str = include_str!("data/entrances.txt");
const LIBPOSTAL_NEAR: &str = include_str!("data/near.txt");
const LIBPOSTAL_CATEGORIES: &str = include_str!("data/categories.txt");
const VOCABULARY_OVERRIDES: &str = include_str!("data/vocabulary_overrides.txt");
const LIBPOSTAL_QUALIFIERS: &str = include_str!("data/qualifiers.txt");
pub(super) const ADMIN_TYPES: &str = include_str!("data/admin_types.txt");
const LIBPOSTAL_ADMIN_AFFIXES: &str = include_str!("data/admin_affixes.txt");
const MIN_NUMBERED_NAMES: usize = 5;

pub(crate) mod level {
    pub(crate) const COUNTRY: u8 = 1;
    pub(crate) const REGION: u8 = 1 << 1;
    pub(crate) const DISTRICT: u8 = 1 << 2;
    pub(crate) const LOCALITY: u8 = 1 << 3;
    pub(crate) const NEIGHBOURHOOD: u8 = 1 << 4;
    pub(crate) const PLACE: u8 = 1 << 5;
    pub(crate) const ALIASED: u8 = REGION | DISTRICT | LOCALITY;

    pub(crate) fn of_field(field: super::Field) -> u8 {
        match field {
            super::Field::Country => COUNTRY,
            super::Field::Region => REGION,
            super::Field::Locality => DISTRICT | LOCALITY | NEIGHBOURHOOD | PLACE,
            _ => 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Field {
    Locality,
    Region,
    Street,
    Country,
    Poi,
    StreetType,
    Unit,
    Word,
    PoBox,
    Level,
    Building,
    Directional,
    Near,
    Category,
    StreetBare,
    StreetTail,
}

impl Field {
    pub const ALL: [Field; 16] = [
        Field::Locality,
        Field::Region,
        Field::Street,
        Field::Country,
        Field::Poi,
        Field::StreetType,
        Field::Unit,
        Field::Word,
        Field::PoBox,
        Field::Level,
        Field::Building,
        Field::Directional,
        Field::Near,
        Field::Category,
        Field::StreetBare,
        Field::StreetTail,
    ];
    pub const NAMES: [Field; 5] = [
        Field::Locality,
        Field::Region,
        Field::Street,
        Field::Country,
        Field::Poi,
    ];
    pub const AREAS: [Field; 3] = [Field::Locality, Field::Region, Field::Country];
    pub const PHRASES: [Field; 8] = [
        Field::Unit,
        Field::PoBox,
        Field::Level,
        Field::Building,
        Field::StreetType,
        Field::Directional,
        Field::Near,
        Field::Category,
    ];

    pub fn section(self) -> &'static str {
        match self {
            Field::Locality => "parse/locality",
            Field::Region => "parse/region",
            Field::Street => "parse/street",
            Field::Country => "parse/country",
            Field::Poi => "parse/poi",
            Field::StreetType => "parse/street_type",
            Field::Unit => "parse/unit",
            Field::Word => "parse/words",
            Field::PoBox => "parse/po_box",
            Field::Level => "parse/level",
            Field::Building => "parse/building",
            Field::Directional => "parse/directional",
            Field::Near => "parse/near",
            Field::Category => "parse/category",
            Field::StreetBare => "parse/street_bare",
            Field::StreetTail => "parse/street_tail",
        }
    }

    pub(super) fn index(self) -> usize {
        self as usize
    }

    pub(super) fn country_vote(self, distance: u8, tokens: usize) -> f32 {
        let field = match self {
            Field::Country => 4.0,
            Field::Region => 2.0,
            Field::Locality => 1.5,
            _ => 0.5,
        };
        field * tokens as f32 / (1.0 + f32::from(distance))
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub count: u64,
    pub country: Option<CountryCode>,
    pub levels: u8,
}

impl Entry {
    pub(crate) fn counted(count: u64) -> Self {
        Self {
            count,
            ..Self::default()
        }
    }

    fn encode(self) -> u64 {
        self.count.min(COUNT_MASK)
            | self
                .country
                .map_or(0, |country| u64::from(country.to_u16()) << COUNT_BITS)
            | (u64::from(self.levels) << LEVELS_SHIFT)
    }

    fn decode(value: u64) -> Self {
        Self {
            count: value & COUNT_MASK,
            country: CountryCode::from_u16((value >> COUNT_BITS) as u16),
            levels: (value >> LEVELS_SHIFT) as u8,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Match {
    pub entry: Entry,
    pub distance: u8,
}

pub struct Dictionaries {
    maps: Vec<Map<Bytes>>,
    areas: Map<Bytes>,
    area_ids: Bytes,
    nesting: Nesting,
    region_groups: Bytes,
    regions: Map<Bytes>,
    region_ids: Bytes,
    countries: HashMap<CountryCode, u64>,
}

impl fmt::Debug for Dictionaries {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = formatter.debug_struct("Dictionaries");
        for field in Field::ALL {
            debug.field(field.section(), &self.len(field));
        }
        debug.field(AREAS_SECTION, &self.areas.len());
        debug.field(NESTING_SECTION, &self.nesting.count);
        debug.field(REGION_GROUPS_SECTION, &(self.region_groups.len() / 8));
        debug.finish()
    }
}

impl Dictionaries {
    pub fn open(container: &Container) -> Result<Self> {
        let section = |name: &str, version| -> Result<Option<Bytes>> {
            container
                .sections()
                .contains_key(name)
                .then(|| container.section(name, version))
                .transpose()
        };
        let packed_map = |bytes| {
            Map::new(bytes).map_err(|_| Error::Decode("invalid dictionary map in the Pack"))
        };
        let maps = Field::ALL
            .into_iter()
            .map(
                |field| match section(field.section(), DICTIONARY_VERSION)? {
                    Some(bytes) => Ok(Map::new(bytes)?),
                    None => Ok(empty_map()),
                },
            )
            .collect::<Result<Vec<_>>>()?;
        let mut dictionaries = Self::from_maps(maps);
        let nesting = section(NESTING_SECTION, NESTING_VERSION)?;
        if let (Some(areas), Some(area_ids), Some(nesting)) = (
            section(AREAS_SECTION, DICTIONARY_VERSION)?,
            section(AREA_IDS_SECTION, DICTIONARY_VERSION)?,
            nesting,
        ) {
            dictionaries.areas = packed_map(areas)?;
            dictionaries.area_ids = area_ids;
            dictionaries.nesting = Nesting::new(nesting)?;
        }
        if let Some(region_groups) = section(REGION_GROUPS_SECTION, DICTIONARY_VERSION)? {
            dictionaries.region_groups = region_groups;
        }
        if let (Some(regions), Some(region_ids)) = (
            section(REGIONS_SECTION, DICTIONARY_VERSION)?,
            section(REGION_IDS_SECTION, DICTIONARY_VERSION)?,
        ) {
            dictionaries.regions = packed_map(regions)?;
            dictionaries.region_ids = region_ids;
        }
        Ok(dictionaries)
    }

    pub fn empty() -> Self {
        Self::from_maps(Field::ALL.iter().map(|_| empty_map()).collect())
    }

    pub fn from_entries<'a>(entries: impl IntoIterator<Item = (Field, &'a str, Entry)>) -> Self {
        let mut fields = vec![BTreeMap::new(); Field::ALL.len()];
        for (field, key, entry) in entries {
            fields[field.index()].insert(key.to_string(), entry);
        }
        Self::from_maps(
            fields
                .iter()
                .map(|entries| {
                    let bytes = build_fst(entries).expect("in-memory FST");
                    Map::new(Bytes::new(bytes)).expect("valid FST")
                })
                .collect(),
        )
    }

    fn from_maps(maps: Vec<Map<Bytes>>) -> Self {
        let mut countries = HashMap::new();
        let mut stream = maps[Field::Country.index()].stream();
        while let Some((_, value)) = stream.next() {
            let entry = Entry::decode(value);
            if let Some(country) = entry.country {
                *countries.entry(country).or_default() += entry.count;
            }
        }
        Self {
            maps,
            areas: empty_map(),
            area_ids: Bytes::empty(),
            nesting: Nesting::empty(),
            region_groups: Bytes::empty(),
            regions: empty_map(),
            region_ids: Bytes::empty(),
            countries,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_areas(mut self, areas: &[(&str, &[u32])], nesting: &[(u32, u32)]) -> Self {
        let lists = areas
            .iter()
            .map(|(key, ids)| (key.to_string(), ids.to_vec()))
            .collect();
        let (map, ids) = area_sections(lists);
        self.areas = Map::new(Bytes::new(map)).expect("valid FST");
        self.area_ids = Bytes::new(ids);
        self.nesting = Nesting::new(Bytes::new(
            nesting_section(
                nesting
                    .iter()
                    .map(|&(left, right)| nesting_pair(left, right))
                    .collect(),
            )
            .expect("nesting section"),
        ))
        .expect("valid nesting");
        self
    }

    fn map(&self, field: Field) -> &Map<Bytes> {
        &self.maps[field.index()]
    }

    pub fn len(&self, field: Field) -> usize {
        self.map(field).len()
    }

    pub fn get(&self, field: Field, key: &str) -> Option<Entry> {
        self.map(field).get(key).map(Entry::decode)
    }

    pub fn contains(&self, field: Field, key: &str) -> bool {
        self.map(field).contains_key(key)
    }

    pub fn begins(&self, field: Field, prefix: &str) -> bool {
        let fst = self.map(field).as_fst();
        let mut node = fst.root();
        for &byte in prefix.as_bytes() {
            let Some(index) = node.find_input(byte) else {
                return false;
            };
            node = fst.node(node.transition(index).addr);
        }
        !node.is_empty()
    }

    pub fn describes_street(&self, key: &str) -> bool {
        self.contains(Field::StreetType, key)
            || self.contains(Field::Directional, key)
            || is_admin_type(key)
    }

    pub fn keys(&self, field: Field) -> Vec<String> {
        let mut keys = Vec::with_capacity(self.len(field));
        let mut stream = self.map(field).keys();
        while let Some(key) = stream.next() {
            keys.push(String::from_utf8_lossy(key).into_owned());
        }
        keys
    }

    pub fn fuzzy(&self, field: Field, word: &str, edits: u8) -> Option<(String, Match)> {
        let fst = self.map(field).as_fst();
        let letters = word.chars().collect::<Vec<_>>();
        let first = *letters.first()?;
        let mut key = Vec::with_capacity(2 * word.len());
        key.extend(first.encode_utf8(&mut [0; 4]).as_bytes());
        let mut node = fst.root();
        let mut out = Output::zero();
        for &byte in &key {
            let transition = node.transition(node.find_input(byte)?);
            out = out.cat(transition.out);
            node = fst.node(transition.addr);
        }
        let mut walk = Walk {
            fst,
            state: EditDistance::default().after(&letters, first),
            letters: &letters,
            letter_start: key.len(),
            key,
            most: edits,
            best: None,
        };
        walk.visit(node, out);
        walk.best
            .map(|(key, hit)| (String::from_utf8_lossy(&key).into_owned(), hit))
    }

    #[cfg(test)]
    pub fn areas(&self, key: &str) -> Vec<u32> {
        listed(&self.areas, &self.area_ids, key)
    }

    pub fn regions(&self, key: &str) -> Vec<u32> {
        listed(&self.regions, &self.region_ids, key)
    }

    pub fn area_lists(&self) -> Vec<(String, Vec<u32>)> {
        let mut lists = Vec::new();
        for (map, ids) in [
            (&self.areas, &self.area_ids),
            (&self.regions, &self.region_ids),
        ] {
            let mut stream = map.keys();
            while let Some(key) = stream.next() {
                let key = String::from_utf8_lossy(key).into_owned();
                let areas = listed(map, ids, &key);
                lists.push((key, areas));
            }
        }
        lists
    }

    pub fn is_direction(&self, key: &str) -> bool {
        self.contains(Field::Directional, key)
    }

    pub fn is_street_type(&self, key: &str) -> bool {
        self.contains(Field::StreetType, key)
    }

    pub fn region_groups(&self, region: u32) -> Vec<u32> {
        let pair_at = |index: usize| {
            u64::from_le_bytes(
                self.region_groups[index * 8..index * 8 + 8]
                    .try_into()
                    .expect("eight bytes"),
            )
        };
        let pairs = self.region_groups.len() / 8;
        let (mut low, mut high) = (0, pairs);
        while low < high {
            let middle = (low + high) / 2;
            if ((pair_at(middle) >> 32) as u32) < region {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        (low..pairs)
            .map(pair_at)
            .take_while(|pair| (pair >> 32) as u32 == region)
            .map(|pair| pair as u32)
            .collect()
    }

    #[cfg(test)]
    pub fn nest(&self, left: &[u32], right: &[u32]) -> bool {
        left.iter().any(|left| {
            right
                .iter()
                .any(|right| left != right && self.nesting.contains(nesting_pair(*left, *right)))
        })
    }

    pub fn country_weight(&self, country: CountryCode) -> f32 {
        let total = self.countries.values().sum::<u64>();
        match self.countries.get(&country) {
            Some(count) if total > 0 => *count as f32 / total as f32,
            _ => 0.0,
        }
    }
}

const MAX_EDITS: usize = 2;
const EDIT_BAND: usize = 2 * MAX_EDITS + 1;
const TOO_FAR: u8 = MAX_EDITS as u8 + 1;

#[derive(Clone, Copy)]
struct EditDistance {
    read: usize,
    last: char,
    row: [u8; EDIT_BAND],
    row_above: [u8; EDIT_BAND],
}

impl Default for EditDistance {
    fn default() -> Self {
        Self {
            read: 0,
            last: char::MIN,
            row: std::array::from_fn(|slot| {
                slot.checked_sub(MAX_EDITS)
                    .map_or(TOO_FAR, |letters| letters as u8)
            }),
            row_above: [TOO_FAR; EDIT_BAND],
        }
    }
}

impl EditDistance {
    fn after(self, letters: &[char], next: char) -> Self {
        let read = self.read + 1;
        let mut row = [TOO_FAR; EDIT_BAND];
        for slot in 0..EDIT_BAND {
            let Some(at) = (read + slot).checked_sub(MAX_EDITS) else {
                continue;
            };
            if at > letters.len() {
                break;
            }
            let mut least = TOO_FAR;
            if let Some(added) = self.row.get(slot + 1) {
                least = least.min(added + 1);
            }
            if at > 0 {
                least = least.min(self.row[slot] + u8::from(letters[at - 1] != next));
                if slot > 0 {
                    least = least.min(row[slot - 1] + 1);
                }
            }
            if at > 1 && letters[at - 2] == next && letters[at - 1] == self.last {
                least = least.min(self.row_above[slot] + 1);
            }
            row[slot] = least;
        }
        Self {
            read,
            last: next,
            row,
            row_above: self.row,
        }
    }

    fn least(&self) -> u8 {
        self.row.into_iter().min().unwrap_or(TOO_FAR)
    }

    fn whole(&self, letters: &[char]) -> u8 {
        (letters.len() + MAX_EDITS)
            .checked_sub(self.read)
            .and_then(|slot| self.row.get(slot))
            .copied()
            .unwrap_or(TOO_FAR)
    }
}

struct Walk<'a> {
    fst: &'a Fst<Bytes>,
    letters: &'a [char],
    state: EditDistance,
    letter_start: usize,
    key: Vec<u8>,
    most: u8,
    best: Option<(Vec<u8>, Match)>,
}

impl Walk<'_> {
    fn visit(&mut self, node: Node<'_>, out: Output) {
        if node.is_final() {
            let distance = self.state.whole(self.letters);
            if distance <= self.most {
                let entry = Entry::decode(out.cat(node.final_output()).value());
                if self.best.as_ref().is_none_or(|(_, best)| {
                    distance < best.distance || entry.count > best.entry.count
                }) {
                    self.best = Some((self.key.clone(), Match { entry, distance }));
                    self.most = distance;
                }
            }
        }
        for transition in node.transitions() {
            self.key.push(transition.inp);
            let held = (self.state, self.letter_start);
            let within = match std::str::from_utf8(&self.key[self.letter_start..]) {
                Ok(letter) => {
                    self.state = letter
                        .chars()
                        .fold(self.state, |state, next| state.after(self.letters, next));
                    self.letter_start = self.key.len();
                    self.state.least() <= self.most
                }
                Err(cut) => cut.error_len().is_none(),
            };
            if within {
                self.visit(self.fst.node(transition.addr), out.cat(transition.out));
            }
            (self.state, self.letter_start) = held;
            self.key.pop();
        }
    }
}

fn empty_map() -> Map<Bytes> {
    let bytes = build_fst(&BTreeMap::new()).expect("empty FST");
    Map::new(Bytes::new(bytes)).expect("valid empty FST")
}

const MIN_TAIL_CHARS: usize = 4;

fn build_fst(entries: &BTreeMap<String, Entry>) -> Result<Vec<u8>> {
    let mut builder = MapBuilder::memory();
    for (key, entry) in entries {
        builder.insert(key, entry.encode())?;
    }
    Ok(builder.into_inner()?)
}

fn listed(map: &Map<Bytes>, ids: &Bytes, key: &str) -> Vec<u32> {
    let Some(value) = map.get(key) else {
        return Vec::new();
    };
    let (offset, count) = ((value >> 8) as usize, (value & 0xFF) as usize);
    ids.get(offset * 4..(offset + count) * 4)
        .map(|bytes| {
            bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|chunk| u32::from_le_bytes(*chunk))
                .collect()
        })
        .unwrap_or_default()
}

fn area_sections(lists: BTreeMap<String, Vec<u32>>) -> (Vec<u8>, Vec<u8>) {
    let mut builder = MapBuilder::memory();
    let mut ids = Vec::new();
    for (key, mut areas) in lists {
        areas.sort_unstable();
        areas.dedup();
        if areas.is_empty() || areas.len() > MAX_AREAS_PER_NAME {
            continue;
        }
        let offset = (ids.len() / 4) as u64;
        for area in &areas {
            ids.extend_from_slice(&area.to_le_bytes());
        }
        builder
            .insert(&key, (offset << 8) | areas.len() as u64)
            .expect("keys in order");
    }
    (builder.into_inner().expect("in-memory FST"), ids)
}

fn nesting_pair(left: u32, right: u32) -> u64 {
    (u64::from(left.min(right)) << 32) | u64::from(left.max(right))
}

fn nesting_section(mut pairs: Vec<u64>) -> Result<Vec<u8>> {
    pairs.sort_unstable();
    pairs.dedup();
    let mut section = u64::try_from(pairs.len())?.to_le_bytes().to_vec();
    let mut data = Vec::new();
    for block in pairs.chunks(NESTING_BLOCK) {
        let (Some(&first), Some(&last)) = (block.first(), block.last()) else {
            continue;
        };
        let width = bits::width(last - first);
        section.extend_from_slice(&first.to_le_bytes());
        section.push(u8::try_from(width)?);
        section.extend_from_slice(&u32::try_from(data.len())?.to_le_bytes());
        let mut writer = BitWriter::new(&mut data);
        for pair in block {
            writer.put(pair - first, width);
        }
        writer.finish();
    }
    section.extend_from_slice(&data);
    section.extend_from_slice(&[0; bits::PADDING]);
    Ok(section)
}

struct Nesting {
    bytes: Bytes,
    count: usize,
}

impl Nesting {
    fn empty() -> Self {
        Self {
            bytes: Bytes::empty(),
            count: 0,
        }
    }

    fn new(bytes: Bytes) -> Result<Self> {
        let inconsistent = || Error::Inconsistent(format!("{NESTING_SECTION} is inconsistent"));
        let count = usize::try_from(read_u64_le(&bytes, 0).ok_or_else(inconsistent)?)?;
        let blocks = count.div_ceil(NESTING_BLOCK);
        let data_start = blocks
            .checked_mul(NESTING_ENTRY)
            .and_then(|directory| directory.checked_add(NESTING_HEADER))
            .filter(|start| *start <= bytes.len())
            .ok_or_else(inconsistent)?;
        let nesting = Self { bytes, count };
        let data_bits = (nesting.bytes.len() - data_start)
            .checked_mul(8)
            .ok_or_else(inconsistent)?;
        for block in 0..blocks {
            let (_, width, offset) = nesting.entry(block).ok_or_else(inconsistent)?;
            let values = NESTING_BLOCK.min(count - block * NESTING_BLOCK);
            let end = offset
                .checked_mul(8)
                .and_then(|start| start.checked_add(values * width as usize))
                .ok_or_else(inconsistent)?;
            if width > u64::BITS || end > data_bits {
                return Err(inconsistent());
            }
        }
        Ok(nesting)
    }

    fn entry(&self, block: usize) -> Option<(u64, u32, usize)> {
        let at = NESTING_HEADER + block * NESTING_ENTRY;
        let first = read_u64_le(&self.bytes, at)?;
        let width = u32::from(*self.bytes.get(at + 8)?);
        let offset = usize::try_from(read_u32_le(&self.bytes, at + 9)?).ok()?;
        Some((first, width, offset))
    }

    #[cfg(test)]
    fn contains(&self, wanted: u64) -> bool {
        let blocks = self.count.div_ceil(NESTING_BLOCK);
        let (mut low, mut high) = (0, blocks);
        while low < high {
            let middle = (low + high) / 2;
            match self.entry(middle) {
                Some((first, _, _)) if first <= wanted => low = middle + 1,
                Some(_) => high = middle,
                None => return false,
            }
        }
        let Some((first, width, offset)) = low.checked_sub(1).and_then(|block| self.entry(block))
        else {
            return false;
        };
        let Some(data) = self
            .bytes
            .get(NESTING_HEADER + blocks * NESTING_ENTRY + offset..)
        else {
            return false;
        };
        let block_start = (low - 1) * NESTING_BLOCK;
        let (mut low, mut high) = (0, NESTING_BLOCK.min(self.count - block_start));
        while low < high {
            let middle = (low + high) / 2;
            let Some(value) = bits::get(data, middle * width as usize, width)
                .and_then(|delta| first.checked_add(delta))
            else {
                return false;
            };
            match value.cmp(&wanted) {
                std::cmp::Ordering::Less => low = middle + 1,
                std::cmp::Ordering::Greater => high = middle,
                std::cmp::Ordering::Equal => return true,
            }
        }
        false
    }
}

#[derive(Debug, Default)]
pub struct RecordNames {
    names: Vec<(Field, String, u8)>,
    country: Option<CountryCode>,
    place: bool,
}

impl RecordNames {
    pub fn is_place(&self) -> bool {
        self.place
    }

    pub fn of(record: &Record) -> Self {
        let mut names = Self::default();
        match record {
            Record::Address(record) => names.address(&record.address),
            Record::Poi(poi) => {
                for name in record.names() {
                    names.add(Field::Poi, Some(name), 0);
                }
                if let Some(address) = &poi.address {
                    names.address(address);
                }
            }
            Record::Interpolation(record) => {
                let address = &record.address;
                names.add(Field::Street, address.street.as_deref(), 0);
                names.add(Field::Locality, address.place.as_deref(), level::LOCALITY);
                names.add(
                    Field::Locality,
                    address.locality.as_deref(),
                    level::LOCALITY,
                );
                names.add(Field::Region, address.region.as_deref(), level::REGION);
                names.country_name(address.country.as_deref());
            }
            Record::Street(_) => {
                for name in record.names() {
                    names.add(Field::Street, Some(name), 0);
                }
            }
            Record::Place(layer, place) => {
                names.place = true;
                let (field, level) = field_and_level(*layer);
                for name in record.names() {
                    names.add(field, Some(name), level);
                }
                if let Some(code) = place.place_type.strip_prefix("derived_country:") {
                    names.country = CountryCode::parse(code);
                }
            }
            Record::Postcode(_) => {}
        }
        names
    }

    fn address(&mut self, address: &AddressComponents) {
        if let Some(unit) = &address.unit {
            for word in unit_designators(unit) {
                self.names.push((Field::Unit, word, 0));
            }
        }
        self.add(Field::Street, address.street.as_deref(), 0);
        self.add(Field::Locality, address.place.as_deref(), level::LOCALITY);
        self.add(
            Field::Locality,
            address.locality.as_deref(),
            level::LOCALITY,
        );
        for area in &address.areas {
            self.add(Field::Locality, Some(area), level::NEIGHBOURHOOD);
        }
        self.add(Field::Region, address.region.as_deref(), level::REGION);
        self.country_name(address.country.as_deref());
    }

    fn country_name(&mut self, value: Option<&str>) {
        self.add(Field::Country, value, level::COUNTRY);
        if let Some(code) = value.and_then(CountryCode::parse) {
            self.country = Some(code);
        }
    }

    fn add(&mut self, field: Field, value: Option<&str>, level: u8) {
        if let Some(name) = value.and_then(dictionary_key) {
            self.names.push((field, name, level));
        }
    }
}

#[derive(Debug, Default, Clone)]
struct NameStats {
    count: u64,
    countries: Vec<(CountryCode, u64)>,
    levels: u8,
}

impl NameStats {
    fn add(&mut self, count: u64, country: Option<CountryCode>) {
        self.count += count;
        if let Some(country) = country {
            self.add_country(country, count);
        }
    }

    fn add_country(&mut self, country: CountryCode, count: u64) {
        match self.countries.iter_mut().find(|(code, _)| *code == country) {
            Some((_, seen)) => *seen += count,
            None => self.countries.push((country, count)),
        }
    }

    fn merge(&mut self, other: &NameStats) {
        self.count += other.count;
        self.levels |= other.levels;
        for &(country, count) in &other.countries {
            self.add_country(country, count);
        }
    }

    fn entry(&self) -> Entry {
        Entry {
            count: self.count,
            country: self
                .countries
                .iter()
                .max_by_key(|(code, count)| (*count, std::cmp::Reverse(*code)))
                .map(|(code, _)| *code),
            levels: self.levels,
        }
    }
}

#[derive(Debug)]
struct Area {
    field: Field,
    level: u8,
    stats: NameStats,
}

#[derive(Debug, Default)]
struct Alias {
    fields: Vec<Field>,
    stats: NameStats,
    areas: Vec<u32>,
}

#[derive(Debug)]
pub struct Builder {
    names: HashMap<(Field, String), NameStats>,
    streamed: spill::Streamed,
    areas: HashMap<RowIndex, Area>,
    area_pairs: Vec<u64>,
    place_names: Vec<(String, u32, u8)>,
    country_codes: HashMap<RowIndex, CountryCode>,
    region_groups: HashMap<RowIndex, Vec<RowIndex>>,
    stated_regions: HashMap<String, StatedRegion>,
}

#[derive(Debug, Default)]
struct StatedRegion {
    records: u64,
    regions: HashMap<RowIndex, u64>,
}

impl Builder {
    pub fn new(scratch: &Arc<Scratch>, memory: &Arc<MemoryBudget>, share: usize) -> Self {
        Self {
            names: HashMap::new(),
            streamed: spill::Streamed::new(scratch, memory, share),
            areas: HashMap::new(),
            area_pairs: Vec::new(),
            place_names: Vec::new(),
            country_codes: HashMap::new(),
            region_groups: HashMap::new(),
            stated_regions: HashMap::new(),
        }
    }

    pub fn set_country_codes(&mut self, codes: HashMap<RowIndex, CountryCode>) {
        self.country_codes = codes;
    }

    pub fn set_region_groups(&mut self, groups: HashMap<RowIndex, Vec<RowIndex>>) {
        self.region_groups = groups;
    }

    pub fn add_place(&mut self, place: RowIndex, context: &RecordContext, names: &RecordNames) {
        let Ok(place) = u32::try_from(place) else {
            return;
        };
        for parent in context.admin_context.parent_record_ids() {
            if let Ok(parent) = u32::try_from(parent)
                && parent != place
            {
                self.area_pairs.push(nesting_pair(place, parent));
            }
        }
        for (field, name, level) in &names.names {
            if Field::AREAS.contains(field) {
                self.place_names.push((name.clone(), place, *level));
            }
        }
    }

    pub fn add(&mut self, names: RecordNames, context: Option<&RecordContext>) -> Result<()> {
        let tuple = context.map(|context| &context.admin_context);
        let country = tuple
            .and_then(AdminContextTuple::country_record_id)
            .and_then(|id| self.country_codes.get(&id).copied())
            .or(names.country);
        let regions = tuple
            .into_iter()
            .flat_map(AdminContextTuple::entries)
            .filter(|entry| {
                entry
                    .tiers
                    .iter()
                    .any(|tier| matches!(tier, PlaceLayer::Region | PlaceLayer::SubRegion))
            })
            .map(|entry| entry.record_id)
            .collect::<Vec<_>>();
        for (field, name, level) in names.names {
            if field == Field::Region && !names.place {
                let stated = match self.stated_regions.get_mut(&name) {
                    Some(stated) => stated,
                    None => self.stated_regions.entry(name.clone()).or_default(),
                };
                stated.records += 1;
                for region in &regions {
                    *stated.regions.entry(*region).or_default() += 1;
                }
            }
            if spill::Streamed::FIELDS.contains(&field) {
                self.streamed.add(field, name, country, level)?;
                continue;
            }
            let stats = self.names.entry((field, name)).or_default();
            stats.add(1, country);
            stats.levels |= level;
        }
        let Some(tuple) = tuple else {
            return Ok(());
        };
        let tiers = tuple.entries().iter().flat_map(|entry| {
            entry.tiers.iter().map(move |tier| {
                let (field, level) = field_and_level(tier);
                (field, level, Some(entry.record_id))
            })
        });
        for (field, level, area) in tuple
            .region_record_id()
            .and_then(|region| self.region_groups.get(&region))
            .into_iter()
            .flatten()
            .map(|group| (Field::Region, level::REGION, Some(*group)))
            .chain(tiers)
        {
            if let Some(area) = area {
                self.areas
                    .entry(area)
                    .or_insert_with(|| Area {
                        field,
                        level,
                        stats: NameStats {
                            levels: level,
                            ..NameStats::default()
                        },
                    })
                    .stats
                    .add(1, country);
            }
        }
        Ok(())
    }

    pub fn finish(
        self,
        pack: &mut Writer,
        area_names: &HashMap<RowIndex, Vec<String>>,
        contexts: &[AdminContextTuple],
    ) -> Result<()> {
        let Self {
            mut names,
            streamed,
            areas,
            area_pairs,
            place_names,
            country_codes,
            region_groups,
            stated_regions,
        } = self;
        let mut places = BTreeMap::<String, Vec<u32>>::new();
        let mut levels = HashMap::<String, u8>::new();
        let mut aliases = HashMap::<String, Alias>::new();
        let mut numbered = HashMap::<(Field, String), (NameStats, HashSet<String>)>::new();
        for (
            area,
            Area {
                field,
                level,
                stats,
            },
        ) in &areas
        {
            let id = u32::try_from(*area).ok();
            let keys = area_names
                .get(area)
                .into_iter()
                .flatten()
                .filter_map(|name| dictionary_key(name))
                .collect::<HashSet<_>>();
            for key in keys {
                if level & level::ALIASED != 0 {
                    for alias in admin_aliases(&key) {
                        let alias = aliases.entry(alias).or_default();
                        if !alias.fields.contains(field) {
                            alias.fields.push(*field);
                        }
                        alias.stats.merge(stats);
                        alias.areas.extend(id);
                    }
                }
                if let Some(masked) = mask_numerals(&key) {
                    let (masked_stats, keys) = numbered.entry((*field, masked)).or_default();
                    masked_stats.merge(stats);
                    keys.insert(key.clone());
                }
                names.entry((*field, key.clone())).or_default().merge(stats);
                *levels.entry(key.clone()).or_default() |= level;
                places.entry(key).or_default().extend(id);
            }
        }
        let mut names_of = HashMap::<u32, HashSet<String>>::new();
        for (area, names) in area_names {
            if let Ok(area) = u32::try_from(*area) {
                names_of
                    .entry(area)
                    .or_default()
                    .extend(names.iter().filter_map(|name| dictionary_key(name)));
            }
        }
        let mut place_levels = levels.clone();
        for (key, place, level) in place_names {
            names_of.entry(place).or_default().insert(key.clone());
            *place_levels.entry(key.clone()).or_default() |= level;
            places.entry(key).or_default().push(place);
        }
        for (key, alias) in aliases {
            let [field] = alias.fields[..] else {
                continue;
            };
            let other_field = levels
                .get(&key)
                .is_some_and(|levels| levels & !level::of_field(field) != 0);
            if other_field {
                continue;
            }
            names
                .entry((field, key.clone()))
                .or_default()
                .merge(&alias.stats);
            places.entry(key).or_default().extend(alias.areas);
        }
        for ((field, masked), (stats, keys)) in numbered {
            if keys.len() < MIN_NUMBERED_NAMES
                || levels
                    .get(&masked)
                    .is_some_and(|levels| levels & !level::of_field(field) != 0)
            {
                continue;
            }
            names.entry((field, masked)).or_default().merge(&stats);
        }
        for (area, code) in &country_codes {
            let count = area_names
                .get(area)
                .and_then(|names| names.first())
                .and_then(|name| dictionary_key(name))
                .and_then(|name| names.get(&(Field::Country, name)))
                .map_or(1, |stats| stats.count.max(1));
            names
                .entry((Field::Country, code.as_str().to_ascii_lowercase()))
                .or_default()
                .add(count, Some(*code));
        }

        let mut fields = vec![BTreeMap::new(); Field::ALL.len()];
        for ((field, name), stats) in &names {
            fields[field.index()].insert(name.clone(), stats.entry());
        }
        let mut streamed = streamed.finish()?;
        fields[Field::StreetType.index()] = streamed.types().clone();
        let mut units = VOCABULARY.units.clone();
        for (word, entry) in &fields[Field::Unit.index()] {
            if entry.count >= MIN_UNIT_WORD_VALUES {
                units.entry(word.clone()).or_insert(*entry).count = entry.count;
            }
        }
        fields[Field::Unit.index()] = with_glued_forms(units);
        let mut words = VOCABULARY
            .pre_override_list_word_counts
            .iter()
            .map(|(word, count)| (word.clone(), Entry::counted(*count)))
            .collect::<BTreeMap<_, _>>();
        for (field, entries) in Field::ALL.into_iter().zip(&fields) {
            if field == Field::Poi {
                continue;
            }
            for name in entries.keys() {
                for word in name.split_whitespace() {
                    words.entry(word.to_string()).or_default().count += 1;
                }
            }
        }
        fields[Field::Word.index()] = words;
        for (field, phrase) in &VOCABULARY.overrides {
            fields[field.index()].remove(phrase);
        }
        for field in Field::ALL {
            if streamed.write(field, &fields[field.index()], pack)? {
                continue;
            }
            match VOCABULARY
                .list_fields
                .iter()
                .find(|(listed, _)| *listed == field)
            {
                Some((_, fst)) => pack.add(field.section(), DICTIONARY_VERSION, fst)?,
                None => pack.add(
                    field.section(),
                    DICTIONARY_VERSION,
                    &build_fst(&fields[field.index()])?,
                )?,
            }
        }
        places.retain(|key, _| {
            place_levels
                .get(key)
                .is_none_or(|levels| levels & (level::NEIGHBOURHOOD | level::PLACE) == 0)
        });
        let (map, ids) = area_sections(places);
        pack.add(AREAS_SECTION, DICTIONARY_VERSION, &map)?;
        pack.add(AREA_IDS_SECTION, DICTIONARY_VERSION, &ids)?;
        let shares_name = |left: u32, right: u32| {
            names_of
                .get(&left)
                .zip(names_of.get(&right))
                .is_some_and(|(left, right)| !left.is_disjoint(right))
        };
        let mut pairs = area_pairs
            .into_iter()
            .filter(|pair| !shares_name((pair >> 32) as u32, *pair as u32))
            .collect::<Vec<_>>();
        for context in contexts {
            let groups = context
                .region_record_id()
                .and_then(|region| region_groups.get(&region))
                .into_iter()
                .flatten()
                .copied();
            let ids = context
                .parent_record_ids()
                .chain(groups)
                .filter_map(|id| u32::try_from(id).ok())
                .collect::<Vec<_>>();
            for (index, left) in ids.iter().enumerate() {
                for right in &ids[index + 1..] {
                    pairs.push(nesting_pair(*left, *right));
                }
            }
        }
        pack.add(NESTING_SECTION, NESTING_VERSION, &nesting_section(pairs)?)?;
        let mut groups = region_groups
            .iter()
            .flat_map(|(region, groups)| groups.iter().map(move |group| (*region, *group)))
            .filter_map(|(region, group)| {
                let region = u64::from(u32::try_from(region).ok()?);
                Some((region << 32) | u64::from(u32::try_from(group).ok()?))
            })
            .collect::<Vec<_>>();
        groups.sort_unstable();
        groups.dedup();
        let groups = groups
            .iter()
            .flat_map(|pair| pair.to_le_bytes())
            .collect::<Vec<_>>();
        pack.add(REGION_GROUPS_SECTION, DICTIONARY_VERSION, &groups)?;
        let (map, ids) = area_sections(region_lists(&areas, area_names, stated_regions));
        pack.add(REGIONS_SECTION, DICTIONARY_VERSION, &map)?;
        pack.add(REGION_IDS_SECTION, DICTIONARY_VERSION, &ids)?;
        Ok(())
    }
}

fn region_lists(
    areas: &HashMap<RowIndex, Area>,
    area_names: &HashMap<RowIndex, Vec<String>>,
    stated_regions: HashMap<String, StatedRegion>,
) -> BTreeMap<String, Vec<u32>> {
    let mut lists = BTreeMap::<String, Vec<u32>>::new();
    for (area, Area { field, .. }) in areas {
        let Ok(id) = u32::try_from(*area) else {
            continue;
        };
        if *field != Field::Region {
            continue;
        }
        for key in area_names
            .get(area)
            .into_iter()
            .flatten()
            .filter_map(|name| dictionary_key(name))
        {
            lists.entry(key).or_default().push(id);
        }
    }
    for (key, stated) in stated_regions {
        let least = stated.records as f64 * STATED_REGION_SHARE;
        for (region, count) in stated.regions {
            if count as f64 >= least
                && let Ok(id) = u32::try_from(region)
            {
                lists.entry(key.clone()).or_default().push(id);
            }
        }
    }
    lists
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Attach {
    Word,
    WordBefore,
    WordAfter,
    After,
    Before,
}

fn admin_types() -> &'static FxHashMap<String, Vec<(usize, Attach)>> {
    static TYPES: OnceLock<FxHashMap<String, Vec<(usize, Attach)>>> = OnceLock::new();
    TYPES.get_or_init(|| {
        let phrases = |list: &'static str| {
            list.lines()
                .map(str::trim)
                .filter(|line| !line.is_empty() && !line.starts_with('#'))
                .flat_map(|line| line.split('|'))
        };
        let mut types = Vec::new();
        for phrase in phrases(LIBPOSTAL_QUALIFIERS) {
            let attached = phrase
                .chars()
                .next()
                .is_some_and(|first| is_unspaced(first) || first.script() == Script::Hangul);
            let attach = if attached {
                Attach::After
            } else {
                Attach::WordAfter
            };
            types.extend(dictionary_key(phrase).map(|key| (key, attach)));
        }
        for phrase in phrases(ADMIN_TYPES).chain(phrases(LIBPOSTAL_ADMIN_AFFIXES)) {
            let (phrase, attach) = if let Some(phrase) = phrase.strip_prefix('-') {
                (phrase, Attach::After)
            } else if let Some(phrase) = phrase.strip_suffix('-') {
                (phrase, Attach::Before)
            } else if let Some(phrase) = phrase.strip_suffix(" ~") {
                if let Some(kind) = phrase.strip_suffix(" of") {
                    types.extend(dictionary_key(kind).map(|key| (key, Attach::WordAfter)));
                }
                (phrase, Attach::WordBefore)
            } else if let Some(phrase) = phrase.strip_prefix("~ ") {
                (phrase, Attach::WordAfter)
            } else {
                (phrase, Attach::Word)
            };
            types.extend(dictionary_key(phrase).map(|key| (key, attach)));
        }
        types.sort();
        types.dedup();
        let mut index = FxHashMap::<String, Vec<(usize, Attach)>>::default();
        for (rank, (phrase, attach)) in types.into_iter().enumerate() {
            index.entry(phrase).or_default().push((rank, attach));
        }
        index
    })
}

pub fn designates_unit(key: &str) -> bool {
    VOCABULARY.units.contains_key(key)
}

pub(crate) fn is_admin_type(key: &str) -> bool {
    admin_types().contains_key(key)
}

pub(crate) fn same_admin_name(left: &str, right: &str) -> bool {
    left == right
        || admin_aliases(left).iter().any(|alias| alias == right)
        || admin_aliases(right).iter().any(|alias| alias == left)
}

pub(crate) fn admin_aliases(key: &str) -> Vec<String> {
    let types = admin_types();
    let mut rests = Vec::new();
    for at in key.char_indices().map(|(at, _)| at).chain([key.len()]) {
        let (head, tail) = key.split_at(at);
        for (rank, attach) in types.get(head).into_iter().flatten() {
            let rest = match attach {
                Attach::Word | Attach::WordBefore => tail.strip_prefix(' '),
                Attach::Before => Some(tail).filter(|rest| !rest.starts_with(' ')),
                Attach::WordAfter | Attach::After => None,
            };
            let order = (*rank, u8::from(*attach == Attach::Word));
            rests.extend(rest.map(|rest| (order, rest)));
        }
        for (rank, attach) in types.get(tail).into_iter().flatten() {
            let rest = match attach {
                Attach::Word | Attach::WordAfter => head.strip_suffix(' '),
                Attach::After => Some(head).filter(|rest| !rest.ends_with(' ')),
                Attach::WordBefore | Attach::Before => None,
            };
            rests.extend(rest.map(|rest| ((*rank, 0), rest)));
        }
    }
    rests.sort_unstable_by_key(|(order, _)| *order);
    let mut aliases = Vec::<String>::new();
    for (_, rest) in rests {
        let usable = rest.chars().count() >= 2
            && !rest.chars().any(is_numeral)
            && rest.chars().any(char::is_alphabetic);
        if usable && !aliases.iter().any(|alias| alias == rest) {
            aliases.push(rest.to_string());
        }
    }
    aliases
}

fn street_alias_keys(key: &str, types: &BTreeMap<String, Entry>) -> (Option<String>, Vec<String>) {
    let words = key
        .split_whitespace()
        .filter(|word| !types.contains_key(*word))
        .collect::<Vec<_>>();
    let named = words.join(" ");
    let bare = (!named.is_empty() && named != key).then_some(named);
    let tails = (1..words.len())
        .map(|start| words[start..].join(" "))
        .filter(|last| last.chars().count() >= MIN_TAIL_CHARS)
        .collect();
    (bare, tails)
}

fn merge_alias(held: &mut Entry, entry: Entry) {
    if entry.count > held.count {
        held.country = entry.country;
    }
    held.count = held.count.saturating_add(entry.count);
    held.levels |= entry.levels;
}

fn count_street_ends(ends: &mut HashMap<String, u64>, name: &str) {
    let words = name.split_whitespace().collect::<Vec<_>>();
    if words.len() < 2 {
        return;
    }
    let distinct = [words[0], words[words.len() - 1]]
        .into_iter()
        .collect::<HashSet<_>>();
    for word in distinct {
        *ends.entry(word.to_string()).or_default() += 1;
    }
}

fn street_types(ends: HashMap<String, u64>, names: u64) -> BTreeMap<String, Entry> {
    let threshold = ((names as f64 * STREET_TYPE_SHARE) as u64).max(MIN_STREET_TYPE_NAMES);
    let mut types = VOCABULARY.street_types.clone();
    for (word, count) in ends {
        if count >= threshold && !word.chars().any(char::is_numeric) {
            types.entry(word).or_default().count += count;
        }
    }
    types
}

fn unit_designators(value: &str) -> Vec<String> {
    let tokens = super::Tokens::new(value);
    if !tokens
        .words
        .iter()
        .any(|word| word.chars().any(char::is_numeric))
    {
        return Vec::new();
    }
    let mut words = tokens
        .words
        .into_iter()
        .filter(|word| {
            word.chars().count() >= 2
                && word.chars().all(char::is_alphabetic)
                && !word.chars().any(super::is_unspaced)
        })
        .collect::<Vec<_>>();
    words.sort_unstable();
    words.dedup();
    words
}

fn vocabulary_overrides() -> Vec<(Field, String)> {
    VOCABULARY_OVERRIDES
        .lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| {
            let (field, phrase) = line.split_once('\t')?;
            let field = match field {
                "unit" => Field::Unit,
                "po_box" => Field::PoBox,
                "level" => Field::Level,
                "building" => Field::Building,
                "street_type" => Field::StreetType,
                "directional" => Field::Directional,
                "near" => Field::Near,
                "category" => Field::Category,
                _ => return None,
            };
            Some((field, dictionary_key(phrase)?))
        })
        .collect()
}

fn with_glued_forms(mut entries: BTreeMap<String, Entry>) -> BTreeMap<String, Entry> {
    let glued = entries
        .iter()
        .filter(|(key, _)| key.contains(' '))
        .map(|(key, entry)| (key.replace(' ', ""), *entry))
        .collect::<Vec<_>>();
    for (key, entry) in glued {
        entries.entry(key).or_insert(entry);
    }
    entries
}

const LIST_FIELDS: [(Field, &str); 6] = [
    (Field::PoBox, LIBPOSTAL_PO_BOXES),
    (Field::Level, LIBPOSTAL_LEVEL_TYPES),
    (Field::Building, LIBPOSTAL_BUILDING_TYPES),
    (Field::Directional, LIBPOSTAL_DIRECTIONALS),
    (Field::Near, LIBPOSTAL_NEAR),
    (Field::Category, LIBPOSTAL_CATEGORIES),
];

struct Vocabulary {
    units: BTreeMap<String, Entry>,
    street_types: BTreeMap<String, Entry>,
    list_fields: Vec<(Field, Vec<u8>)>,
    pre_override_list_word_counts: BTreeMap<String, u64>,
    overrides: Vec<(Field, String)>,
}

static VOCABULARY: LazyLock<Vocabulary> = LazyLock::new(|| {
    let mut units = vocabulary(UNIT_WORDS);
    for list in [
        LIBPOSTAL_UNIT_TYPES,
        LIBPOSTAL_STAIRCASES,
        LIBPOSTAL_ENTRANCES,
    ] {
        units.extend(vocabulary(list));
    }
    let mut street_types = vocabulary(STREET_TYPE_WORDS);
    street_types.extend(vocabulary(LIBPOSTAL_STREET_TYPES));
    let overrides = vocabulary_overrides();
    let mut pre_override_list_word_counts = BTreeMap::<String, u64>::new();
    let list_fields = LIST_FIELDS
        .into_iter()
        .map(|(field, list)| {
            let mut entries = match field {
                Field::PoBox | Field::Level => with_glued_forms(vocabulary(list)),
                _ => vocabulary(list),
            };
            for name in entries.keys() {
                for word in name.split_whitespace() {
                    *pre_override_list_word_counts
                        .entry(word.to_string())
                        .or_default() += 1;
                }
            }
            for (overridden, phrase) in &overrides {
                if *overridden == field {
                    entries.remove(phrase);
                }
            }
            (field, build_fst(&entries).expect("in-memory FST"))
        })
        .collect();
    Vocabulary {
        units,
        street_types,
        list_fields,
        pre_override_list_word_counts,
        overrides,
    }
});

pub(super) fn vocabulary(list: &str) -> BTreeMap<String, Entry> {
    list.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .flat_map(|line| line.split('|'))
        .filter_map(dictionary_key)
        .map(|word| (word, Entry::counted(1)))
        .collect()
}

fn field_and_level(tier: PlaceLayer) -> (Field, u8) {
    match tier {
        PlaceLayer::Country => (Field::Country, level::COUNTRY),
        PlaceLayer::Region | PlaceLayer::SubRegion => (Field::Region, level::REGION),
        PlaceLayer::District | PlaceLayer::SubDistrict => (Field::Locality, level::DISTRICT),
        PlaceLayer::Locality | PlaceLayer::SubLocality => (Field::Locality, level::LOCALITY),
        PlaceLayer::Neighbourhood | PlaceLayer::SubNeighbourhood => {
            (Field::Locality, level::NEIGHBOURHOOD)
        }
        PlaceLayer::Place => (Field::Locality, level::PLACE),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::LazyLock;

    use super::*;
    use crate::test_support::TempDir;

    #[test]
    fn type_words_are_dropped_only_on_the_side_they_are_written() {
        let aliases = |key: &str| admin_aliases(key);
        assert!(
            aliases("bundesland nordrhein westfalen").contains(&"nordrhein westfalen".to_string())
        );
        assert!(aliases("landkreis barnim").contains(&"barnim".to_string()));
        assert!(aliases("nagoya shi").contains(&"nagoya".to_string()));
        assert!(aliases("nagoyashi").contains(&"nagoya".to_string()));
        assert!(!aliases("chome taitoku").contains(&"taitoku".to_string()));
        assert!(!aliases("shi nagoya").contains(&"nagoya".to_string()));
    }

    #[test]
    fn a_name_is_the_same_with_or_without_the_word_for_its_type() {
        assert!(same_admin_name("narva linn", "narva"));
        assert!(same_admin_name("narva", "narva linn"));
        assert!(same_admin_name("narva", "narva"));
        assert!(!same_admin_name("narva", "tartu linn"));
        assert!(!same_admin_name("narva linn", "narva joesuu"));
    }

    fn named(names: &RecordNames) -> Vec<(Field, String)> {
        names
            .names
            .iter()
            .map(|(field, name, _)| (*field, name.clone()))
            .collect()
    }

    fn entry(count: u64, country: Option<&str>) -> Entry {
        Entry {
            count,
            country: country.and_then(CountryCode::parse),
            levels: 0,
        }
    }

    #[test]
    fn entries_round_trip_count_and_country() {
        for value in [
            entry(0, None),
            entry(7, Some("CA")),
            entry(COUNT_MASK, Some("de")),
        ] {
            assert_eq!(Entry::decode(value.encode()), value);
        }
        assert_eq!(
            Entry::decode(entry(u64::MAX, None).encode()).count,
            COUNT_MASK
        );
    }

    #[test]
    fn edit_distances_agree_with_the_levenshtein_automaton() {
        use levenshtein_automata::{Distance, LevenshteinAutomatonBuilder};

        let mut names = vec![String::new()];
        let mut longest = names.clone();
        for _ in 0..6 {
            longest = longest
                .iter()
                .flat_map(|name| ['a', 'b', 'é'].map(|next| format!("{name}{next}")))
                .collect();
            names.extend(longest.iter().cloned());
        }
        for edits in [1, 2] {
            let automata = LevenshteinAutomatonBuilder::new(edits, true);
            for word in ["abéa", "aabb", "babéb", "é"] {
                let automaton = automata.build_dfa(word);
                let letters = word.chars().collect::<Vec<_>>();
                for name in &names {
                    let state = name.chars().fold(EditDistance::default(), |state, next| {
                        state.after(&letters, next)
                    });
                    let expected = match automaton.eval(name) {
                        Distance::Exact(distance) => Some(distance),
                        Distance::AtLeast(_) => None,
                    };
                    let found = Some(state.whole(&letters)).filter(|found| *found <= edits);
                    assert_eq!(found, expected, "{word} {name} {edits}");
                }
            }
        }
    }

    #[test]
    fn a_fuzzy_match_outside_ascii_counts_letters_not_bytes() {
        let dictionaries = Dictionaries::from_entries([
            (Field::Locality, "łódźka", entry(9, None)),
            (Field::Locality, "łodzie", entry(700, None)),
        ]);
        let (name, hit) = dictionaries
            .fuzzy(Field::Locality, "łóдźka", 1)
            .expect("one letter");
        assert_eq!((name.as_str(), hit.distance), ("łódźka", 1));
        assert!(dictionaries.fuzzy(Field::Locality, "lódźka", 2).is_none());
    }

    #[test]
    fn fuzzy_lookup_finds_the_nearest_most_used_name() {
        let dictionaries = Dictionaries::from_entries([
            (Field::Locality, "toronto", entry(900, Some("CA"))),
            (Field::Locality, "torino", entry(50, Some("IT"))),
            (Field::Locality, "trenton", entry(20, Some("CA"))),
        ]);
        let (name, hit) = dictionaries
            .fuzzy(Field::Locality, "torontoo", 1)
            .expect("one edit");
        assert_eq!(name, "toronto");
        assert_eq!(
            hit,
            Match {
                entry: entry(900, Some("CA")),
                distance: 1
            }
        );
        let (_, hit) = dictionaries
            .fuzzy(Field::Locality, "tornoto", 1)
            .expect("transposed");
        assert_eq!(hit.distance, 1);
        assert!(dictionaries.fuzzy(Field::Locality, "toront0x", 1).is_none());
        let (name, hit) = dictionaries
            .fuzzy(Field::Locality, "toroino", 2)
            .expect("nearer");
        assert_eq!((name.as_str(), hit.distance), ("torino", 1));
        let (name, hit) = dictionaries
            .fuzzy(Field::Locality, "toranio", 2)
            .expect("tie");
        assert_eq!((name.as_str(), hit.distance), ("toronto", 2));
        let (_, hit) = dictionaries
            .fuzzy(Field::Locality, "torino", 2)
            .expect("exact");
        assert_eq!(hit.distance, 0);
        assert!(dictionaries.fuzzy(Field::Street, "toronto", 2).is_none());
        let tied = Dictionaries::from_entries([
            (Field::Locality, "berm", entry(5, None)),
            (Field::Locality, "bern", entry(5, None)),
        ]);
        let (name, _) = tied.fuzzy(Field::Locality, "berx", 1).expect("one edit");
        assert_eq!(name, "berm");
        assert_eq!(
            dictionaries.country_weight(CountryCode::parse("CA").unwrap()),
            0.0
        );
    }

    fn street_sections(share: usize) -> TempDir {
        let dir = TempDir::new("street-sections");
        let scratch = Scratch::create(dir.join("scratch")).expect("scratch");
        let mut builder = Builder::new(&scratch, &MemoryBudget::unlimited(), share);
        for (street, country, records) in [
            ("calle pintor ribera", "ES", 2),
            ("pintor ribera", "PT", 2),
            ("king street", "CA", 5),
            ("king road", "GB", 5),
            ("main", "CA", 1),
        ] {
            for _ in 0..records {
                builder
                    .add(
                        RecordNames {
                            names: vec![(Field::Street, street.to_string(), 0)],
                            country: CountryCode::parse(country),
                            place: false,
                        },
                        None,
                    )
                    .expect("add");
            }
        }
        let mut pack = Writer::create(dir.join("pack.ogp")).expect("pack");
        builder
            .finish(&mut pack, &HashMap::new(), &[])
            .expect("finish");
        pack.finish().expect("seal");
        dir
    }

    #[test]
    fn a_street_is_keyed_without_its_type_and_by_its_last_words() {
        let spilled = street_sections(1);
        let held = street_sections(usize::MAX);
        let open = |dir: &TempDir| Container::open(dir.join("pack.ogp")).expect("open");
        let (spilled, held) = (open(&spilled), open(&held));
        for field in [
            Field::Street,
            Field::StreetBare,
            Field::StreetTail,
            Field::Word,
        ] {
            assert_eq!(
                spilled
                    .raw_section(field.section())
                    .expect("section")
                    .as_slice(),
                held.raw_section(field.section())
                    .expect("section")
                    .as_slice(),
                "{field:?}"
            );
        }
        let dictionaries = Dictionaries::open(&spilled).expect("dicts");
        let entries = |field| {
            ["pintor ribera", "king", "main", "ribera"]
                .into_iter()
                .filter_map(|key| Some((key, dictionaries.get(field, key)?)))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            entries(Field::StreetBare),
            [
                ("pintor ribera", entry(2, Some("ES"))),
                ("king", entry(10, Some("GB"))),
            ],
            "a street without a type word has no alias; one alias of two streets adds up, \
             and keeps the country of the first street when their counts tie"
        );
        assert_eq!(
            entries(Field::StreetTail),
            [("ribera", entry(4, Some("ES")))],
            "the last words of a street of several name words"
        );
        assert_eq!(
            dictionaries.get(Field::Word, "pintor"),
            Some(entry(3, None))
        );
        assert_eq!(dictionaries.get(Field::Word, "king"), Some(entry(3, None)));
        assert_eq!(
            dictionaries.get(Field::Word, "ribera"),
            Some(entry(
                4 + VOCABULARY.pre_override_list_word_counts["ribera"],
                None
            )),
            "a listed word adds its list count to the streets'"
        );
        let (listed, count) = VOCABULARY
            .pre_override_list_word_counts
            .first_key_value()
            .expect("listed words");
        assert_eq!(
            dictionaries.get(Field::Word, listed),
            Some(entry(*count, None))
        );
    }

    #[test]
    fn street_types_are_the_words_many_street_names_start_or_end_with() {
        let mut streets = BTreeMap::new();
        for index in 0..30 {
            streets.insert(format!("name{index} street"), entry(1, None));
            streets.insert(format!("rue name{index}"), entry(1, None));
        }
        streets.insert("king street west".to_string(), entry(1, None));
        let mut ends = HashMap::new();
        for name in streets.keys() {
            count_street_ends(&mut ends, name);
        }
        let types = street_types(ends, streets.len() as u64);
        assert!(types.contains_key("street"));
        assert!(types.contains_key("rue"));
        assert!(types.contains_key("strasse"));
        assert!(!types.contains_key("king"));
        assert!(!types.contains_key("name1"));
    }

    #[test]
    fn a_word_ending_exactly_the_least_number_of_street_names_is_learned_as_a_type() {
        let mut ends = HashMap::new();
        for index in 0..MIN_STREET_TYPE_NAMES {
            count_street_ends(&mut ends, &format!("name{index} zorblax"));
        }
        for index in 0..MIN_STREET_TYPE_NAMES - 1 {
            count_street_ends(&mut ends, &format!("name{index} quorlane"));
        }
        let types = street_types(ends, 1000);
        assert_eq!(
            types.get("zorblax"),
            Some(&Entry::counted(MIN_STREET_TYPE_NAMES))
        );
        assert!(!types.contains_key("quorlane"));
    }

    #[test]
    fn places_are_named_by_every_name_with_unspaced_scripts_glued() {
        let place = Record::Place(
            PlaceLayer::Locality,
            crate::record::PlaceRecord {
                name: "横浜市".into(),
                alt_names: vec!["よこはま し".into(), "Yokohama-shi".into()],
                place_type: "admin_level:7".into(),
                geometry: crate::geo::point_geometry(139.6, 35.4),
                source: crate::record::SourceProvenance::osm(
                    crate::record::ObjectType::Relation,
                    1,
                ),
                prominence: Default::default(),
                wikidata: None,
            },
        );
        assert_eq!(
            named(&RecordNames::of(&place)),
            vec![
                (Field::Locality, "横浜市".to_string()),
                (Field::Locality, "よこはまし".to_string()),
                (Field::Locality, "yokohama shi".to_string()),
            ]
        );
    }

    #[test]
    fn pois_are_named_by_every_name() {
        let poi = Record::Poi(crate::record::PoiRecord {
            name: "Cafe Uno".into(),
            alt_names: vec!["カフェ ウノ".into()],
            category: "amenity:cafe".into(),
            address: None,
            geometry: crate::geo::point_geometry(0.0, 0.0),
            location_precision: crate::record::LocationPrecision::Point,
            source: crate::record::SourceProvenance::osm(crate::record::ObjectType::Node, 1),
            prominence: Default::default(),
            wikidata: None,
            brand: None,
            details: None,
            gers_aliases: Vec::new(),
            aliases: Vec::new(),
        });
        assert_eq!(
            named(&RecordNames::of(&poi)),
            vec![
                (Field::Poi, "cafe uno".to_string()),
                (Field::Poi, "カフェウノ".to_string()),
            ]
        );
    }

    static DICTIONARY_SECTIONS: LazyLock<TempDir> = LazyLock::new(|| {
        let dir = TempDir::new("dictionary-sections");
        let address = |unit: &str| {
            Record::Address(crate::record::AddressRecord {
                building: None,
                access: Vec::new(),
                disputed: false,
                street_postcodes: Vec::new(),
                address: AddressComponents {
                    block_number_len: None,
                    areas: Vec::new(),
                    number: "1".into(),
                    street: Some("Main Street".into()),
                    place: None,
                    unit: Some(unit.into()),
                    locality: None,
                    region: None,
                    postcode: None,
                    country: None,
                },
                geometry: crate::geo::point_geometry(0.0, 0.0),
                location_precision: crate::record::LocationPrecision::Point,
                source: crate::record::SourceProvenance::osm(crate::record::ObjectType::Node, 1),
            })
        };
        let context = |tiers: &[(PlaceLayer, RowIndex)]| RecordContext {
            admin_context: AdminContextTuple::from_tiers(tiers.iter().copied()),
            outer_only: false,
            ..Default::default()
        };
        let scratch = Scratch::create(dir.join("scratch")).expect("scratch");
        let mut builder = Builder::new(&scratch, &MemoryBudget::unlimited(), 1 << 20);
        let chiyoda = context(&[(PlaceLayer::Locality, 9)]);
        for _ in 0..3 {
            builder
                .add(RecordNames::default(), Some(&chiyoda))
                .expect("add");
        }
        let nested = [(1, 2), (3, 4), (3, 5)].map(|(region, locality)| {
            context(&[
                (PlaceLayer::Region, region),
                (PlaceLayer::Locality, locality),
            ])
        });
        for context in &nested {
            builder
                .add(RecordNames::default(), Some(context))
                .expect("add");
        }
        for index in 0..MIN_UNIT_WORD_VALUES {
            builder
                .add(RecordNames::of(&address(&format!("Bay {index}"))), None)
                .expect("add");
        }
        builder
            .add(RecordNames::of(&address("Booth 1")), None)
            .expect("add");
        let names = HashMap::from([
            (1, vec!["愛知県".to_string()]),
            (2, vec!["名古屋市".to_string()]),
            (3, vec!["京都府".to_string()]),
            (4, vec!["京都市".to_string()]),
            (5, vec!["宇治市".to_string()]),
            (9, vec!["千代田区".to_string(), "Chiyoda".to_string()]),
        ]);
        let contexts = std::iter::once(&chiyoda)
            .chain(&nested)
            .map(|context| context.admin_context.clone())
            .collect::<Vec<_>>();
        let mut pack = Writer::create(dir.join("pack.ogp")).expect("pack");
        builder
            .finish(&mut pack, &names, &contexts)
            .expect("finish");
        pack.finish().expect("seal");
        dir
    });

    fn dictionary_sections() -> Dictionaries {
        let path = DICTIONARY_SECTIONS.join("pack.ogp");
        Dictionaries::open(&Container::open(&path).expect("open")).expect("dicts")
    }

    #[test]
    fn every_name_of_an_area_counts_the_records_in_it() {
        let dictionaries = dictionary_sections();
        for key in ["千代田区", "chiyoda"] {
            assert_eq!(
                dictionaries
                    .get(Field::Locality, key)
                    .map(|entry| entry.count),
                Some(3),
                "{key}"
            );
        }
    }

    #[test]
    fn admin_areas_are_also_named_without_their_type_word() {
        let aliases = |key: &str| admin_aliases(key);
        assert_eq!(aliases("愛知県"), ["愛知"]);
        assert_eq!(aliases("東京都"), ["東京"]);
        assert_eq!(aliases("とうきょうと"), ["とうきょう"]);
        assert_eq!(aliases("freistaat bayern"), ["bayern"]);
        assert!(aliases("comunidad de madrid").contains(&"madrid".to_string()));
        assert_eq!(aliases("aichi prefecture"), ["aichi"]);
        assert_eq!(aliases("경기도"), ["경기"]);
        assert_eq!(aliases("จังหวัดเชียงใหม่"), ["เชียงใหม่"]);
        assert!(aliases("北区").is_empty());
        assert!(aliases("3丁目").is_empty());
        assert!(aliases("statesville").is_empty());
    }

    #[test]
    fn aliases_and_nesting_come_from_the_areas_records_lie_in() {
        let dictionaries = dictionary_sections();
        assert!(dictionaries.contains(Field::Region, "愛知"));
        assert!(dictionaries.contains(Field::Locality, "名古屋"));
        assert!(!dictionaries.contains(Field::Region, "京都"));
        assert!(!dictionaries.contains(Field::Locality, "京都"));
        assert_eq!(dictionaries.areas("愛知"), [1]);
        assert_eq!(dictionaries.areas("名古屋市"), [2]);
        assert!(dictionaries.nest(&[1], &[2]));
        assert!(dictionaries.nest(&[3], &[4]) && dictionaries.nest(&[5], &[3]));
        assert!(!dictionaries.nest(&[1], &[4]), "Kyoto is not in Aichi");
        assert!(!dictionaries.nest(&[4], &[5]), "two cities of one region");
        assert!(dictionaries.areas("札幌").is_empty());
    }

    #[test]
    fn a_name_of_too_many_areas_lists_none() {
        let many = (0..=MAX_AREAS_PER_NAME as u32).collect::<Vec<_>>();
        let dictionaries = Dictionaries::empty().with_areas(
            &[("中央区", &many[..]), ("東京都", &[7]), ("銀座", &[9, 8])],
            &[(8, 7)],
        );
        assert!(dictionaries.areas("中央区").is_empty());
        assert_eq!(dictionaries.areas("銀座"), [8, 9]);
        assert!(dictionaries.nest(&[7], &[9, 8]));
        assert!(!dictionaries.nest(&[7], &[9]));
    }

    #[test]
    fn words_many_units_are_written_with_are_unit_words() {
        let dictionaries = dictionary_sections();
        assert!(dictionaries.contains(Field::Unit, "bay"));
        assert!(!dictionaries.contains(Field::Unit, "booth"), "too few");
        assert!(dictionaries.contains(Field::Unit, "suite"), "vendored");
        assert!(dictionaries.keys(Field::Unit).contains(&"bay".to_string()));
    }

    #[test]
    fn unit_designators_are_the_words_of_a_numbered_unit() {
        assert_eq!(unit_designators("Suite 200, Floor 3"), ["floor", "suite"]);
        assert_eq!(unit_designators("Apt. 4B"), ["apt"]);
        assert!(unit_designators("Penthouse").is_empty(), "no number");
        assert!(unit_designators("B 12").is_empty(), "one letter");
        assert!(unit_designators("301号室").is_empty(), "unspaced script");
    }

    #[test]
    fn records_name_their_streets_areas_and_country() {
        let names = RecordNames::of(&Record::Address(crate::record::AddressRecord {
            building: None,
            access: Vec::new(),
            disputed: false,
            street_postcodes: Vec::new(),
            address: AddressComponents {
                block_number_len: None,
                areas: vec!["Liberty Village".into()],
                number: "670".into(),
                street: Some("King Street West".into()),
                place: None,
                unit: None,
                locality: Some("Toronto".into()),
                region: Some("ON".into()),
                postcode: Some("M5V 1M9".into()),
                country: Some("CA".into()),
            },
            geometry: crate::geo::point_geometry(-79.4, 43.6),
            location_precision: crate::record::LocationPrecision::Point,
            source: crate::record::SourceProvenance::osm(crate::record::ObjectType::Node, 1),
        }));
        assert_eq!(
            names
                .names
                .iter()
                .map(|(_, _, level)| *level)
                .collect::<Vec<_>>(),
            [
                0,
                level::LOCALITY,
                level::NEIGHBOURHOOD,
                level::REGION,
                level::COUNTRY
            ]
        );
        assert_eq!(
            named(&names),
            vec![
                (Field::Street, "king street west".to_string()),
                (Field::Locality, "toronto".to_string()),
                (Field::Locality, "liberty village".to_string()),
                (Field::Region, "on".to_string()),
                (Field::Country, "ca".to_string()),
            ]
        );
        assert_eq!(names.country, CountryCode::parse("CA"));
    }

    fn nesting(pairs: &[u64]) -> Nesting {
        Nesting::new(Bytes::new(
            nesting_section(pairs.to_vec()).expect("section"),
        ))
        .expect("valid")
    }

    #[test]
    fn nesting_finds_every_pair_and_no_other() {
        let pairs = (0..300u64)
            .map(|index| ((index / 7) << 32) | (index * 3 + 1))
            .chain([0, u64::MAX])
            .collect::<Vec<_>>();
        let set = nesting(&pairs);
        assert_eq!(set.count, pairs.len());
        let mut sorted = pairs;
        sorted.sort_unstable();
        for (index, pair) in sorted.iter().enumerate() {
            assert!(
                set.contains(*pair),
                "pair {index} at a block edge or inside"
            );
            if index + 1 < sorted.len() && pair + 1 < sorted[index + 1] {
                assert!(
                    !set.contains(pair + 1),
                    "between pairs {index} and the next"
                );
            }
        }
        let wide = nesting(&[0, u64::MAX]);
        assert!(wide.contains(0) && wide.contains(u64::MAX) && !wide.contains(1));
        let empty = nesting(&[]);
        assert!(!empty.contains(0));
        let tail = nesting(&[5, 9]);
        assert!(!tail.contains(4) && !tail.contains(10) && tail.contains(9));
    }

    #[test]
    fn nesting_holds_across_a_block_edge() {
        let pairs = (0..=(NESTING_BLOCK as u64 * 2))
            .map(|index| nesting_pair(index as u32, index as u32 + 1_000_000))
            .collect::<Vec<_>>();
        let set = nesting(&pairs);
        for index in [0, 127, 128, 255, 256] {
            assert!(set.contains(pairs[index]));
            assert!(!set.contains(pairs[index] + 1));
        }
        let dictionaries =
            Dictionaries::empty().with_areas(&[], &[(127, 1_000_127), (1_000_128, 128)]);
        assert!(dictionaries.nest(&[127], &[1_000_127]) && dictionaries.nest(&[128], &[1_000_128]));
        assert!(!dictionaries.nest(&[127], &[1_000_128]) && !dictionaries.nest(&[127], &[127]));
    }

    #[test]
    fn a_damaged_nesting_section_is_an_error() {
        let bytes = nesting_section((0..300).collect()).expect("section");
        let open = |bytes: &[u8]| Nesting::new(Bytes::new(bytes.to_vec()));
        assert!(open(&bytes).is_ok());
        assert!(open(&bytes[..7]).is_err());
        assert!(open(&bytes[..NESTING_HEADER + 3 * NESTING_ENTRY - 1]).is_err());
        let data_start = NESTING_HEADER + 3 * NESTING_ENTRY;
        assert!(open(&bytes[..=data_start]).is_err());
        let mut wide = bytes.clone();
        wide[NESTING_HEADER + 8] = 65;
        assert!(open(&wide).is_err());
        let mut far = bytes.clone();
        far[NESTING_HEADER + 9..NESTING_HEADER + 13].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(open(&far).is_err());
        let mut huge = bytes;
        huge[..8].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(open(&huge).is_err());
    }
}
