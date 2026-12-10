use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashMap},
    f64::consts::PI,
    fs::File,
    io::{self, BufWriter, Write},
    sync::Arc,
};

use fst::{Map, MapBuilder};
use rayon::prelude::*;

use super::{
    autocomplete_query_tokens,
    reach::{self, REACH_BANDS_M},
    search_key,
};
use crate::{
    container::{Bytes, Container},
    error::{Error, Result},
    extsort::{ExternalSorter, Scratch, ScratchFile, Spill},
    geo::dequantize,
    memory::Budget,
    pack::{self, RowIndex},
    util::{
        codec::{get_u64, put_u64, read_u64_le},
        geo::EARTH_RADIUS_M,
    },
};

pub(crate) const SECTION: &str = "places/prefix_lists";
const VERSION: u32 = 1;
const LABEL: &str = "prefix-lists";
const BLOCKS_PER_THREAD: u64 = 64;

pub(crate) const PREFIX_CHARS: usize = 4;
const LIST_LEN: usize = 32;
const CELL_REACHES: f64 = 2.0;
const WORLD: usize = REACH_BANDS_M.len();
const TWINS: usize = 8;

const PREFIX_BYTES: usize = PREFIX_CHARS * 4;
const KEY_BYTES: usize = PREFIX_BYTES + 5;
const ROW_BITS: u32 = 14;
const COLUMN_BITS: u32 = 15;

type Key = [u8; KEY_BYTES];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Part {
    Whole,
    Name,
    OtherName,
    Inside,
}

impl Part {
    pub(crate) const NAMED: [Self; 2] = [Self::Whole, Self::Name];
    pub(crate) const REST: [Self; 2] = [Self::OtherName, Self::Inside];
}

fn rows(level: usize) -> u32 {
    (PI * EARTH_RADIUS_M / (REACH_BANDS_M[level] * CELL_REACHES)).ceil() as u32
}

fn row_of(level: usize, lat: f64) -> u32 {
    let rows = rows(level);
    (((lat.clamp(-90.0, 90.0) + 90.0) / 180.0 * f64::from(rows)) as u32).min(rows - 1)
}

fn columns(level: usize, row: u32) -> u32 {
    let height = 180.0 / f64::from(rows(level));
    let south = f64::from(row) * height - 90.0;
    let poleward = south.abs().max((south + height).abs()).min(90.0);
    let around = 2.0 * PI * EARTH_RADIUS_M * poleward.to_radians().cos();
    ((around / (REACH_BANDS_M[level] * CELL_REACHES)) as u32).max(1)
}

fn column_of(columns: u32, lon: f64) -> u32 {
    let turn = (lon + 180.0).rem_euclid(360.0) / 360.0;
    ((turn * f64::from(columns)) as u32).min(columns - 1)
}

fn cell(level: usize, row: u32, column: u32) -> u32 {
    ((level as u32) << (ROW_BITS + COLUMN_BITS)) | (row << COLUMN_BITS) | column
}

const WORLD_CELL: u32 = (WORLD as u32) << (ROW_BITS + COLUMN_BITS);

fn cell_at(level: usize, lon: f64, lat: f64) -> u32 {
    let row = row_of(level, lat);
    cell(level, row, column_of(columns(level, row), lon))
}

fn cells_reached(level: usize, lon: f64, lat: f64, mut visit: impl FnMut(u32)) {
    let angle = REACH_BANDS_M[level] / EARTH_RADIUS_M;
    let (south, north) = (lat - angle.to_degrees(), lat + angle.to_degrees());
    let half_width = if south > -90.0 && north < 90.0 {
        (angle.sin() / lat.to_radians().cos())
            .min(1.0)
            .asin()
            .to_degrees()
    } else {
        180.0
    };
    for row in row_of(level, south)..=row_of(level, north) {
        let columns = columns(level, row);
        if half_width >= 180.0 {
            (0..columns).for_each(|column| visit(cell(level, row, column)));
            continue;
        }
        let east = column_of(columns, lon + half_width);
        let mut column = column_of(columns, lon - half_width);
        loop {
            visit(cell(level, row, column));
            if column == east {
                break;
            }
            column = (column + 1) % columns;
        }
    }
}

