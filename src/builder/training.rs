use std::{
    cell::RefCell,
    collections::BTreeMap,
    path::Path,
    rc::Rc,
    sync::{Arc, OnceLock},
    time::Instant,
};

use crate::error::{Error, Result};
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use unicode_script::{Script, UnicodeScript};

use crate::country::CountryCode;
use crate::parse::lattice::{
    LatticeTagger, Suppression, Tokens,
    dictionary::{Dictionaries, Field, admin_aliases, is_admin_type, level},
    dictionary_key, glued_parts, is_numeral, is_unspaced,
    training::{Model, TrainingLattice, has_field_break, in_numerals, street_forms},
    weights::Weights,
};
use crate::util::random::SplitMix64;
use crate::{
    address_template::{self, Piece},
    builder::plan::BASE_UNTRACKED_BYTES,
    extsort::{IndexedSpool, IndexedSpoolFile, Scratch, Spill, Spool, SpoolFile},
    memory::{MemoryBudget, Reservation, Spillable},
    pack::{
        Reader, RowIndex,
        lookup_tables::{CancelCheck, SectionBuild},
    },
    parse::types::Label,
    record::{AddressComponents, Layer, PlaceLayer, Record, context::AdminContextTuple},
    records,
    resources::Resources,
    util::{
        codec::{
            Delta, get_bytes, get_delta, get_string, get_u8, get_u64, put_bytes, put_delta,
            put_str, put_u64,
        },
        fold::search_key,
        ordered::map_in_order,
    },
};

mod readings;
mod typed;

pub(crate) use readings::Readings;
pub(crate) use typed::Corpus as TypedQueriesCorpus;
pub use typed::{
    Credit, SECTION as TYPED_QUERIES_SECTION, SECTION_VERSION as TYPED_QUERIES_VERSION,
    TypedQueries,
};

pub const ROWS_PER_COUNTRY: usize = 85_000;
pub const EPOCHS: usize = 1;
const SEED: u64 = 1;
const MIN_TRAIN_ROWS: usize = 1_000;
const TRAIN_SHARDS: usize = 4;
const HELD_OUT_SHARE: f64 = 0.05;
const OVERSAMPLE: f64 = 1.25;
const SHUFFLE_WINDOW: usize = 1 << 16;
const READ_AHEAD_BATCH: usize = 8;
const LATTICE_BATCH: usize = 1 << 10;
const LATTICE_TASK: usize = 1 << 6;
const LATTICE_HEADROOM_PERCENT: usize = 20;
const MAX_LATTICE_HEADROOM_BYTES: u64 = 8 << 30;
const EVALUATE_BATCH: usize = 1 << 12;

const SHARES: [(Draw, f64); 11] = [
    (Draw::Layer(Layer::Address), 0.40),
    (Draw::BlockAddress, BLOCK_ADDRESS_SHARE),
    (Draw::Layer(Layer::Poi), 0.15),
    (Draw::Layer(Layer::Street), 0.10),
    (Draw::Layer(Layer::Country), 0.002),
    (Draw::Layer(Layer::Region), 0.01),
    (Draw::Layer(Layer::District), 0.01),
    (Draw::Layer(Layer::Locality), 0.03),
    (Draw::Layer(Layer::Place), 0.02),
    (Draw::Layer(Layer::Neighbourhood), 0.01),
    (Draw::Layer(Layer::Postcode), 0.04),
];