fn key(prefix: &str, part: Part, cell: u32) -> Option<Key> {
    if prefix.is_empty() || prefix.len() > PREFIX_BYTES {
        return None;
    }
    let mut key = [0u8; KEY_BYTES];
    key[..prefix.len()].copy_from_slice(prefix.as_bytes());
    key[PREFIX_BYTES] = part as u8;
    key[PREFIX_BYTES + 1..].copy_from_slice(&cell.to_be_bytes());
    Some(key)
}

fn prefixes(word: &str) -> impl Iterator<Item = &str> {
    word.char_indices()
        .skip(1)
        .map(|(at, _)| at)
        .chain([word.len()])
        .filter(|end| *end > 0)
        .take(PREFIX_CHARS)
        .map(|end| &word[..end])
}

fn parts_of<'a>(names: impl Iterator<Item = &'a str>) -> BTreeMap<String, Part> {
    let mut parts: BTreeMap<String, Part> = BTreeMap::new();
    for (at, name) in names.enumerate() {
        let Some(name) = search_key(name) else {
            continue;
        };
        let words = autocomplete_query_tokens(&name);
        for (word_at, word) in words.iter().enumerate() {
            let part = match (at, word_at) {
                (0, 0) => Part::Name,
                (_, 0) => Part::OtherName,
                _ => Part::Inside,
            };
            for prefix in prefixes(word) {
                let part = if word_at + 1 == words.len() && prefix == word {
                    Part::Whole
                } else {
                    part
                };
                let held = parts.entry(prefix.to_string()).or_insert(part);
                *held = part.min(*held);
            }
        }
    }
    parts
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Listed {
    key: Key,
    fame: Reverse<u8>,
    record: RowIndex,
}

impl Spill for Listed {
    fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.key);
        out.push(self.fame.0);
        put_u64(out, self.record);
    }

    fn decode(input: &mut &[u8]) -> Result<Self> {
        let truncated = || Error::Decode("a spilled prefix list entry is truncated");
        let (key, rest) = input
            .split_first_chunk::<KEY_BYTES>()
            .ok_or_else(truncated)?;
        let (fame, rest) = rest.split_first().ok_or_else(truncated)?;
        let (key, fame) = (*key, Reverse(*fame));
        *input = rest;
        Ok(Self {
            key,
            fame,
            record: get_u64(input)?,
        })
    }
}

fn list_under(
    parts: BTreeMap<String, Part>,
    importance: u8,
    record: RowIndex,
    [lon, lat]: [f64; 2],
    out: &mut Vec<Listed>,
) {
    let mut cells = vec![WORLD_CELL];
    for level in 0..=reach::reach_band(importance).min(WORLD - 1) {
        cells_reached(level, lon, lat, |cell| cells.push(cell));
    }
    for (prefix, part) in parts {
        out.extend(cells.iter().filter_map(|cell| {
            Some(Listed {
                key: key(&prefix, part, *cell)?,
                fame: Reverse(importance),
                record,
            })
        }));
    }
}

pub fn add_to(
    sealed: &mut pack::SealedPack,
    scratch: &Arc<Scratch>,
    memory: &Arc<Budget>,
    share_bytes: usize,
) -> Result<()> {
    let section = {
        let pack = pack::Reader::open(sealed.path())?;
        let blocks = pack.records().block_count();
        let round = (rayon::current_num_threads() as u64 * BLOCKS_PER_THREAD).max(1) as usize;
        let rounds = || {
            (0..blocks)
                .step_by(round)
                .map(|first| first..(first + round as u64).min(blocks))
        };
        let mut items = ExternalSorter::new(scratch, "prefix-lists-items", memory, share_bytes);
        for blocks in rounds() {
            let read = blocks
                .into_par_iter()
                .map(|block| block_items(&pack, block))
                .collect::<Result<Vec<_>>>()?;
            for item in read.into_iter().flatten() {
                items.push(item)?;
            }
        }
        let twins = twins(items.finish()?)?;
        let mut listed = ExternalSorter::new(scratch, LABEL, memory, share_bytes);
        for blocks in rounds() {
            let read = blocks
                .into_par_iter()
                .map(|block| block_entries(&pack, &twins, block))
                .collect::<Result<Vec<_>>>()?;
            for entry in read.into_iter().flatten() {
                listed.push(entry)?;
            }
        }
        write(scratch, listed.finish()?)?
    };
    sealed.add_section_files(&[(SECTION, VERSION, section.path().to_path_buf())])
}

type Twins = HashMap<RowIndex, Vec<RowIndex>>;

fn subjects(pack: &pack::Reader, block: u64) -> Result<Vec<(RowIndex, [f64; 2], u8)>> {
    let records = pack.records();
    let mut famed = Vec::new();
    records.block_points(block, |id, layer, lon, lat, _| {
        if reach::is_famed(layer.as_str()) {
            famed.push((id, [dequantize(lon), dequantize(lat)]));
        }
        Ok(())
    })?;
    let mut subjects = Vec::with_capacity(famed.len());
    for (id, point) in famed {
        let importance = records
            .prominence(id)?
            .map_or(0, |prominence| prominence.importance);
        if importance > 0 {
            subjects.push((id, point, importance));
        }
    }
    Ok(subjects)
}

fn block_items(pack: &pack::Reader, block: u64) -> Result<Vec<(u64, u64)>> {
    let mut items = Vec::new();
    for (id, _, _) in subjects(pack, block)? {
        items.extend(
            pack.records()
                .wikidata(id)?
                .map(|item| (u64::from(item), id)),
        );
    }
    Ok(items)
}

fn twins(items: impl Iterator<Item = Result<(u64, u64)>>) -> Result<Twins> {
    let mut twins = Twins::new();
    let mut held: Option<(u64, Vec<RowIndex>)> = None;
    let mut keep = |records: Vec<RowIndex>| {
        if (2..=TWINS).contains(&records.len()) {
            for record in &records {
                let others = records.iter().copied().filter(|other| other != record);
                twins.insert(*record, others.collect());
            }
        }
    };
    for entry in items {
        let (item, record) = entry?;
        match &mut held {
            Some((of, records)) if *of == item => records.push(record),
            _ => {
                if let Some((_, records)) = held.replace((item, vec![record])) {
                    keep(records);
                }
            }
        }
    }
    if let Some((_, records)) = held {
        keep(records);
    }
    Ok(twins)
}

fn record_parts(pack: &pack::Reader, id: RowIndex) -> Result<BTreeMap<String, Part>> {
    let own = pack.records().names(id)?;
    Ok(parts_of(
        own.first()
            .map(String::as_str)
            .into_iter()
            .chain(pack.language_names(id))
            .chain(own.iter().skip(1).map(String::as_str)),
    ))
}

fn block_entries(pack: &pack::Reader, twins: &Twins, block: u64) -> Result<Vec<Listed>> {
    let mut entries = Vec::new();
    for (id, point, importance) in subjects(pack, block)? {
        let mut parts = record_parts(pack, id)?;
        for twin in twins.get(&id).into_iter().flatten() {
            for (prefix, part) in record_parts(pack, *twin)? {
                let held = parts.entry(prefix).or_insert(part);
                *held = part.min(*held);
            }
        }
        list_under(parts, importance, id, point, &mut entries);
    }
    Ok(entries)
}

fn write(
    scratch: &Arc<Scratch>,
    listed: impl Iterator<Item = Result<Listed>>,
) -> Result<ScratchFile> {
    let finished = |writer: BufWriter<ScratchFile>| {
        writer
            .into_inner()
            .map_err(|error| Error::Io(error.into_error()))
    };
    let mut keys = MapBuilder::new(BufWriter::new(ScratchFile::create(
        scratch,
        LABEL,
        "prefix-lists.keys",
    )?))?;
    let mut lists = BufWriter::new(ScratchFile::create(scratch, LABEL, "prefix-lists.lists")?);
    let mut at = 0u64;
    let mut held: Option<(Key, Vec<RowIndex>)> = None;
    let mut bytes = Vec::new();
    let mut flush = |key: Key, records: &[RowIndex]| -> Result<()> {
        keys.insert(key, at)?;
        bytes.clear();
        put_u64(&mut bytes, records.len() as u64);
        for record in records {
            put_u64(&mut bytes, *record);
        }
        lists.write_all(&bytes)?;
        at += bytes.len() as u64;
        Ok(())
    };
    for entry in listed {
        let entry = entry?;
        match &mut held {
            Some((key, records)) if *key == entry.key => {
                if records.len() < LIST_LEN && records.last() != Some(&entry.record) {
                    records.push(entry.record);
                }
            }
            _ => {
                if let Some((key, records)) = held.replace((entry.key, vec![entry.record])) {
                    flush(key, &records)?;
                }
            }
        }
    }
    if let Some((key, records)) = held {
        flush(key, &records)?;
    }
    let keys = finished(keys.into_inner()?)?;
    let lists = finished(lists)?;
    let mut section = BufWriter::new(ScratchFile::create(scratch, LABEL, "prefix-lists.section")?);
    section.write_all(&keys.bytes().to_le_bytes())?;
    io::copy(&mut File::open(keys.path())?, &mut section)?;
    io::copy(&mut File::open(lists.path())?, &mut section)?;
    finished(section)
}