fn quota(draw: Draw) -> Option<usize> {
    SHARES
        .iter()
        .find(|(kind, _)| *kind == draw)
        .map(|(_, share)| ((ROWS_PER_COUNTRY as f64 * share).ceil() as usize).max(1))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Report {
    pub rows_per_country: usize,
    pub rows_by_country: BTreeMap<String, usize>,
    pub rendered_rows: usize,
    pub house_number_rows: usize,
    pub block_address_rows: usize,
    pub held_out_rows: usize,
    pub sample_bytes: u64,
    pub shards: usize,
    pub epochs: usize,
    pub countries: Vec<String>,
    pub trained: bool,
    pub accuracy: Accuracy,
    pub seconds: f64,
    pub render_seconds: f64,
    pub lattice_seconds: f64,
    pub learn_seconds: f64,
    pub lattice_memory_bytes: u64,
    pub lattice_file_bytes: u64,
    pub lattice_file_shards: usize,
    pub pack_prefaulted: bool,
    #[serde(default)]
    pub typed_queries: TypedQueries,
    #[serde(default)]
    pub hard_rows: usize,
    #[serde(default)]
    pub golden_queries: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Accuracy {
    pub tokens: f64,
    pub rows: f64,
    pub by_label: BTreeMap<String, f64>,
}

#[derive(Debug)]
pub struct Sampler {
    reservoirs: BTreeMap<(Option<RowIndex>, Draw), Reservoir>,
    random: SplitMix64,
}

#[derive(Debug, Default)]
struct Reservoir {
    seen: u64,
    ids: Vec<RowIndex>,
}

impl Default for Sampler {
    fn default() -> Self {
        Self {
            reservoirs: BTreeMap::new(),
            random: SplitMix64(SEED),
        }
    }
}

impl Sampler {
    pub fn offer(&mut self, id: RowIndex, country: Option<RowIndex>, record: &Record) {
        if matches!(record, Record::Poi(poi) if poi.source.gers().is_some()) {
            return;
        }
        self.add(country, Draw::Layer(record.layer()), id);
        if is_block_address(record) {
            self.add(country, Draw::BlockAddress, id);
        }
    }

    fn add(&mut self, country: Option<RowIndex>, draw: Draw, id: RowIndex) {
        let Some(quota) = quota(draw) else {
            return;
        };
        let capacity = (quota as f64 * OVERSAMPLE).ceil() as usize;
        let reservoir = self.reservoirs.entry((country, draw)).or_default();
        reservoir.seen += 1;
        if reservoir.ids.len() < capacity {
            reservoir.ids.push(id);
        } else {
            let at = self.random.below(reservoir.seen as usize);
            if at < capacity {
                reservoir.ids[at] = id;
            }
        }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        put_u64(&mut out, self.random.0);
        put_u64(&mut out, self.reservoirs.len() as u64);
        for ((country, draw), reservoir) in &self.reservoirs {
            put_u64(&mut out, country.map_or(0, |country| country + 1));
            match draw {
                Draw::Layer(layer) => put_str(&mut out, layer.as_str()),
                Draw::BlockAddress => put_str(&mut out, ""),
            }
            put_u64(&mut out, reservoir.seen);
            put_u64(&mut out, reservoir.ids.len() as u64);
            for id in &reservoir.ids {
                put_u64(&mut out, *id);
            }
        }
        out
    }

    pub fn from_bytes(mut input: &[u8]) -> Result<Self> {
        let input = &mut input;
        let random = SplitMix64(get_u64(input)?);
        let mut reservoirs = BTreeMap::new();
        for _ in 0..get_u64(input)? {
            let country = get_u64(input)?.checked_sub(1);
            let draw = match get_string(input)?.as_str() {
                "" => Draw::BlockAddress,
                layer => Draw::Layer(
                    Layer::parse(layer).ok_or(Error::Decode("unknown layer in a saved sample"))?,
                ),
            };
            let seen = get_u64(input)?;
            let ids = (0..get_u64(input)?)
                .map(|_| get_u64(input))
                .collect::<Result<Vec<_>>>()?;
            reservoirs.insert((country, draw), Reservoir { seen, ids });
        }
        if !input.is_empty() {
            return Err(Error::Decode("a saved sample has trailing bytes"));
        }
        Ok(Self { reservoirs, random })
    }

    pub fn resident_bytes(&self) -> usize {
        self.reservoirs
            .values()
            .map(|reservoir| {
                std::mem::size_of::<((Option<RowIndex>, Draw), Reservoir)>()
                    + reservoir.ids.capacity() * std::mem::size_of::<RowIndex>()
            })
            .sum()
    }

    fn candidates(self, random: &mut SplitMix64) -> BTreeMap<Option<RowIndex>, Vec<Candidate>> {
        let mut countries = BTreeMap::<Option<RowIndex>, Vec<Candidate>>::new();
        for ((country, draw), reservoir) in self.reservoirs {
            let mut ids = reservoir.ids;
            random.shuffle(&mut ids);
            let quota = quota(draw).expect("only sampled kinds have reservoirs");
            ids.truncate((quota as f64 * OVERSAMPLE).ceil() as usize);
            countries.entry(country).or_default().extend(
                ids.into_iter()
                    .enumerate()
                    .map(|(rank, id)| Candidate { id, draw, rank }),
            );
        }
        for candidates in countries.values_mut() {
            candidates.sort_unstable_by_key(|candidate| {
                (candidate.id, candidate.draw != Draw::BlockAddress)
            });
            candidates.dedup_by_key(|candidate| candidate.id);
        }
        countries
    }
}

#[derive(Debug, Clone, Copy)]
struct Candidate {
    id: RowIndex,
    draw: Draw,
    rank: usize,
}

fn read_candidates(
    records: &records::Reader,
    candidates: Vec<Candidate>,
    mut render: impl FnMut(Candidate, &Record) -> Result<()>,
) -> Result<()> {
    std::thread::scope(|scope| {
        let (send, receive) = std::sync::mpsc::sync_channel(0);
        let reader = scope.spawn(move || {
            let mut candidates = candidates.into_iter();
            loop {
                let next = candidates.by_ref().take(READ_AHEAD_BATCH);
                let mut batch = Vec::with_capacity(next.len());
                let mut failed = false;
                for candidate in next {
                    let record = records.record(candidate.id);
                    failed = record.is_err();
                    batch.push(record.map(|record| (candidate, record)));
                    if failed {
                        break;
                    }
                }
                if batch.is_empty() || send.send(batch).is_err() || failed {
                    break;
                }
            }
        });
        let rendered = receive.into_iter().flatten().try_for_each(|record| {
            let (candidate, record) = record?;
            render(candidate, &record)
        });
        let read = reader.join();
        rendered?;
        read.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        Ok(())
    })
}

pub fn train(
    pack: &Path,
    sample: Sampler,
    scratch: &Arc<Scratch>,
    memory: &Arc<MemoryBudget>,
    sort_budget_bytes: usize,
) -> Result<(Option<Weights>, Report)> {
    let root = crate::pack::generation_root(pack)
        .or_else(|| pack.parent())
        .unwrap_or_else(|| Path::new("."));
    let typed_queries = TypedQueriesCorpus::fetch(root)?;
    train_with(
        pack,
        sample,
        &typed_queries,
        &Readings::checked_in()?,
        &SectionBuild {
            scratch,
            memory,
            sorter_bytes: sort_budget_bytes,
            check_cancelled: &|| scratch.check_cancelled(),
        },
    )
}

pub(crate) fn train_with(
    pack: &Path,
    sample: Sampler,
    typed_queries: &TypedQueriesCorpus,
    readings: &Readings,
    section_build: &SectionBuild<'_>,
) -> Result<(Option<Weights>, Report)> {
    let SectionBuild {
        scratch, memory, ..
    } = *section_build;
    let started = Instant::now();
    let mut report = Report {
        rows_per_country: ROWS_PER_COUNTRY,
        sample_bytes: sample.resident_bytes() as u64,
        epochs: EPOCHS,
        ..Report::default()
    };
    let pack = Reader::open(pack)?;
    let dictionaries = pack.container();
    report.pack_prefaulted =
        dictionaries.prefault_sections("parse/", Resources::probe().available_memory_bytes) > 0;
    let mut tagger = LatticeTagger::new(Dictionaries::open(dictionaries)?, Weights::zero());
    let mut random = SplitMix64(SEED);

    let mut shuffled = section_build.sorter::<Shuffled>("parse-rows");
    let mut renderer = Renderer::new(&pack, &tagger);
    let candidates = sample.candidates(&mut random);
    let in_countries = candidates.keys().any(Option::is_some);
    let mut drawn_rows = 0;
    let mut countries = typed::Countries::default();
    let mut read_in = BTreeMap::<Option<CountryCode>, usize>::new();
    for (country, candidates) in candidates {
        section_build.check_cancelled()?;
        if country.is_none() && in_countries {
            continue;
        }
        let mut drawn = BTreeMap::<Draw, Vec<(usize, Row)>>::new();
        read_candidates(pack.records(), candidates, |candidate, record| {
            if let Some(mut row) = renderer.row(candidate.id, record, &mut random)? {
                row.block_address = is_block_address(record);
                drawn
                    .entry(candidate.draw)
                    .or_default()
                    .push((candidate.rank, row));
            }
            Ok(())
        })?;
        renderer.names.clear();
        let mut rows = 0;
        for (draw, mut drawn) in drawn {
            drawn.sort_unstable_by_key(|(rank, _)| *rank);
            let quota = quota(draw).expect("only kinds with a quota are drawn");
            for (_, row) in drawn.into_iter().take(quota) {
                *read_in.entry(row.country).or_default() += 1;
                shuffled.push(Shuffled {
                    key: random.next(),
                    seq: drawn_rows,
                    row,
                })?;
                drawn_rows += 1;
                rows += 1;
            }
        }
        let name = match country {
            Some(id) => {
                countries.codes.extend(pack.country_code(id));
                let name = pack.records().names(id)?.into_iter().next();
                countries.names.extend(name.clone());
                name.unwrap_or_else(|| format!("record {id}"))
            }
            None => "none".to_string(),
        };
        *report.rows_by_country.entry(name).or_default() += rows;
    }
    drop(renderer);
    if !in_countries {
        countries
            .codes
            .extend(typed::stated_countries(&read_in, read_in.values().sum()));
    }
    let typed_start = drawn_rows;
    report.typed_queries = typed::rows(typed_queries, &countries, |row| {
        shuffled.push(Shuffled {
            key: random.next(),
            seq: drawn_rows,
            row,
        })?;
        drawn_rows += 1;
        Ok(())
    })?;
    let hard_start = drawn_rows;
    report.hard_rows = readings.hard_rows(&tagger, &countries.codes, drawn_rows, |row| {
        shuffled.push(Shuffled {
            key: random.next(),
            seq: drawn_rows,
            row,
        })?;
        drawn_rows += 1;
        Ok(())
    })?;

    let shards = TRAIN_SHARDS;
    report.shards = shards;
    let mut held_out = Spool::<Row>::create(scratch, "parse-held-out")?;
    let mut parts = (0..shards)
        .map(|_| Spool::<Row>::create(scratch, "parse-train"))
        .collect::<Result<Vec<_>>>()?;
    let mut train_rows = 0;
    for item in shuffled.finish()? {
        let Shuffled { row, seq, .. } = item?;
        report.rendered_rows += usize::from(seq < hard_start);
        report.house_number_rows += usize::from(row.gold.contains(&Label::HouseNumber));
        report.block_address_rows += usize::from(row.block_address);
        let sampled = random.chance(HELD_OUT_SHARE);
        let reserve = if seq >= hard_start {
            false
        } else if seq >= typed_start {
            let mut key = xxhash_rust::xxh3::Xxh3::new();
            for word in &row.tokens.words {
                key.update(word.as_bytes());
                key.update(&[0]);
            }
            key.digest() % 1000 < (HELD_OUT_SHARE * 1000.0) as u64
        } else {
            sampled
        };
        if reserve {
            held_out.write(&row)?;
        } else {
            parts[train_rows % shards].write(&row)?;
            train_rows += 1;
        }
    }
    let held_out = held_out.finish()?;
    let parts = parts
        .into_iter()
        .map(Spool::finish)
        .collect::<Result<Vec<_>>>()?;
    report.held_out_rows = held_out.len() as usize;
    report.render_seconds = started.elapsed().as_secs_f64();
    if report.rendered_rows < MIN_TRAIN_ROWS {
        report.seconds = started.elapsed().as_secs_f64();
        return Ok((None, report));
    }

    let at = Instant::now();
    let budget_above_reserve = memory
        .limit()
        .saturating_sub(usize::try_from(BASE_UNTRACKED_BYTES).unwrap_or(usize::MAX));
    let headroom = (budget_above_reserve / 100 * LATTICE_HEADROOM_PERCENT)
        .min(usize::try_from(MAX_LATTICE_HEADROOM_BYTES).unwrap_or(usize::MAX));
    let lattice_limit = memory.limit() - headroom;
    let mut caches = parts
        .iter()
        .map(|part| {
            Ok(LatticeCache::new(
                scratch,
                memory,
                lattice_limit,
                usize::try_from(part.len())?,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    for (part, cache) in parts.iter().zip(&mut caches) {
        let mut rows = part.reader()?;
        let tasks = std::iter::from_fn(|| {
            let rows = rows.by_ref().take(LATTICE_TASK);
            let task = rows.collect::<Result<Vec<_>>>();
            (!task.as_ref().is_ok_and(Vec::is_empty)).then_some(task)
        });
        map_in_order(
            tasks,
            |task| {
                section_build.check_cancelled()?;
                let built = task?.into_iter().map(|row| Learned {
                    lattice: TrainingLattice::for_training(&tagger, &row.tokens, &row.suppression),
                    gold: row.gold,
                    free: row.free,
                    country: row.country,
                });
                Ok(built.collect::<Vec<_>>())
            },
            |built| built.into_iter().try_for_each(|row| cache.push(row)),
        )?;
    }
    drop(parts);
    let caches = caches
        .into_iter()
        .map(LatticeCache::finish)
        .collect::<Result<Vec<_>>>()?;
    report.lattice_seconds = at.elapsed().as_secs_f64();
    for cache in &caches {
        match cache {
            Lattices::Memory(_, reservation) => {
                report.lattice_memory_bytes += reservation.bytes() as u64;
            }
            Lattices::File(file) => {
                report.lattice_file_bytes += file.bytes();
                report.lattice_file_shards += 1;
            }
        }
    }

    let results = caches
        .par_iter()
        .enumerate()
        .map(|(shard, cache)| cache.learn(shard, section_build.check_cancelled))
        .collect::<Result<Vec<_>>>()?;
    drop(caches);
    report.learn_seconds = results.iter().map(|(_, seconds)| seconds).sum::<f64>() / shards as f64;
    let weights = Weights::mean(results.iter().map(|(weights, _)| weights));
    report.accuracy = evaluate_file(&tagger, &weights, &held_out)?;
    report.countries = weights.countries().map(|code| code.to_string()).collect();
    tagger.set_weights(weights);
    report.golden_queries = readings.check_golden(&tagger, &countries.codes)?;
    report.trained = true;
    report.seconds = started.elapsed().as_secs_f64();
    Ok((Some(tagger.into_weights()), report))
}

fn shuffled_order(len: usize, random: &mut SplitMix64) -> Vec<u32> {
    let mut order = Vec::with_capacity(len);
    let mut window = Vec::with_capacity(SHUFFLE_WINDOW.min(len));
    for index in 0..len as u32 {
        if window.len() < SHUFFLE_WINDOW {
            window.push(index);
            continue;
        }
        let at = random.below(window.len());
        order.push(std::mem::replace(&mut window[at], index));
    }
    random.shuffle(&mut window);
    order.extend(window);
    order
}

#[derive(Debug, Clone, PartialEq)]
struct Learned {
    gold: Vec<Label>,
    free: Vec<u8>,
    country: Option<CountryCode>,
    lattice: TrainingLattice,
}

fn put_labels(out: &mut Vec<u8>, labels: &[Label]) {
    put_u64(out, labels.len() as u64);
    out.extend(labels.iter().map(|label| *label as u8));
}

fn get_labels(input: &mut &[u8], what: &str) -> Result<Vec<Label>> {
    (0..get_u64(input)?)
        .map(|_| {
            Label::ALL
                .get(usize::from(get_u8(input)?))
                .copied()
                .ok_or_else(|| Error::BadFixtureRow(format!("invalid label in a training {what}")))
        })
        .collect()
}

fn put_country(out: &mut Vec<u8>, country: Option<CountryCode>) {
    put_u64(
        out,
        country.map_or(0, |country| u64::from(country.to_u16()) + 1),
    );
}

fn get_country(input: &mut &[u8]) -> Result<Option<CountryCode>> {
    Ok(get_u64(input)?
        .checked_sub(1)
        .and_then(|code| u16::try_from(code).ok())
        .and_then(CountryCode::from_u16))
}

impl Spill for Learned {
    fn encode(&self, out: &mut Vec<u8>) {
        put_labels(out, &self.gold);
        put_bytes(out, &self.free);
        put_country(out, self.country);
        self.lattice.encode(out);
    }

    fn decode(input: &mut &[u8]) -> Result<Self> {
        let gold = get_labels(input, "lattice")?;
        let free = get_bytes(input)?.to_vec();
        let country = get_country(input)?;
        Ok(Self {
            gold,
            free,
            country,
            lattice: TrainingLattice::decode(input)?,
        })
    }

    fn resident_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.gold.capacity() * std::mem::size_of::<Label>()
            + self.free.capacity()
            + self.lattice.resident_bytes()
            - std::mem::size_of::<TrainingLattice>()
    }
}

struct LatticeCache<'a> {
    scratch: Arc<Scratch>,
    budget: &'a MemoryBudget,
    limit: usize,
    row_count: usize,
    reservation: Spillable,
    rows: Vec<Learned>,
    file: Option<IndexedSpool<Learned>>,
}

enum Lattices {
    Memory(Vec<Learned>, Reservation),
    File(Box<IndexedSpoolFile<Learned>>),
}

impl<'a> LatticeCache<'a> {
    fn new(
        scratch: &Arc<Scratch>,
        budget: &'a Arc<MemoryBudget>,
        limit: usize,
        row_count: usize,
    ) -> Self {
        Self {
            scratch: Arc::clone(scratch),
            budget,
            limit,
            row_count,
            reservation: Spillable::new(budget),
            rows: Vec::new(),
            file: None,
        }
    }

    fn push(&mut self, row: Learned) -> Result<()> {
        if let Some(file) = &mut self.file {
            return file.write(&row);
        }
        let slot_bytes = std::mem::size_of::<Learned>();
        let slots = if self.rows.capacity() == 0 {
            self.row_count
        } else {
            0
        };
        let needed =
            (row.resident_bytes() - slot_bytes).saturating_add(slots.saturating_mul(slot_bytes));
        let total_room = self.limit.saturating_sub(self.budget.used());
        let shard_room = self
            .reservation
            .share(usize::MAX)
            .saturating_sub(self.reservation.bytes());
        let reservation = self.reservation.reservation();
        if (slots != 0 || self.rows.len() < self.rows.capacity())
            && needed <= total_room.min(shard_room)
            && reservation.try_grow(needed)
        {
            if self.rows.try_reserve_exact(slots).is_ok() {
                self.rows.push(row);
                return Ok(());
            }
            reservation.shrink(needed);
        }
        let mut file = IndexedSpool::create(&self.scratch, "parse-lattices")?;
        for held in self.rows.drain(..) {
            file.write(&held)?;
        }
        file.write(&row)?;
        self.rows = Vec::new();
        self.reservation.reservation().release_all();
        self.file = Some(file);
        Ok(())
    }

    fn finish(self) -> Result<Lattices> {
        Ok(match self.file {
            Some(file) => Lattices::File(Box::new(file.finish()?)),
            None => Lattices::Memory(self.rows, self.reservation.into_reservation()),
        })
    }
}

impl Lattices {
    fn len(&self) -> usize {
        match self {
            Self::Memory(rows, _) => rows.len(),
            Self::File(file) => file.len(),
        }
    }

    fn visit(&self, index: usize, visit: impl FnOnce(&Learned)) -> Result<()> {
        match self {
            Self::Memory(rows, _) => visit(&rows[index]),
            Self::File(file) => visit(&file.get(index)?),
        }
        Ok(())
    }

    fn learn(&self, shard: usize, check_cancelled: CancelCheck<'_>) -> Result<(Weights, f64)> {
        let mut order = SplitMix64(SEED ^ shard as u64);
        let mut model = Model::from_weights(Weights::zero());
        let at = Instant::now();
        for (seen, index) in shuffled_order(self.len(), &mut order)
            .into_iter()
            .enumerate()
        {
            if seen % LATTICE_BATCH == 0 {
                check_cancelled()?;
            }
            self.visit(index as usize, |row| {
                model.learn(&row.lattice, &row.gold, &row.free, row.country);
            })?;
        }
        Ok((model.averaged(), at.elapsed().as_secs_f64()))
    }
}

#[derive(Debug)]
struct Shuffled {
    key: u64,
    seq: u64,
    row: Row,
}

impl PartialEq for Shuffled {
    fn eq(&self, other: &Self) -> bool {
        (self.key, self.seq) == (other.key, other.seq)
    }
}

impl Eq for Shuffled {}

impl PartialOrd for Shuffled {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Shuffled {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.key, self.seq).cmp(&(other.key, other.seq))
    }
}

impl Spill for Shuffled {
    fn encode(&self, out: &mut Vec<u8>) {
        put_u64(out, self.key);
        put_u64(out, self.seq);
        self.row.encode(out);
    }

    fn decode(input: &mut &[u8]) -> Result<Self> {
        Ok(Self {
            key: get_u64(input)?,
            seq: get_u64(input)?,
            row: Row::decode(input)?,
        })
    }

    fn encode_after(&self, delta: &mut Delta, out: &mut Vec<u8>) {
        put_delta(out, delta, self.key as i64);
        put_u64(out, self.seq);
        self.row.encode(out);
    }

    fn decode_after(delta: &mut Delta, input: &mut &[u8]) -> Result<Self> {
        Ok(Self {
            key: get_delta(input, delta)? as u64,
            seq: get_u64(input)?,
            row: Row::decode(input)?,
        })
    }

    fn resident_bytes(&self) -> usize {
        2 * std::mem::size_of::<u64>() + self.row.resident_bytes()
    }
}

#[derive(Debug, Clone)]
pub(super) struct Row {
    pub tokens: Tokens,
    pub gold: Vec<Label>,
    pub free: Vec<u8>,
    pub country: Option<CountryCode>,
    pub suppression: Suppression,
    pub block_address: bool,
}

const HIDDEN_FIELDS: [Field; 2] = [Field::Street, Field::Poi];

impl Spill for Row {
    fn encode(&self, out: &mut Vec<u8>) {
        put_u64(out, self.tokens.words.len() as u64);
        for ((word, break_before), joiner) in self
            .tokens
            .words
            .iter()
            .zip(&self.tokens.breaks)
            .zip(&self.tokens.joiners)
        {
            put_str(out, word);
            out.push(u8::from(*break_before));
            put_u64(out, joiner.map_or(0, u64::from));
        }
        put_labels(out, &self.gold);
        put_u64(out, self.suppression.hidden().len() as u64);
        for (field, start, end) in self.suppression.hidden() {
            let field = HIDDEN_FIELDS
                .iter()
                .position(|hidden| hidden == field)
                .expect("training rows hide street and venue hits only");
            out.push(field as u8);
            put_u64(out, *start as u64);
            put_u64(out, *end as u64);
        }
        out.push(u8::from(self.block_address));
        put_bytes(out, &self.free);
        out.push(u8::from(self.suppression.is_address_line()));
        put_country(out, self.country);
    }

    fn decode(input: &mut &[u8]) -> Result<Self> {
        let mut tokens = Tokens::default();
        for _ in 0..get_u64(input)? {
            let word = get_string(input)?;
            let break_before = get_u8(input)? != 0;
            let joiner = match get_u64(input)? {
                0 => None,
                code => Some(
                    u32::try_from(code)
                        .ok()
                        .and_then(char::from_u32)
                        .ok_or_else(|| {
                            Error::BadFixtureRow("invalid joiner in a training row".into())
                        })?,
                ),
            };
            tokens.words.push(word);
            tokens.breaks.push(break_before);
            tokens.joiners.push(joiner);
        }
        let gold = get_labels(input, "row")?;
        let mut suppression = Suppression::default();
        for _ in 0..get_u64(input)? {
            let Some(field) = HIDDEN_FIELDS.get(usize::from(get_u8(input)?)) else {
                return Err(Error::BadFixtureRow(
                    "invalid hidden field in a training row".into(),
                ));
            };
            let start = get_u64(input)? as usize;
            let end = get_u64(input)? as usize;
            suppression.hide(*field, start, end);
        }
        let block_address = get_u8(input)? != 0;
        let free = get_bytes(input)?.to_vec();
        if get_u8(input)? != 0 {
            suppression.set_address_line();
        }
        let country = get_country(input)?;
        Ok(Self {
            tokens,
            gold,
            free,
            country,
            suppression,
            block_address,
        })
    }

    fn resident_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self
                .tokens
                .words
                .iter()
                .map(|word| word.capacity() + std::mem::size_of::<String>())
                .sum::<usize>()
            + self.tokens.breaks.capacity()
            + self.tokens.joiners.capacity() * std::mem::size_of::<Option<char>>()
            + self.gold.capacity()
            + self.suppression.resident_bytes()
    }
}

fn evaluate_file(
    tagger: &LatticeTagger,
    weights: &Weights,
    rows: &SpoolFile<Row>,
) -> Result<Accuracy> {
    let mut tally = Tally::default();
    let mut reader = rows.reader()?;
    loop {
        let batch = reader
            .by_ref()
            .take(EVALUATE_BATCH)
            .collect::<Result<Vec<_>>>()?;
        if batch.is_empty() {
            break;
        }
        tally.add(tagger, weights, &batch);
    }
    Ok(tally.accuracy())
}

#[derive(Debug, Default)]
struct Tally {
    rows: usize,
    whole: usize,
    tokens: usize,
    right: usize,
    by_label: BTreeMap<Label, (usize, usize)>,
}

impl Tally {
    fn add(&mut self, tagger: &LatticeTagger, weights: &Weights, rows: &[Row]) {
        let results = rows
            .par_iter()
            .map(|row| {
                let shown = if row.suppression.is_address_line() {
                    Suppression::address_line()
                } else {
                    Suppression::default()
                };
                TrainingLattice::for_training(tagger, &row.tokens, &shown).best_labels(weights)
            })
            .collect::<Vec<_>>();
        for (row, labels) in rows.iter().zip(&results) {
            self.rows += 1;
            let mut whole = labels.len() == row.gold.len();
            for (index, gold) in row.gold.iter().enumerate() {
                let counts = self.by_label.entry(*gold).or_default();
                counts.1 += 1;
                self.tokens += 1;
                let free = row.free.get(index).copied().unwrap_or(0);
                let right = labels.get(index).is_some_and(|label| {
                    if free == 0 {
                        label == gold
                    } else {
                        free & (1 << *label as u8) != 0
                    }
                });
                if right {
                    counts.0 += 1;
                    self.right += 1;
                }
                whole &= right;
            }
            self.whole += usize::from(whole);
        }
    }

    fn accuracy(&self) -> Accuracy {
        let share = |part: usize, all: usize| {
            if all == 0 {
                0.0
            } else {
                part as f64 / all as f64
            }
        };
        Accuracy {
            tokens: share(self.right, self.tokens),
            rows: share(self.whole, self.rows),
            by_label: self
                .by_label
                .iter()
                .map(|(label, (right, all))| (label.name().to_string(), share(*right, *all)))
                .collect(),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct Fields {
    house: Option<Tokens>,
    house_number: Option<Tokens>,
    unit: Option<Tokens>,
    street: Option<Tokens>,
    suburb: Option<Tokens>,
    locality: Option<Tokens>,
    island: Option<Tokens>,
    district: Option<Tokens>,
    region: Option<Tokens>,
    postcode: Option<Tokens>,
    country: Option<Tokens>,
    subject: Option<Slot>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    House,
    HouseNumber,
    Street,
    Suburb,
    Locality,
    Island,
    District,
    Region,
    Postcode,
    Country,
}

impl Slot {
    fn of(name: &str) -> Option<Self> {
        Some(match name {
            "house" => Self::House,
            "house_number" => Self::HouseNumber,
            "road" => Self::Street,
            "suburb" | "city_district" | "neighbourhood" | "quarter" => Self::Suburb,
            "city" | "town" | "village" | "hamlet" | "municipality" | "postal_city" => {
                Self::Locality
            }
            "island" | "archipelago" => Self::Island,
            "county" | "state_district" => Self::District,
            "state" | "state_code" | "province" | "region" => Self::Region,
            "postcode" => Self::Postcode,
            "country" => Self::Country,
            _ => return None,
        })
    }

    fn label(self) -> Label {
        match self {
            Self::House => Label::Other,
            Self::HouseNumber => Label::HouseNumber,
            Self::Street => Label::Street,
            Self::Suburb | Self::Locality | Self::Island => Label::Locality,
            Self::District | Self::Region => Label::Region,
            Self::Postcode => Label::Postcode,
            Self::Country => Label::Country,
        }
    }

    fn value(self, fields: &Fields) -> Option<&Tokens> {
        match self {
            Self::House => fields.house.as_ref(),
            Self::HouseNumber => fields.house_number.as_ref(),
            Self::Street => fields.street.as_ref(),
            Self::Suburb => fields.suburb.as_ref(),
            Self::Locality => fields.locality.as_ref(),
            Self::Island => fields.island.as_ref(),
            Self::District => fields.district.as_ref(),
            Self::Region => fields.region.as_ref(),
            Self::Postcode => fields.postcode.as_ref(),
            Self::Country => fields.country.as_ref(),
        }
    }
}

type Node = address_template::Node<Option<Slot>>;

fn templates() -> &'static BTreeMap<String, Vec<Node>> {
    static TABLE: OnceLock<BTreeMap<String, Vec<Node>>> = OnceLock::new();
    TABLE.get_or_init(|| address_template::table(Slot::of))
}

#[derive(Debug, Clone)]
struct Group {
    label: Label,
    words: Tokens,
    break_before: bool,
    joiner: Option<char>,
}

impl Group {
    fn is_area(&self) -> bool {
        matches!(
            self.label,
            Label::Locality | Label::Region | Label::Postcode | Label::Country
        )
    }
}

fn render(nodes: &[Node], fields: &Fields, groups: &mut Vec<Group>, pending_break: &mut bool) {
    address_template::write(
        nodes,
        &|slot| slot.is_some_and(|slot| slot.value(fields).is_some()),
        &mut |piece| match piece {
            Piece::Text(text) => {
                if has_field_break(text) && !groups.is_empty() {
                    *pending_break = true;
                }
            }
            Piece::Field(Some(slot)) => {
                if let Some(words) = slot.value(fields) {
                    groups.push(Group {
                        label: slot.label(),
                        words: words.clone(),
                        break_before: std::mem::take(pending_break),
                        joiner: None,
                    });
                }
            }
            Piece::Field(None) | Piece::Unfilled => {}
        },
    );
}

fn reverse_groups(groups: &mut [Group]) {
    let breaks = groups
        .iter()
        .map(|group| group.break_before)
        .collect::<Vec<_>>();
    groups.reverse();
    let count = groups.len();
    for (index, group) in groups.iter_mut().enumerate() {
        group.break_before = index > 0 && breaks[count - index];
        group.joiner = None;
    }
}

fn writes_slot(nodes: &[Node], slot: Slot) -> bool {
    nodes.iter().any(|node| match node {
        Node::Field(written) => *written == Some(slot),
        Node::First(alternatives) => alternatives.iter().any(|nodes| writes_slot(nodes, slot)),
        Node::Text(_) => false,
    })
}

fn insert_area(groups: &mut Vec<Group>, label: Label, words: &Tokens) {
    let at = groups
        .iter()
        .rposition(|group| group.label == Label::Locality)
        .map(|index| index + 1)
        .or_else(|| {
            groups.iter().position(|group| {
                matches!(
                    group.label,
                    Label::Region | Label::Postcode | Label::Country
                )
            })
        })
        .unwrap_or(groups.len());
    if let Some(next) = groups.get_mut(at) {
        next.break_before = true;
        next.joiner = None;
    }
    groups.insert(
        at,
        Group {
            label,
            words: words.clone(),
            break_before: at > 0,
            joiner: None,
        },
    );
}

const QUERY_WORDS: &str = include_str!("../parse/lattice/data/query_words.txt");
const NUMBER_MARKERS: &str = include_str!("../parse/lattice/data/house_number_markers.txt");
const NUMBER_MARKER_SHARE: f64 = 0.2;

fn number_markers(script: Script) -> &'static [&'static str] {
    static MARKERS: OnceLock<FxHashMap<Script, Vec<&'static str>>> = OnceLock::new();
    MARKERS
        .get_or_init(|| {
            let mut markers = FxHashMap::<_, Vec<_>>::default();
            for (role, marker) in NUMBER_MARKERS
                .lines()
                .filter_map(|line| line.split_once('\t'))
            {
                if matches!(role, "terminal" | "both")
                    && let Some(first) = marker.chars().next()
                {
                    markers.entry(first.script()).or_default().push(marker);
                }
            }
            markers
        })
        .get(&script)
        .map_or(&[], Vec::as_slice)
}

const COUNTRY_SHARE: f64 = 0.45;
const ADDRESS_LINE_SHARE: f64 = 0.1;
const BARE_STREET_SHARE: f64 = 0.2;
const QUERY_WORD_SHARE: f64 = 0.2;
const CUT_LAST_WORD_SHARE: f64 = 0.25;

type QueryWord = (&'static str, bool);

fn query_words(script: Option<Script>) -> &'static [QueryWord] {
    static WORDS: OnceLock<FxHashMap<Option<Script>, Vec<QueryWord>>> = OnceLock::new();
    WORDS
        .get_or_init(|| {
            let mut words = FxHashMap::<_, Vec<_>>::default();
            for (phrase, side) in QUERY_WORDS
                .lines()
                .filter(|line| !line.starts_with('#'))
                .filter_map(|line| line.split_once('\t'))
            {
                let script = phrase
                    .chars()
                    .find(|character| character.is_alphabetic())
                    .map(|character| character.script());
                words
                    .entry(script)
                    .or_default()
                    .push((phrase, side == "before"));
            }
            words
        })
        .get(&script)
        .map_or(&[], Vec::as_slice)
}

const ALT_NAME_SHARE: f64 = 0.3;
const POI_ADDRESS_SHARE: f64 = 0.7;
const UNIT_WORD_AFTER_SHARE: f64 = 0.5;
const KEEP_BREAKS_SHARE: f64 = 0.4;
const UNIT_BREAK_SHARE: f64 = 0.5;
const HIDDEN_STREET_SHARE: f64 = 0.3;
const HIDDEN_POI_SHARE: f64 = 0.15;
const SPLIT_STREET_TYPE_SHARE: f64 = 0.15;
const STANDALONE_UNIT_WORDS: [&str; 2] = [
    include_str!("../parse/lattice/data/level_standalone.txt"),
    include_str!("../parse/lattice/data/unit_standalone.txt"),
];
const GLUED_UNIT_SHARE: f64 = 0.3;
const NEAR_SHARE: f64 = 0.04;
const CATEGORY_SHARE: f64 = 0.03;
const NUMBERED_AREA_SHARE: f64 = 0.3;
const POSTCODE_PREFIX_SHARE: f64 = 0.05;
const NUMERAL_SHARE: f64 = 0.1;
const ISLAND_SHARE: f64 = 0.35;
const DISTRICT_SHARE: f64 = 0.4;
const CHAIN_SHARE: f64 = 0.5;
const ADMIN_ALIAS_SHARE: f64 = 0.3;
const REGION_GROUP_SHARE: f64 = 0.3;
const REGION_AND_GROUP_SHARE: f64 = 0.2;

#[derive(Debug, Default)]
struct Seen {
    venues: Vec<Tokens>,
    regions: Vec<Tokens>,
}

impl Seen {
    fn add_noise(
        &mut self,
        unit_words: &[Vec<String>; 3],
        fields: &Fields,
        groups: &mut Vec<Group>,
        random: &mut SplitMix64,
    ) {
        let keep = |seen: &mut Vec<Tokens>, value: &Option<Tokens>, random: &mut SplitMix64| {
            if let Some(value) = value {
                if seen.len() < SEEN_NAMES {
                    seen.push(value.clone());
                } else {
                    let at = random.below(SEEN_NAMES);
                    seen[at] = value.clone();
                }
            }
        };
        keep(&mut self.venues, &fields.house, random);
        keep(&mut self.regions, &fields.region, random);
        if groups.is_empty() {
            return;
        }
        if random.chance(FIELD_TWICE_SHARE)
            && let Some(at) = groups
                .iter()
                .position(|group| matches!(group.label, Label::Locality | Label::Region))
        {
            let mut twice = groups[at].clone();
            twice.joiner = None;
            groups.insert(at + 1, twice);
        }
        if random.chance(ADDRESS_TWICE_SHARE) {
            let mut again = groups.clone();
            if let Some(first) = again.first_mut() {
                first.break_before = true;
                first.joiner = None;
            }
            groups.extend(again);
        }
        if groups.len() > 1 && random.chance(MIDDLE_UNIT_SHARE) {
            let vocabulary = &unit_words[if random.chance(0.5) { 0 } else { 2 }];
            if !vocabulary.is_empty()
                && let Some(mut phrase) = words(&vocabulary[random.below(vocabulary.len())])
            {
                let number = 1 + random.below(200);
                let letter = (b'a' + random.below(6) as u8) as char;
                phrase.push(
                    if random.chance(0.5) {
                        number.to_string()
                    } else {
                        letter.to_string()
                    },
                    false,
                    None,
                );
                let at = 1 + random.below(groups.len() - 1);
                groups.insert(
                    at,
                    Group {
                        label: Label::Unit,
                        words: phrase,
                        break_before: true,
                        joiner: None,
                    },
                );
            }
        }
        if !self.venues.is_empty() && fields.house.is_none() && random.chance(VENUE_BEFORE_SHARE) {
            let venue = self.venues[random.below(self.venues.len())].clone();
            groups.insert(
                0,
                Group {
                    label: Label::Other,
                    words: venue,
                    break_before: false,
                    joiner: None,
                },
            );
            if let Some(next) = groups.get_mut(1) {
                next.break_before = true;
            }
        }
        if !self.regions.is_empty() && random.chance(EXTRA_REGION_SHARE) {
            let region = self.regions[random.below(self.regions.len())].clone();
            let at = groups
                .iter()
                .position(|group| matches!(group.label, Label::Postcode | Label::Country))
                .unwrap_or(groups.len());
            groups.insert(
                at,
                Group {
                    label: Label::Region,
                    words: region,
                    break_before: true,
                    joiner: None,
                },
            );
        }
        if random.chance(NUMBER_SUFFIX_SHARE)
            && let Some(group) = groups
                .iter_mut()
                .find(|group| group.label == Label::HouseNumber)
            && let Some(word) = group.words.words.first_mut()
            && word.chars().all(|character| character.is_ascii_digit())
        {
            word.push((b'a' + random.below(6) as u8) as char);
        }
    }
}

struct Suburbs(FxHashSet<RowIndex>);

impl Suburbs {
    fn of(pack: &Reader) -> Self {
        let areas = pack.atoms().areas().into_values();
        Self(
            areas
                .filter(|area| area.label == PlaceLayer::Neighbourhood)
                .map(|area| area.key)
                .collect(),
        )
    }

    fn around(&self, tuple: &AdminContextTuple) -> Option<RowIndex> {
        tuple.parent_record_ids().find(|area| self.0.contains(area))
    }
}

struct Renderer<'a> {
    pack: &'a Reader,
    tagger: &'a LatticeTagger,
    suburbs: Suburbs,
    names: FxHashMap<RowIndex, Rc<[String]>>,
    country_codes: FxHashMap<RowIndex, Option<CountryCode>>,
    localities: RefCell<FxHashMap<String, bool>>,
    unit_words: [Vec<String>; 3],
    near: Vec<String>,
    categories: Vec<String>,
    template_countries: Vec<String>,
    seen: Seen,
}

impl<'a> Renderer<'a> {
    fn new(pack: &'a Reader, tagger: &'a LatticeTagger) -> Self {
        Self {
            pack,
            tagger,
            suburbs: Suburbs::of(pack),
            names: FxHashMap::default(),
            country_codes: FxHashMap::default(),
            localities: RefCell::default(),
            unit_words: [Field::Unit, Field::PoBox, Field::Level]
                .map(|field| tagger.dictionaries().keys(field)),
            near: tagger.dictionaries().keys(Field::Near),
            categories: tagger.dictionaries().keys(Field::Category),
            template_countries: templates().keys().cloned().collect(),
            seen: Seen::default(),
        }
    }

    fn row(
        &mut self,
        id: RowIndex,
        record: &Record,
        random: &mut SplitMix64,
    ) -> Result<Option<Row>> {
        let context = self.context(id, random)?;
        let mut fields = Fields::default();
        let mut stated = None;
        let name = pick_name(&record.names(), random).and_then(words);
        match record {
            Record::Address(record) => {
                stated = Some(&record.address);
                address_fields(&record.address, &mut fields);
                number_areas(&mut fields, random);
            }
            Record::Poi(record) => {
                fields.house = name;
                if let Some(address) = &record.address
                    && random.chance(POI_ADDRESS_SHARE)
                {
                    stated = Some(address);
                    address_fields(address, &mut fields);
                    number_areas(&mut fields, random);
                }
            }
            Record::Street(_) => fields.street = name,
            Record::Place(layer, _) => {
                fields.country = context.country.as_deref().and_then(words);
                match layer {
                    PlaceLayer::Country => {
                        fields.country = name;
                        fields.subject = Some(Slot::Country);
                    }
                    PlaceLayer::Region if !self.names_a_locality(name.as_ref()) => {
                        fields.region = name;
                        fields.subject = Some(Slot::Region);
                    }
                    PlaceLayer::District if !self.names_a_locality(name.as_ref()) => {
                        fields.district = name;
                        fields.subject = Some(Slot::District);
                        fields.region = context.region.as_deref().and_then(words);
                    }
                    _ => {
                        fields.locality = name;
                        fields.island =
                            words_by_chance(context.island.as_deref(), ISLAND_SHARE, random);
                        fields.district =
                            words_by_chance(context.district.as_deref(), DISTRICT_SHARE, random);
                        fields.region = context.region.as_deref().and_then(words);
                    }
                }
                return Ok(self.finish(fields, context.country_code, random));
            }
            Record::Postcode(record) => fields.postcode = words(&record.postcode),
            Record::Interpolation(_) => return Ok(None),
        }
        let numbered_in_area = fields.house_number.is_some() && fields.suburb.is_some();
        if fields.house.is_none()
            && fields.street.is_none()
            && fields.postcode.is_none()
            && !numbered_in_area
        {
            return Ok(None);
        }
        let pick = |stated: Option<&str>, area: Option<&str>, random: &mut SplitMix64| match (
            stated.and_then(words),
            area.and_then(words),
        ) {
            (Some(stated), Some(area)) => Some(if random.chance(0.5) { stated } else { area }),
            (stated, area) => stated.or(area),
        };
        let stated_locality =
            stated.and_then(|address| address.locality.as_deref().or(address.place.as_deref()));
        fields.locality = pick(stated_locality, context.locality.as_deref(), random);
        if fields.suburb.is_none() && random.chance(0.3) {
            fields.suburb = context.suburb.as_deref().and_then(words);
        }
        fields.island = words_by_chance(context.island.as_deref(), ISLAND_SHARE, random);
        fields.district = words_by_chance(context.district.as_deref(), DISTRICT_SHARE, random);
        if let Some(chain) = stated
            .filter(|_| random.chance(CHAIN_SHARE))
            .and_then(|address| chained_areas(address, random))
        {
            fields.locality = Some(chain);
            if random.chance(0.5) {
                fields.suburb = None;
            }
        }
        fields.region = pick(
            stated.and_then(|address| address.region.as_deref()),
            context.region.as_deref(),
            random,
        );
        fields.country = pick(
            stated.and_then(|address| address.country.as_deref()),
            context.country.as_deref(),
            random,
        );
        let country = stated
            .and_then(|address| address.country.as_deref())
            .and_then(CountryCode::parse)
            .or(context.country_code);
        Ok(self.finish(fields, country, random))
    }

    fn finish(
        &mut self,
        mut fields: Fields,
        country: Option<CountryCode>,
        random: &mut SplitMix64,
    ) -> Option<Row> {
        let has_subject = fields.house.is_some() || fields.street.is_some();
        let address_line = fields.house_number.is_some()
            && fields.street.is_some()
            && random.chance(ADDRESS_LINE_SHARE);
        if address_line {
            fields.locality = None;
            fields.suburb = None;
            fields.island = None;
            fields.district = None;
            fields.region = None;
            fields.postcode = None;
            fields.country = None;
        }
        if has_subject && random.chance(0.2) {
            fields.locality = None;
        }
        if random.chance(0.5) {
            fields.postcode = None;
        }
        if let (Some(postcode), Some(country)) = (fields.postcode.as_mut(), country)
            && random.chance(POSTCODE_PREFIX_SHARE)
        {
            *postcode = with_country_prefix(postcode, country, random);
        }
        if random.chance(0.5) && fields.subject != Some(Slot::Region) {
            fields.region = None;
        }
        if random.chance(1.0 - COUNTRY_SHARE) && fields.subject != Some(Slot::Country) {
            fields.country = None;
        }
        if let Some(street) = fields.street.as_mut()
            && random.chance(0.5)
        {
            let mut split = Tokens::default();
            for (word, joiner) in street.words.iter().zip(&street.joiners) {
                match glued_parts(word) {
                    Some((stem, form)) if random.chance(SPLIT_STREET_TYPE_SHARE) => {
                        split.push(stem.to_string(), false, *joiner);
                        split.push(form.to_string(), false, None);
                    }
                    _ => split.push(word.clone(), false, *joiner),
                }
            }
            *street = split;
            for word in &mut street.words {
                if !random.chance(0.7) {
                    continue;
                }
                let other = street_forms(word);
                if !other.is_empty() {
                    word.clone_from(&other[random.below(other.len())]);
                }
            }
        }
        if let Some(street) = fields.street.as_mut()
            && random.chance(BARE_STREET_SHARE)
        {
            let dictionaries = self.tagger.dictionaries();
            let named = street
                .words
                .iter()
                .map(|word| !dictionaries.contains(Field::StreetType, word))
                .collect::<Vec<_>>();
            if named.contains(&true) && named.contains(&false) {
                let mut bare = Tokens::default();
                for ((word, joiner), named) in street.words.iter().zip(&street.joiners).zip(named) {
                    if named {
                        bare.push(word.clone(), false, *joiner);
                    }
                }
                *street = bare;
            }
        }
        if let Some(number) = fields.house_number.as_mut()
            && random.chance(NUMBER_MARKER_SHARE)
        {
            let script = [&fields.street, &fields.locality, &fields.suburb]
                .into_iter()
                .flatten()
                .flat_map(|name| name.words.iter())
                .flat_map(|word| word.chars())
                .find(|character| is_unspaced(*character))
                .map(|character| character.script());
            let markers = script.map(number_markers).unwrap_or_default();
            if !markers.is_empty() {
                let marker = markers[random.below(markers.len())];
                number.push(marker.to_string(), false, None);
            }
        }
        if let Some(number) = fields.house_number.as_mut()
            && number
                .words
                .iter()
                .all(|word| word.chars().all(char::is_numeric))
            && random.chance(0.03)
        {
            if random.chance(0.5) {
                number.push("5".to_string(), false, Some('.'));
            } else {
                number.push("1".to_string(), false, None);
                number.push("2".to_string(), false, Some('/'));
            }
        }
        let template_country = match country {
            Some(code) if random.chance(0.7) => code.to_string(),
            _ => self.template_countries[random.below(self.template_countries.len())].clone(),
        };
        let template = templates()
            .get(&template_country)
            .or_else(|| templates().get("ZZ"))
            .expect("the vendored templates have a default");
        let mut groups = Vec::new();
        render(template, &fields, &mut groups, &mut false);
        if let Some(island) = &fields.island
            && !writes_slot(template, Slot::Island)
        {
            insert_area(&mut groups, Label::Locality, island);
        }
        if let Some(district) = &fields.district
            && !writes_slot(template, Slot::District)
        {
            insert_area(&mut groups, Label::Region, district);
        }
        if random.chance(0.25) {
            reverse_groups(&mut groups);
        }

        if (fields.house_number.is_some() || fields.street.is_some()) && random.chance(0.2) {
            self.add_unit(&mut groups, fields.unit.clone(), random);
        }
        if groups.len() > 1 && random.chance(0.1) {
            if random.chance(0.5) {
                let index = random.below(groups.len() - 1);
                groups.swap(index, index + 1);
            } else {
                let last = groups.pop().expect("groups");
                groups.insert(0, last);
            }
        }
        let unspaced = groups.iter().any(|group| {
            group
                .words
                .words
                .iter()
                .any(|word| word.chars().any(is_unspaced))
        });
        if unspaced && random.chance(NUMERAL_SHARE) {
            for group in groups
                .iter_mut()
                .filter(|group| group.label != Label::Postcode)
            {
                for word in &mut group.words.words {
                    if random.chance(0.5) {
                        *word = in_numerals(word);
                    }
                }
            }
        }
        if (fields.house.is_some() || fields.subject.is_some())
            && !self.near.is_empty()
            && random.chance(NEAR_SHARE)
            && let Some(phrase) = words(&self.near[random.below(self.near.len())])
        {
            Self::add_near(&mut groups, phrase);
        }
        let areas = groups.iter().any(Group::is_area);
        if areas
            && !self.categories.is_empty()
            && !self.near.is_empty()
            && random.chance(CATEGORY_SHARE)
            && let (Some(category), Some(near)) = (
                words(&self.categories[random.below(self.categories.len())]),
                words(&self.near[random.below(self.near.len())]),
            )
        {
            groups.retain(Group::is_area);
            Self::add_near(&mut groups, near);
            groups.insert(
                0,
                Group {
                    label: Label::Other,
                    words: category,
                    break_before: false,
                    joiner: None,
                },
            );
        }
        self.seen
            .add_noise(&self.unit_words, &fields, &mut groups, random);
        if !address_line && random.chance(QUERY_WORD_SHARE) {
            let script = groups
                .iter()
                .flat_map(|group| group.words.words.iter())
                .flat_map(|word| word.chars())
                .find(|character| character.is_alphabetic())
                .map(|character| character.script());
            let written = query_words(script);
            if !written.is_empty()
                && let (phrase, before) = written[random.below(written.len())]
                && let Some(words) = words(phrase)
            {
                let group = Group {
                    label: Label::Other,
                    words,
                    break_before: false,
                    joiner: None,
                };
                if before {
                    if let Some(first) = groups.first_mut() {
                        first.break_before = false;
                        first.joiner = None;
                    }
                    groups.insert(0, group);
                } else {
                    groups.push(group);
                }
            }
        }
        let keep_breaks = random.chance(KEEP_BREAKS_SHARE);
        let mut tokens = Tokens::default();
        let mut gold = Vec::new();
        let mut suppression = Suppression::default();
        for group in &groups {
            let start = tokens.len();
            for (index, word) in group.words.words.iter().enumerate() {
                let word = if random.chance(0.1) {
                    typo(word, random)
                } else {
                    word.clone()
                };
                let (break_before, joiner) = if index == 0 {
                    let unit_break = group.label == Label::Unit && random.chance(UNIT_BREAK_SHARE);
                    (
                        group.break_before && (keep_breaks || unit_break),
                        group.joiner,
                    )
                } else {
                    (false, group.words.joiners[index])
                };
                tokens.push(word, break_before, joiner);
                gold.push(group.label);
            }
            let (field, share) = match group.label {
                Label::Street => (Field::Street, HIDDEN_STREET_SHARE),
                Label::Other => (Field::Poi, HIDDEN_POI_SHARE),
                _ => continue,
            };
            if random.chance(share) {
                suppression.hide(field, start, tokens.len());
            }
        }
        if address_line {
            suppression.set_address_line();
        }
        if tokens.len() > 1
            && !address_line
            && random.chance(CUT_LAST_WORD_SHARE)
            && let Some(last) = tokens.words.last_mut()
        {
            let chars = last.chars().count();
            if chars > 1 {
                let kept = 1 + random.below(chars - 1);
                *last = last.chars().take(kept).collect();
            }
        }
        (!tokens.is_empty()).then_some(Row {
            tokens,
            gold,
            free: Vec::new(),
            country,
            suppression,
            block_address: false,
        })
    }

    fn names_a_locality(&self, name: Option<&Tokens>) -> bool {
        let Some(name) = name else {
            return false;
        };
        let name = name.words.join(" ");
        if let Some(&known) = self.localities.borrow().get(&name) {
            return known;
        }
        let known = dictionary_key(&name)
            .and_then(|key| self.tagger.dictionaries().get(Field::Locality, &key))
            .is_some_and(|entry| entry.levels & level::LOCALITY != 0);
        self.localities.borrow_mut().insert(name, known);
        known
    }

    fn add_near(groups: &mut Vec<Group>, phrase: Tokens) {
        let at = groups
            .iter()
            .position(Group::is_area)
            .unwrap_or(groups.len());
        if let Some(next) = groups.get_mut(at) {
            next.break_before = false;
            next.joiner = None;
        }
        groups.insert(
            at,
            Group {
                label: Label::Other,
                words: phrase,
                break_before: false,
                joiner: None,
            },
        );
    }

    fn add_unit(&self, groups: &mut Vec<Group>, unit: Option<Tokens>, random: &mut SplitMix64) {
        let value = unit.unwrap_or_else(|| {
            let number = 1 + random.below(2_000);
            let letter = (b'a' + random.below(6) as u8) as char;
            Tokens::from_words(&[match random.below(4) {
                0 => format!("{number}{letter}"),
                1 => letter.to_string(),
                _ => number.to_string(),
            }])
        });
        let number_at = groups
            .iter()
            .position(|group| group.label == Label::HouseNumber);
        if let Some(at) = number_at
            && value
                .words
                .iter()
                .all(|word| word.chars().any(char::is_numeric))
            && random.chance(0.35)
        {
            let break_before = groups[at].break_before;
            groups[at].break_before = false;
            groups[at].joiner = match random.below(5) {
                0 | 1 => None,
                2 | 3 => Some('-'),
                _ => Some('/'),
            };
            groups.insert(
                at,
                Group {
                    label: Label::Unit,
                    words: value,
                    break_before,
                    joiner: None,
                },
            );
            return;
        }
        let kind = match random.below(10) {
            0..=5 => 0,
            6 | 7 => 1,
            _ => 2,
        };
        let vocabulary = &self.unit_words[kind];
        let phrase = (!vocabulary.is_empty())
            .then(|| &vocabulary[random.below(vocabulary.len())])
            .and_then(|phrase| words(phrase));
        let after = random.chance(UNIT_WORD_AFTER_SHARE);
        if let Some(phrase) = &phrase
            && standalone_unit_words().contains(&phrase.words.join(" "))
        {
            Self::insert_unit(groups, phrase.clone(), random);
            return;
        }
        let glue = phrase.as_ref().is_some_and(|phrase| {
            phrase.words.len() == 1 && !phrase.words[0].chars().any(is_unspaced)
        }) && value.words.len() == 1
            && value.words[0].chars().all(char::is_numeric)
            && random.chance(GLUED_UNIT_SHARE);
        let mut words = Tokens::default();
        if glue {
            let (phrase, number) = (&phrase.as_ref().expect("phrase").words[0], &value.words[0]);
            words.push(
                if after {
                    format!("{number}{phrase}")
                } else {
                    format!("{phrase}{number}")
                },
                false,
                None,
            );
        }
        let push_phrase = |words: &mut Tokens| {
            if let Some(phrase) = &phrase {
                for (word, joiner) in phrase.words.iter().zip(&phrase.joiners) {
                    words.push(word.clone(), false, *joiner);
                }
            }
        };
        if !glue {
            if !after {
                push_phrase(&mut words);
            }
            for (word, joiner) in value.words.into_iter().zip(value.joiners) {
                words.push(word, false, joiner);
            }
            if after {
                push_phrase(&mut words);
            }
        }
        Self::insert_unit(groups, words, random);
    }

    fn insert_unit(groups: &mut Vec<Group>, words: Tokens, random: &mut SplitMix64) {
        let street_end = groups
            .iter()
            .rposition(|group| matches!(group.label, Label::Street | Label::HouseNumber))
            .map_or(0, |index| index + 1);
        let at = if random.chance(0.25) { 0 } else { street_end };
        if at == 0
            && let Some(first) = groups.first_mut()
        {
            first.break_before = true;
        }
        groups.insert(
            at,
            Group {
                label: Label::Unit,
                words,
                break_before: at > 0,
                joiner: None,
            },
        );
    }

    fn context(&mut self, id: RowIndex, random: &mut SplitMix64) -> Result<Areas> {
        let Some(context) = self.pack.boundary_context(id)? else {
            return Ok(Areas::default());
        };
        let tuple = context.admin_context;
        let (locality, district) = match tuple.locality_record_id() {
            Some(locality) => (
                self.admin_name(Some(locality), Field::Locality, random)?,
                self.admin_name(tuple.district_record_id(), Field::Locality, random)?,
            ),
            None => (
                self.admin_name(tuple.district_record_id(), Field::Locality, random)?,
                None,
            ),
        };
        let district = district.filter(|district| !self.names_a_locality(words(district).as_ref()));
        let mut region = self.admin_name(tuple.region_record_id(), Field::Region, random)?;
        let locality = match locality {
            None if district.is_none()
                && self.names_a_locality(region.as_deref().and_then(words).as_ref()) =>
            {
                region.take()
            }
            locality => locality,
        };
        if let Some(group) = self.region_group(tuple.region_record_id(), random)? {
            region = Some(match region {
                Some(region) if random.chance(REGION_AND_GROUP_SHARE) => {
                    if group.chars().next().is_some_and(is_unspaced) {
                        format!("{region}{group}")
                    } else {
                        format!("{region} {group}")
                    }
                }
                _ => group,
            });
        }
        let countries = self.names(tuple.country_record_id())?;
        let country_code = self.country_code(tuple.country_record_id(), &countries);
        let country = pick_name(&countries, random).map(str::to_string);
        Ok(Areas {
            locality,
            district,
            island: self.name(tuple.place_record_id(), random)?,
            suburb: self.name(self.suburbs.around(&tuple), random)?,
            region,
            country,
            country_code,
        })
    }

    fn region_group(
        &mut self,
        id: Option<RowIndex>,
        random: &mut SplitMix64,
    ) -> Result<Option<String>> {
        let Some(id) = id.and_then(|id| u32::try_from(id).ok()) else {
            return Ok(None);
        };
        let groups = self.tagger.dictionaries().region_groups(id);
        if groups.is_empty() || !random.chance(REGION_GROUP_SHARE) {
            return Ok(None);
        }
        let group = groups[random.below(groups.len())];
        self.admin_name(Some(RowIndex::from(group)), Field::Region, random)
    }

    fn country_code(&mut self, id: Option<RowIndex>, names: &[String]) -> Option<CountryCode> {
        let read = || {
            names
                .first()
                .and_then(|name| search_key(name))
                .and_then(|name| self.tagger.dictionaries().get(Field::Country, &name))
                .and_then(|entry| entry.country)
        };
        let Some(id) = id else {
            return read();
        };
        if let Some(&code) = self.country_codes.get(&id) {
            return code;
        }
        let code = read();
        self.country_codes.insert(id, code);
        code
    }

    fn name(&mut self, id: Option<RowIndex>, random: &mut SplitMix64) -> Result<Option<String>> {
        let names = self.names(id)?;
        Ok(pick_name(&names, random).map(str::to_string))
    }

    fn admin_name(
        &mut self,
        id: Option<RowIndex>,
        field: Field,
        random: &mut SplitMix64,
    ) -> Result<Option<String>> {
        let Some(name) = self.name(id, random)? else {
            return Ok(None);
        };
        if random.chance(ADMIN_ALIAS_SHARE)
            && let Some(key) = dictionary_key(&name)
        {
            let aliases = admin_aliases(&key)
                .into_iter()
                .filter(|alias| self.tagger.dictionaries().contains(field, alias))
                .collect::<Vec<_>>();
            if !aliases.is_empty() {
                let pick = random.below(aliases.len());
                return Ok(aliases.into_iter().nth(pick));
            }
        }
        Ok(Some(name))
    }

    fn names(&mut self, id: Option<RowIndex>) -> Result<Rc<[String]>> {
        let Some(id) = id else {
            return Ok(Rc::default());
        };
        if let Some(names) = self.names.get(&id) {
            return Ok(Rc::clone(names));
        }
        let names = Rc::<[String]>::from(self.pack.records().names(id)?);
        self.names.insert(id, Rc::clone(&names));
        Ok(names)
    }
}

fn standalone_unit_words() -> &'static std::collections::HashSet<String> {
    static WORDS: OnceLock<std::collections::HashSet<String>> = OnceLock::new();
    WORDS.get_or_init(|| {
        STANDALONE_UNIT_WORDS
            .iter()
            .flat_map(|list| list.lines())
            .filter(|line| !line.starts_with('#'))
            .flat_map(|line| line.split('|'))
            .filter_map(words)
            .map(|tokens| tokens.words.join(" "))
            .collect()
    })
}

fn pick_name<'n, S: AsRef<str>>(names: &'n [S], random: &mut SplitMix64) -> Option<&'n str> {
    let name = match names {
        [] => return None,
        [only] => only,
        [first, others @ ..] => {
            if random.chance(ALT_NAME_SHARE) {
                &others[random.below(others.len())]
            } else {
                first
            }
        }
    };
    Some(name.as_ref())
}