pub struct PrefixLists {
    keys: Map<Bytes>,
    lists: Bytes,
    records: u64,
}

impl std::fmt::Debug for PrefixLists {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PrefixLists")
            .field("keys", &self.keys.len())
            .finish_non_exhaustive()
    }
}

impl PrefixLists {
    pub fn open(container: &Container, records: u64) -> Result<Option<Self>> {
        if !container.sections().contains_key(SECTION) {
            return Ok(None);
        }
        let bytes = container.section(SECTION, VERSION)?;
        let corrupt = |detail: String| Error::Inconsistent(format!("{SECTION} {detail}"));
        let keys_len = read_u64_le(&bytes, 0).ok_or_else(|| {
            corrupt(format!(
                "is {} bytes, too few to hold its size",
                bytes.len()
            ))
        })?;
        let keys_end = usize::try_from(keys_len)
            .ok()
            .and_then(|len| len.checked_add(8))
            .filter(|end| *end <= bytes.len())
            .ok_or_else(|| {
                corrupt(format!(
                    "says its keys take {keys_len} bytes, more than its {} bytes can hold",
                    bytes.len()
                ))
            })?;
        let keys = Map::new(bytes.slice(8..keys_end))
            .map_err(|error| corrupt(format!("has unreadable keys, {error}")))?;
        Ok(Some(Self {
            keys,
            lists: bytes.slice(keys_end..bytes.len()),
            records,
        }))
    }

    pub fn listed(
        &self,
        prefix: &str,
        part: Part,
        focus: Option<[f64; 2]>,
    ) -> Result<Vec<RowIndex>> {
        let mut found = Vec::new();
        let cells = focus
            .into_iter()
            .flat_map(|[lon, lat]| (0..WORLD).map(move |level| cell_at(level, lon, lat)))
            .chain([WORLD_CELL]);
        for cell in cells {
            let Some(at) = key(prefix, part, cell).and_then(|key| self.keys.get(key)) else {
                continue;
            };
            self.read(at, &mut found)?;
        }
        Ok(found)
    }

    fn read(&self, at: u64, found: &mut Vec<RowIndex>) -> Result<()> {
        let corrupt = |detail: String| Error::Inconsistent(format!("{SECTION} {detail}"));
        let mut input = usize::try_from(at)
            .ok()
            .and_then(|at| self.lists.get(at..))
            .ok_or_else(|| {
                corrupt(format!(
                    "keeps a list at byte {at}, past its {} bytes of lists",
                    self.lists.len()
                ))
            })?;
        let count = get_u64(&mut input)?;
        if count > LIST_LEN as u64 {
            return Err(corrupt(format!(
                "keeps a list of {count} records, more than the {LIST_LEN} a list holds"
            )));
        }
        for _ in 0..count {
            let record = get_u64(&mut input)?;
            if record >= self.records {
                return Err(corrupt(format!(
                    "lists record {record}, but the Pack has {} records",
                    self.records
                )));
            }
            if !found.contains(&record) {
                found.push(record);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{container::Writer, test_support::TempDir, util::geo::haversine_m};

    fn listed(importance: u8, record: RowIndex, names: &[&str], point: [f64; 2]) -> Vec<Listed> {
        let mut out = Vec::new();
        let parts = parts_of(names.iter().copied());
        list_under(parts, importance, record, point, &mut out);
        out
    }

    fn open(entries: Vec<Listed>, records: u64) -> PrefixLists {
        let dir = TempDir::new("prefix-lists");
        let scratch = Scratch::create(dir.join("scratch")).expect("scratch");
        let mut sorter = ExternalSorter::new(&scratch, LABEL, &Budget::unlimited(), usize::MAX);
        for entry in entries {
            sorter.push(entry).expect("push");
        }
        let section = write(&scratch, sorter.finish().expect("sorted")).expect("section");
        let path = dir.join("pack");
        let mut pack = Writer::create(&path).expect("pack");
        pack.add_file(SECTION, VERSION, section.path())
            .expect("add");
        pack.finish().expect("finish");
        PrefixLists::open(&Container::open(&path).expect("open"), records)
            .expect("read")
            .expect("section")
    }

    const AMSTERDAM: [f64; 2] = [4.9, 52.37];
    const MAASTRICHT: [f64; 2] = [5.69, 50.85];
    const SYDNEY: [f64; 2] = [151.21, -33.87];

    #[test]
    fn a_word_gives_its_first_four_starts() {
        assert_eq!(
            prefixes("schiphol").collect::<Vec<_>>(),
            ["s", "sc", "sch", "schi"]
        );
        assert_eq!(prefixes("rai").collect::<Vec<_>>(), ["r", "ra", "rai"]);
        assert_eq!(
            prefixes("東京都").collect::<Vec<_>>(),
            ["東", "東京", "東京都"]
        );
        assert_eq!(prefixes("").count(), 0);
    }

    #[test]
    fn a_record_is_listed_once_per_start_by_its_best_part() {
        let parts = parts_of(["Den Haag", "The Hague", "'s-Gravenhage", "DH"].into_iter());
        assert_eq!(parts["d"], Part::Name);
        assert_eq!(parts["den"], Part::Name);
        assert_eq!(parts["ha"], Part::Inside);
        assert_eq!(parts["haag"], Part::Whole, "the last word of a name");
        assert_eq!(parts["the"], Part::OtherName);
        assert_eq!(parts["s"], Part::OtherName);
        assert_eq!(parts["grav"], Part::Inside);
        assert_eq!(parts["dh"], Part::Whole, "a whole name");
        assert!(!parts.contains_key("hague"), "five characters");
    }

    #[test]
    fn every_caller_inside_a_reach_stands_in_a_cell_it_lists() {
        let centres = [
            AMSTERDAM,
            SYDNEY,
            [179.9, 0.0],
            [-179.9, 64.0],
            [10.0, 89.5],
            [-70.0, -89.9],
            [0.0, 0.0],
        ];
        for (level, reach) in REACH_BANDS_M.into_iter().enumerate() {
            for [lon, lat] in centres {
                let mut cells = Vec::new();
                cells_reached(level, lon, lat, |cell| cells.push(cell));
                for step in 0..2_000 {
                    let caller_lon = -180.0 + 360.0 * f64::from(step % 97) / 97.0;
                    let caller_lat = -90.0 + 180.0 * f64::from(step % 89) / 89.0;
                    let near_lon = lon + (f64::from(step % 41) - 20.0) * reach / 2.0e6;
                    let near_lat =
                        (lat + (f64::from(step % 37) - 18.0) * reach / 2.0e6).clamp(-90.0, 90.0);
                    for [caller_lon, caller_lat] in [[caller_lon, caller_lat], [near_lon, near_lat]]
                    {
                        if haversine_m(lon, lat, caller_lon, caller_lat) <= reach {
                            assert!(
                                cells.contains(&cell_at(level, caller_lon, caller_lat)),
                                "level {level}, {lon} {lat} from {caller_lon} {caller_lat}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn a_reach_touches_few_cells_away_from_the_poles() {
        for level in 0..WORLD - 1 {
            let mut cells = 0;
            cells_reached(level, AMSTERDAM[0], AMSTERDAM[1], |_| cells += 1);
            assert!(
                (1..=6).contains(&cells),
                "level {level} lists {cells} cells"
            );
        }
        assert!(rows(0) < 1 << ROW_BITS);
        assert!(columns(0, rows(0) / 2) < 1 << COLUMN_BITS);
    }

    #[test]
    fn a_list_holds_the_best_known_records_in_reach_of_the_caller() {
        let mut entries = listed(60, 1, &["Schiedam"], [4.4, 51.92]);
        entries.extend(listed(70, 2, &["Scheveningen"], [4.28, 52.11]));
        entries.extend(listed(70, 3, &["Schiphol"], [4.76, 52.31]));
        entries.extend(listed(40, 4, &["Schofields"], [150.87, -33.7]));
        entries.extend(listed(160, 5, &["Sydney", "Schidnei"], SYDNEY));
        entries.extend(listed(120, 6, &["Luchthaven Schiphol"], [4.76, 52.3]));
        entries.extend(listed(90, 7, &["Scheepvaartmuseum", "Sch"], AMSTERDAM));
        let lists = open(entries, 8);

        let from = |part, focus| lists.listed("sch", part, focus).expect("listed");
        assert_eq!(from(Part::Name, Some(AMSTERDAM)), [2, 3, 1, 4]);
        assert_eq!(
            from(Part::Name, Some(SYDNEY)),
            [4, 2, 3, 1],
            "the near one first"
        );
        assert_eq!(from(Part::Name, None), [2, 3, 1, 4], "the world's list");
        assert_eq!(from(Part::OtherName, Some(AMSTERDAM)), [5]);
        assert_eq!(from(Part::Inside, Some(MAASTRICHT)), [6]);
        assert_eq!(from(Part::Inside, Some(SYDNEY)), [6], "by the world's list");
        assert_eq!(from(Part::Whole, Some(AMSTERDAM)), [7]);
        assert!(lists.listed("schip", Part::Name, None).unwrap().is_empty());
        assert!(lists.listed("x", Part::Name, None).unwrap().is_empty());
        assert_eq!(
            lists.listed("s", Part::Name, Some(SYDNEY)).unwrap(),
            [5, 4, 7, 2, 3, 1]
        );
    }

    #[test]
    fn records_of_one_item_are_twins_unless_the_item_is_on_too_many() {
        let many = (10..19).map(|record| Ok((7, record)));
        let items = [(3, 1), (3, 4), (5, 2), (6, 8), (6, 9), (6, 11)]
            .into_iter()
            .map(Ok)
            .chain(many);
        let twins = twins(items).expect("twins");
        assert_eq!(twins[&1], [4]);
        assert_eq!(twins[&4], [1]);
        assert_eq!(twins[&9], [8, 11]);
        assert_eq!(twins.len(), 5, "alone or one of nine, a record has no twin");
    }

    #[test]
    fn a_list_keeps_its_best_known_thirty_two_ties_by_record() {
        let mut entries = Vec::new();
        for record in (0..40).rev() {
            let importance = if record < 5 { 50 } else { 60 };
            entries.extend(listed(importance, record, &["Kerk"], AMSTERDAM));
        }
        let lists = open(entries, 40);
        let kept = lists.listed("k", Part::Name, Some(AMSTERDAM)).unwrap();
        assert_eq!(kept, (5..37).collect::<Vec<_>>());
    }

    #[test]
    fn a_damaged_section_is_refused_with_what_is_wrong() {
        let read = |bytes: &[u8], records: u64| {
            let dir = TempDir::new("prefix-lists-damaged");
            let path = dir.join("pack");
            let mut pack = Writer::create(&path).expect("pack");
            pack.add(SECTION, VERSION, bytes).expect("add");
            pack.finish().expect("finish");
            PrefixLists::open(&Container::open(&path).expect("open"), records)
        };
        let refusal = |bytes: &[u8]| read(bytes, 9).expect_err("refused").to_string();
        assert_eq!(
            refusal(&[1, 2]),
            "Pack is inconsistent: places/prefix_lists is 2 bytes, too few to hold its size"
        );
        assert_eq!(
            refusal(&[9, 0, 0, 0, 0, 0, 0, 0, 1]),
            "Pack is inconsistent: places/prefix_lists says its keys take 9 bytes, more than \
             its 9 bytes can hold"
        );
        assert!(
            refusal(&[1, 0, 0, 0, 0, 0, 0, 0, 1])
                .starts_with("Pack is inconsistent: places/prefix_lists has unreadable keys, ")
        );

        let dir = TempDir::new("prefix-lists-records");
        let scratch = Scratch::create(dir.join("scratch")).expect("scratch");
        let mut entries = listed(60, 9, &["Kerk"], AMSTERDAM);
        entries.sort_unstable();
        let section = write(&scratch, entries.into_iter().map(Ok)).expect("section");
        let bytes = std::fs::read(section.path()).expect("bytes");
        let past = read(&bytes, 9).expect("opens").expect("section");
        assert_eq!(
            past.listed("k", Part::Name, None).unwrap_err().to_string(),
            "Pack is inconsistent: places/prefix_lists lists record 9, but the Pack has 9 records"
        );
        let keys_end = 8 + usize::try_from(read_u64_le(&bytes, 0).expect("size")).expect("fits");
        let cut = read(&bytes[..=keys_end], 10).expect("opens");
        assert!(cut.expect("section").listed("k", Part::Name, None).is_err());
    }
}