#[derive(Debug, Default)]
struct Areas {
    locality: Option<String>,
    district: Option<String>,
    island: Option<String>,
    suburb: Option<String>,
    region: Option<String>,
    country: Option<String>,
    country_code: Option<CountryCode>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Draw {
    Layer(Layer),
    BlockAddress,
}

const SEEN_NAMES: usize = 4_096;
const FIELD_TWICE_SHARE: f64 = 0.05;
const ADDRESS_TWICE_SHARE: f64 = 0.01;
const MIDDLE_UNIT_SHARE: f64 = 0.05;
const VENUE_BEFORE_SHARE: f64 = 0.03;
const EXTRA_REGION_SHARE: f64 = 0.04;
const NUMBER_SUFFIX_SHARE: f64 = 0.05;

const BLOCK_ADDRESS_SHARE: f64 = 0.25;

fn is_block_address(record: &Record) -> bool {
    matches!(record, Record::Address(record)
        if record.address.street.is_none() && !record.address.areas.is_empty())
}

fn address_fields(address: &AddressComponents, fields: &mut Fields) {
    fields.house_number = words(&address.number);
    fields.street = address.street.as_deref().and_then(words);
    fields.suburb = words(&address.areas.join(" "));
    fields.unit = address.unit.as_deref().and_then(words);
    fields.postcode = address.postcode.as_deref().and_then(words);
}

fn with_country_prefix(postcode: &Tokens, country: CountryCode, random: &mut SplitMix64) -> Tokens {
    let code = country.as_str().to_ascii_lowercase();
    let prefix = if random.chance(0.5) {
        code
    } else {
        code[..1].to_string()
    };
    let mut written = Tokens::default();
    let mut words = postcode.words.iter().zip(&postcode.joiners);
    let Some((first, _)) = words.next() else {
        return postcode.clone();
    };
    match random.below(3) {
        0 => written.push(format!("{prefix}{first}"), false, None),
        1 => {
            written.push(prefix, false, None);
            written.push(first.clone(), false, Some('-'));
        }
        _ => {
            written.push(prefix, false, None);
            written.push(first.clone(), false, None);
        }
    }
    for (word, joiner) in words {
        written.push(word.clone(), false, *joiner);
    }
    written
}

fn number_areas(fields: &mut Fields, random: &mut SplitMix64) {
    let Some(areas) = fields.suburb.as_mut() else {
        return;
    };
    for word in &mut areas.words {
        let split = word
            .char_indices()
            .find(|(_, character)| !is_numeral(*character))
            .map_or(word.len(), |(index, _)| index);
        let (number, kind) = word.split_at(split);
        if !number.is_empty()
            && dictionary_key(kind).is_some_and(|kind| is_admin_type(&kind))
            && random.chance(NUMBERED_AREA_SHARE)
        {
            *word = number.to_string();
        }
    }
}

fn chained_areas(address: &AddressComponents, random: &mut SplitMix64) -> Option<Tokens> {
    let region = address.region.as_deref().filter(|_| random.chance(0.5));
    let locality = address.locality.as_deref().or(address.place.as_deref());
    let parts = region
        .into_iter()
        .chain(locality)
        .chain(address.areas.iter().map(String::as_str))
        .collect::<Vec<_>>();
    if parts.len() < 2 {
        return None;
    }
    let mut chain = String::new();
    for part in parts {
        let glued = chain.chars().last().is_some_and(is_unspaced)
            || part.chars().next().is_some_and(is_unspaced);
        if !chain.is_empty() && !glued {
            chain.push(' ');
        }
        chain.push_str(part);
    }
    words(&chain)
}

fn words_by_chance(value: Option<&str>, share: f64, random: &mut SplitMix64) -> Option<Tokens> {
    value.filter(|_| random.chance(share)).and_then(words)
}

fn words(value: &str) -> Option<Tokens> {
    let tokens = Tokens::new(value);
    (!tokens.is_empty()).then_some(tokens)
}

fn typo(word: &str, random: &mut SplitMix64) -> String {
    let mut chars = word.chars().collect::<Vec<_>>();
    if chars.len() < 4
        || !chars.iter().all(|character| character.is_alphabetic())
        || chars.iter().copied().any(is_unspaced)
    {
        return word.to_string();
    }
    let at = 1 + random.below(chars.len() - 2);
    let swap = at.min(chars.len() - 3);
    match random.below(4) {
        0 => {
            chars.remove(at);
        }
        1 => chars.insert(at, chars[at]),
        2 => chars[at] = (b'a' + random.below(26) as u8) as char,
        _ => chars.swap(swap, swap + 1),
    }
    chars.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    use crate::builder::osm::areas::agreement_tests::drawn_pack;
    use crate::pack::fixture::PackFixture;
    use crate::parse::lattice::dictionary::Entry;
    use crate::test_support::TempDir;

    fn fields() -> Fields {
        Fields {
            house_number: words("670"),
            street: words("King Street West"),
            locality: words("Toronto"),
            region: words("ON"),
            postcode: words("M5V 1M9"),
            ..Fields::default()
        }
    }

    fn rendered(country: &str, fields: &Fields) -> Vec<(Label, String, bool)> {
        let mut groups = Vec::new();
        render(&templates()[country], fields, &mut groups, &mut false);
        groups
            .into_iter()
            .map(|group| (group.label, group.words.words.join(" "), group.break_before))
            .collect()
    }

    #[test]
    fn templates_write_fields_in_each_countrys_order() {
        use Label::*;
        assert_eq!(
            rendered("CA", &fields()),
            [
                (HouseNumber, "670".to_string(), false),
                (Street, "king street west".to_string(), false),
                (Locality, "toronto".to_string(), true),
                (Region, "on".to_string(), true),
                (Postcode, "m5v 1m9".to_string(), false),
            ]
        );
        let german = rendered("DE", &fields());
        assert_eq!(german[0].0, Street);
        assert_eq!(german[1].0, HouseNumber);
        assert_eq!(german[2], (Postcode, "m5v 1m9".to_string(), true));
        let mut no_number = fields();
        no_number.house_number = None;
        assert_eq!(rendered("CA", &no_number)[0].0, Street);
        assert!(templates().len() > 200 && templates().contains_key("ZZ"));
    }

    #[test]
    fn a_share_of_rows_carries_each_noise_of_hand_written_queries() {
        use Label::*;
        let mut seen = Seen::default();
        let unit_words = [
            vec!["unit".to_string()],
            Vec::new(),
            vec!["floor".to_string()],
        ];
        let mut random = SplitMix64(7);
        let rows = 4_000;
        let mut counts = [0; 5];
        for row in 0..rows {
            let mut fields = fields();
            if row == 0 {
                fields.house = words("Corner Store");
            }
            let mut groups = Vec::new();
            render(&templates()["CA"], &fields, &mut groups, &mut false);
            seen.add_noise(&unit_words, &fields, &mut groups, &mut random);
            let labels = groups.iter().map(|group| group.label).collect::<Vec<_>>();
            let twice = labels
                .windows(2)
                .any(|pair| pair[0] == pair[1] && matches!(pair[0], Locality | Region));
            let suffixed = groups.iter().any(|group| {
                group.label == HouseNumber
                    && group.words.words[0].ends_with(|letter: char| letter.is_ascii_lowercase())
            });
            for (count, noisy) in counts.iter_mut().zip([
                twice,
                labels.contains(&Unit),
                row > 0 && labels.first() == Some(&Other),
                labels.iter().filter(|label| **label == Region).count() > 1,
                suffixed,
            ]) {
                *count += usize::from(noisy);
            }
        }
        assert!(
            counts.iter().all(|&count| count > 0),
            "every noise occurs: {counts:?}"
        );
        assert!(
            counts.iter().all(|&count| count < rows / 5),
            "each in a small share of rows: {counts:?}"
        );
    }

    #[test]
    fn a_suburb_is_an_area_of_the_neighbourhood_layer_on_whatever_tier_it_is_named() {
        let pack = drawn_pack();
        let areas = pack.atoms().areas();
        let names = areas
            .iter()
            .map(|(&id, area)| (pack.records().names(id).expect("names").remove(0), area))
            .collect::<HashMap<_, _>>();
        let tagger = LatticeTagger::new(
            Dictionaries::from_entries([] as [(Field, &str, Entry); 0]),
            Weights::zero(),
        );
        let mut renderer = Renderer::new(pack, &tagger);
        let mut random = SplitMix64(312);
        let (mut on_its_tier, mut deeper, mut others) = (0, 0, 0);
        for id in 0..pack.manifest().record_count {
            let Some(context) = pack.boundary_context(id).expect("context") else {
                continue;
            };
            let tuple = context.admin_context;
            let expected = tuple
                .parent_record_ids()
                .filter_map(|id| areas.get(&id))
                .filter(|area| area.label == PlaceLayer::Neighbourhood)
                .min_by(|left, right| left.size.total_cmp(&right.size))
                .map(|area| area.key);
            let suburb = renderer.context(id, &mut random).expect("areas").suburb;
            let taught = suburb.map(|name| names[&name].key);
            assert_eq!(taught, expected, "record {id} in {tuple:?}");
            let on_the_tier = tuple.neighbourhood_record_id();
            on_its_tier += usize::from(taught.is_some() && taught == on_the_tier);
            deeper += usize::from(taught.is_some() && taught != on_the_tier);
            others += usize::from(taught.is_none() && on_the_tier.is_some());
        }
        assert!(
            on_its_tier > 10 && deeper > 2 && others > 10,
            "{on_its_tier} {deeper} {others}"
        );
    }

    #[test]
    fn an_island_is_a_field_between_the_localities_and_the_region() {
        use Label::*;
        let mut with_island = fields();
        with_island.island = words("Honshu");
        let template = &templates()["CA"];
        assert!(!writes_slot(template, Slot::Island));
        let mut groups = Vec::new();
        render(template, &with_island, &mut groups, &mut false);
        insert_area(
            &mut groups,
            Label::Locality,
            with_island.island.as_ref().expect("island"),
        );
        let labels = groups
            .iter()
            .map(|group| (group.label, group.words.words.join(" "), group.break_before))
            .collect::<Vec<_>>();
        assert_eq!(labels[2], (Locality, "toronto".to_string(), true));
        assert_eq!(labels[3], (Locality, "honshu".to_string(), true));
        assert_eq!(labels[4], (Region, "on".to_string(), true));
    }

    fn address(street: Option<&str>, areas: &[&str]) -> Record {
        Record::Address(crate::record::AddressRecord {
            building: None,
            access: Vec::new(),
            disputed: false,
            street_postcodes: Vec::new(),
            address: AddressComponents {
                block_number_len: None,
                areas: areas.iter().map(ToString::to_string).collect(),
                number: "10-8".into(),
                street: street.map(str::to_string),
                place: None,
                unit: None,
                locality: None,
                region: None,
                postcode: None,
                country: None,
            },
            geometry: crate::geo::point_geometry(0.0, 0.0),
            location_precision: crate::record::LocationPrecision::Point,
            source: crate::record::SourceProvenance::osm(crate::record::ObjectType::Node, 1),
        })
    }

    #[test]
    fn candidate_read_ahead_keeps_order_and_returns_the_first_failure() {
        let dir = TempDir::new("training-candidates");
        let mut pack = PackFixture::create(dir.join("pack")).expect("pack writer");
        let king = pack
            .add(&address(Some("King Street"), &[]), None)
            .expect("King Street");
        let queen = pack
            .add(&address(Some("Queen Street"), &[]), None)
            .expect("Queen Street");
        let (sealed, _) = pack.seal().expect("seal pack");
        let pack = Reader::open(sealed.path()).expect("open pack");
        let pairs = READ_AHEAD_BATCH / 2 + 1;
        let candidates = [queen, king]
            .repeat(pairs)
            .into_iter()
            .chain([42, queen])
            .enumerate()
            .map(|(rank, id)| Candidate {
                id,
                draw: Draw::Layer(Layer::Address),
                rank,
            })
            .collect();
        let mut streets = Vec::new();
        let error = read_candidates(pack.records(), candidates, |_, record| {
            let Record::Address(address) = record else {
                panic!("expected address");
            };
            streets.push(address.address.street.clone().expect("street"));
            Ok(())
        })
        .expect_err("missing candidate");
        assert_eq!(streets, ["Queen Street", "King Street"].repeat(pairs));
        assert!(matches!(
            error,
            Error::IdOutOfRange {
                what: "record",
                id: 42,
            }
        ));
    }

    #[test]
    fn the_sample_holds_a_fixed_share_of_each_country() {
        let street = address(Some("King Street"), &[]);
        let block = address(None, &["5丁目"]);
        let mut sampler = Sampler::default();
        let addresses = quota(Draw::Layer(Layer::Address)).expect("quota");
        let blocks = quota(Draw::BlockAddress).expect("quota");
        for id in 0..3 * addresses as u64 {
            sampler.offer(id, Some(1), &street);
        }
        for id in 0..10 {
            sampler.offer(1_000_000 + id, Some(2), &block);
            sampler.offer(2_000_000 + id, None, &street);
        }
        let capacity = |quota: usize| (quota as f64 * OVERSAMPLE).ceil() as usize;
        let held = |country, draw| sampler.reservoirs[&(country, draw)].ids.len();
        assert_eq!(
            held(Some(1), Draw::Layer(Layer::Address)),
            capacity(addresses)
        );
        assert!(capacity(blocks) > 10);
        assert_eq!(held(Some(2), Draw::Layer(Layer::Address)), 10);
        assert_eq!(held(Some(2), Draw::BlockAddress), 10);
        assert_eq!(held(None, Draw::Layer(Layer::Address)), 10);

        let candidates = sampler.candidates(&mut SplitMix64(5));
        let large = &candidates[&Some(1)];
        assert!(large.windows(2).all(|pair| pair[0].id < pair[1].id));
        assert!(large.last().expect("drawn").id > 2 * addresses as u64);
        let small = &candidates[&Some(2)];
        assert_eq!(small.len(), 10);
        assert!(
            small
                .iter()
                .all(|candidate| candidate.draw == Draw::BlockAddress)
        );
    }

    #[test]
    fn rows_round_trip_through_scratch_files() {
        let mut tokens = Tokens::new("670 king st, toronto 1/2");
        tokens.push("東京".to_string(), true, Some('-'));
        let mut suppression = Suppression::default();
        suppression.hide(Field::Street, 1, 3);
        suppression.hide(Field::Poi, 0, 1);
        let row = Row {
            gold: vec![Label::HouseNumber; tokens.len()],
            tokens,
            free: Vec::new(),
            country: None,
            suppression,
            block_address: true,
        };
        let mut bytes = Vec::new();
        row.encode(&mut bytes);
        let mut input = bytes.as_slice();
        let read = Row::decode(&mut input).expect("decode");
        assert!(input.is_empty());
        assert_eq!(read.tokens, row.tokens);
        assert_eq!(read.gold, row.gold);
        assert_eq!(read.suppression.hidden(), row.suppression.hidden());
        assert!(read.block_address);
    }

    #[test]
    fn block_scheme_addresses_are_numbered_in_areas_without_a_street() {
        assert!(is_block_address(&address(None, &["5丁目"])));
        assert!(!is_block_address(&address(Some("King Street"), &["Annex"])));
        assert!(!is_block_address(&address(None, &[])));
    }

    #[test]
    fn stated_areas_chain_into_one_field() {
        let address = AddressComponents {
            block_number_len: None,
            areas: vec!["西区".into(), "みなとみらい".into(), "3丁目".into()],
            number: "3-1".into(),
            street: None,
            place: None,
            unit: None,
            locality: Some("横浜市".into()),
            region: Some("神奈川県".into()),
            postcode: None,
            country: None,
        };
        let mut chains = std::collections::BTreeSet::new();
        let mut random = SplitMix64(3);
        for _ in 0..40 {
            let chain = chained_areas(&address, &mut random).expect("chain");
            chains.insert(chain.words.join(" "));
        }
        assert_eq!(
            chains.into_iter().collect::<Vec<_>>(),
            [
                "横浜市西区みなとみらい3丁目",
                "神奈川県横浜市西区みなとみらい3丁目"
            ]
        );
        let latin = AddressComponents {
            areas: vec!["Liberty Village".into()],
            locality: Some("Toronto".into()),
            region: None,
            ..address.clone()
        };
        assert_eq!(
            chained_areas(&latin, &mut random).expect("chain").words,
            ["toronto", "liberty", "village"]
        );
        let alone = AddressComponents {
            areas: Vec::new(),
            region: None,
            ..address
        };
        assert!(chained_areas(&alone, &mut random).is_none());
    }

    #[test]
    fn numbers_are_written_in_numeral_ideographs_digit_by_digit() {
        assert_eq!(in_numerals("10-8"), "一零-八");
        assert_eq!(in_numerals("3丁目"), "三丁目");
        assert!(in_numerals("205").chars().all(is_numeral));
    }

    #[test]
    fn typos_are_one_edit_inside_long_words() {
        let mut random = SplitMix64(7);
        for _ in 0..50 {
            let typo = typo("toronto", &mut random);
            assert!(typo.starts_with('t') && typo.ends_with('o'), "{typo}");
            assert!(typo.chars().count().abs_diff(7) <= 1);
        }
        assert_eq!(typo("670", &mut random), "670");
        assert_eq!(typo("on", &mut random), "on");
    }

    #[test]
    fn the_model_learns_a_toy_language() {
        use Label::*;
        let entry = Entry::counted(10);
        let dictionaries = Dictionaries::from_entries([
            (Field::Locality, "toronto", entry),
            (Field::Street, "king street", entry),
        ]);
        let tagger = LatticeTagger::new(dictionaries, Weights::zero());
        let row = |text: &str, gold: Vec<Label>| Row {
            tokens: Tokens::new(text),
            gold,
            free: Vec::new(),
            country: None,
            suppression: Suppression::default(),
            block_address: false,
        };
        let rows = [
            row(
                "670 king street toronto",
                vec![HouseNumber, Street, Street, Locality],
            ),
            row(
                "toronto 12 king street",
                vec![Locality, HouseNumber, Street, Street],
            ),
            row("9 king street", vec![HouseNumber, Street, Street]),
        ];
        let mut model = Model::from_weights(Weights::zero());
        for _ in 0..10 {
            for row in &rows {
                model.learn(
                    &TrainingLattice::for_training(&tagger, &row.tokens, &row.suppression),
                    &row.gold,
                    &[],
                    None,
                );
            }
        }
        let mut tally = Tally::default();
        tally.add(&tagger, &model.averaged(), &rows);
        let accuracy = tally.accuracy();
        assert_eq!(accuracy.rows, 1.0, "{accuracy:?}");
    }

    #[test]
    fn the_shuffle_reads_every_row_exactly_once() {
        for len in [0, 1, 7, SHUFFLE_WINDOW, SHUFFLE_WINDOW + 4_321] {
            let mut order = shuffled_order(len, &mut SplitMix64(len as u64));
            order.sort_unstable();
            assert!(order.into_iter().eq(0..len as u32), "every row once");
        }
    }

    #[test]
    fn lattices_read_back_from_scratch_equal_those_kept_in_memory() {
        let entry = |country| Entry {
            count: 10,
            country: CountryCode::parse(country),
            levels: 0,
        };
        let dictionaries = Dictionaries::from_entries([
            (Field::Locality, "toronto", entry("CA")),
            (Field::Street, "king street", entry("CA")),
            (Field::Region, "ontario", entry("CA")),
        ])
        .with_areas(&[("toronto", &[7]), ("ontario", &[3])], &[(7, 3)]);
        let tagger = LatticeTagger::new(dictionaries, Weights::zero());
        let rows = [
            "670 King Street West, Toronto, ON M5V 1M9",
            "Kign Stret 12 Torono",
            "東京都千代田区丸の内2-7-2",
            "toronto",
        ]
        .into_iter()
        .map(|text| {
            let tokens = Tokens::new(text);
            Learned {
                gold: vec![Label::Other; tokens.len()],
                free: Vec::new(),
                country: None,
                lattice: TrainingLattice::for_training(&tagger, &tokens, &Suppression::default()),
            }
        })
        .collect::<Vec<_>>();
        let dir = TempDir::new("lattices");
        let scratch = Scratch::create(dir.join("scratch")).expect("scratch");
        let mut resident_weights = None;
        let first_row_and_slots =
            rows[0].clone().resident_bytes() + (rows.len() - 1) * std::mem::size_of::<Learned>();
        for (budget, limit, in_memory) in [
            (MemoryBudget::unlimited(), usize::MAX, true),
            (MemoryBudget::new(1), 1, false),
            (MemoryBudget::unlimited(), first_row_and_slots, false),
        ] {
            let mut cache = LatticeCache::new(&scratch, &budget, limit, rows.len());
            for row in &rows {
                cache.push(row.clone()).expect("push");
            }
            let cache = cache.finish().expect("finish");
            assert_eq!(matches!(cache, Lattices::Memory(..)), in_memory);
            assert_eq!(cache.len(), rows.len());
            for index in [2, 0, 3, 1] {
                cache
                    .visit(index, |row| assert_eq!(row, &rows[index]))
                    .expect("visit");
            }
            let (weights, _) = cache.learn(0, &|| Ok(())).expect("learn shard");
            let bytes = weights.to_bytes();
            if let Some(expected) = &resident_weights {
                assert_eq!(&bytes, expected);
            } else {
                resident_weights = Some(bytes);
            }
        }
    }

    #[test]
    fn lattices_spill_later_shards_at_the_shared_training_ceiling() {
        let dir = TempDir::new("lattice-ceiling");
        let scratch = Scratch::create(dir.join("scratch")).expect("scratch");
        let tagger = LatticeTagger::new(Dictionaries::empty(), Weights::zero());
        let tokens = Tokens::new("670 King Street");
        let row = Learned {
            gold: vec![Label::HouseNumber, Label::Street, Label::Street],
            free: Vec::new(),
            country: None,
            lattice: TrainingLattice::for_training(&tagger, &tokens, &Suppression::default()),
        };
        let budget = MemoryBudget::unlimited();
        let resident = row.clone();
        let limit = resident.resident_bytes();
        let mut first = LatticeCache::new(&scratch, &budget, limit, 1);
        let mut later = LatticeCache::new(&scratch, &budget, limit, 1);
        first.push(resident).expect("cache first shard");
        later.push(row.clone()).expect("write second shard");
        let first = first.finish().expect("first shard");
        let later = later.finish().expect("second shard");
        assert!(matches!(first, Lattices::Memory(..)));
        assert!(matches!(later, Lattices::File(..)));
        later
            .visit(0, |found| assert_eq!(found, &row))
            .expect("read the spill");
        assert_eq!(budget.used(), limit);
        drop(first);
        assert_eq!(budget.used(), 0);
    }
}
