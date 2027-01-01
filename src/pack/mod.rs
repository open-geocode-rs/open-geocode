use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, VecDeque},
    fs,
    io::{BufRead, BufReader},
    ops::{Deref, DerefMut},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use crate::builder::osm::areas;
use crate::error::{Error, IoPathExt, Result};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::country::CountryCode;
use crate::geo::Extent;
use crate::{
    container::{self, Container},
    context::TupleWriter,
    enclosing::AreaTags,
    extsort::{CheckpointDirectory, Scratch, ScratchFile},
    feature_properties::ContextArea,
    memory::{MAX_DERIVED_BUDGET_BYTES, MemoryBudget},
    parse::lattice::dictionary::{Builder, RecordNames},
    record::chain::{ChainTown, Covering, name_chain},
    record::labels,
    record::{
        InterpolationRecord, Layer, PlaceLayer, Prominence, Record, RejectedRecord, StreetRecord,
        place_rank,
    },
    text_index::PostcodeAreas,
};
use records::ContextRef;

pub use crate::{
    record::context::{AdminContextTuple, RecordContext},
    records::{ContextRecord, Point, PointPrecision, Source, Summary},
};

pub use crate::record::RowIndex;

pub mod context;
pub mod context_postings;
pub mod enclosing;
#[cfg(test)]
pub(crate) mod fixture;
pub mod ids;
pub(crate) mod lookup_tables;
pub mod places;
mod publication;
pub mod records;
pub mod spatial_index;
mod street_names;
pub mod text_index;
pub(crate) mod tiger;
pub(crate) use publication::generation_root;
pub use publication::{resolve_pack_path, unpublished_generations};

pub const PACK_FILE: &str = "pack.ogp";
pub const AUDIT_DIR: &str = "audit";
pub const REJECTIONS_FILE: &str = "rejections.jsonl";
pub const BUILD_REPORT_FILE: &str = "build-report.json";
pub const MIN_PACK_SCHEMA_VERSION: u32 = PACK_SCHEMA_VERSION;
pub const PACK_SCHEMA_VERSION: u32 = 17;

pub(crate) const OVERTURE_NOTICES_SECTION: &str = "overture/notices";
const MANIFEST_SECTION: &str = "manifest";
const MANIFEST_VERSION: u32 = 1;
const POSTCODE_ADDRESSES_SECTION: &str = "postcode_addresses";
const POSTCODE_ADDRESSES_VERSION: u32 = 1;
const COUNTRY_CODES_SECTION: &str = "country_codes";
const COUNTRY_CODES_VERSION: u32 = 1;
const SUBDIVISION_CODES_SECTION: &str = "subdivision_codes";
const SUBDIVISION_CODES_VERSION: u32 = 1;
const CENSUS_CODES_SECTION: &str = "census_codes";
const CENSUS_CODES_VERSION: u32 = 1;
const PLATE_CODES_SECTION: &str = "plate_codes";
const PLATE_CODES_VERSION: u32 = 1;
const DEFAULT_LANGUAGES_SECTION: &str = "default_languages";
const DEFAULT_LANGUAGES_VERSION: u32 = 1;
const LANGUAGE_NAMES_SECTION: &str = "language_names";
const SETTLEMENT_NAMES_SECTION: &str = "settlement_names";
const SETTLEMENT_NAMES_VERSION: u32 = 1;
const LANGUAGE_NAMES_VERSION: u32 = 1;
const EXTENTS_SECTION: &str = "extents";
const EXTENTS_VERSION: u32 = 1;
const TOWN_RANKS_SECTION: &str = "town_ranks";
const TOWN_RANKS_VERSION: u32 = 1;
const TIMEZONES_SECTION: &str = "timezones";
const TIMEZONES_VERSION: u32 = 1;
const SCRATCH_DIR: &str = ".scratch";
const DEFAULT_TEXT_INDEX_MEMORY_BYTES: usize = 1 << 30;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Manifest {
    pub schema_version: u32,
    pub crate_version: String,
    pub built_at_unix: u64,
    pub record_count: u64,
    pub layer_counts: BTreeMap<String, u64>,
    pub string_count: u64,
    pub context_tuple_count: u64,
    pub text_document_count: u64,
    pub spatial: SpatialManifest,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SpatialManifest {
    pub point_count: u64,
    pub line_count: u64,
    pub block_count: u64,
    pub context_point_count: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PostcodeAddresses(BTreeMap<Option<CountryCode>, u64>);

const POSTCODE_ADDRESSES_ENTRY_BYTES: usize = 10;

impl PostcodeAddresses {
    fn add(&mut self, country: Option<CountryCode>, addresses: u64) {
        *self.0.entry(country).or_default() += addresses;
    }

    pub fn of(&self, country: Option<CountryCode>) -> u64 {
        self.0.get(&country).copied().unwrap_or_default()
    }

    pub fn countries(&self) -> impl Iterator<Item = CountryCode> + '_ {
        self.0.keys().flatten().copied()
    }

    fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(self.0.len() * POSTCODE_ADDRESSES_ENTRY_BYTES);
        for (country, addresses) in &self.0 {
            bytes.extend_from_slice(&country.map_or(0, CountryCode::to_u16).to_le_bytes());
            bytes.extend_from_slice(&addresses.to_le_bytes());
        }
        bytes
    }

    fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if !bytes.len().is_multiple_of(POSTCODE_ADDRESSES_ENTRY_BYTES) {
            return Err(Error::Decode("postcode address counts are truncated"));
        }
        let mut counts = BTreeMap::new();
        for entry in bytes.as_chunks::<POSTCODE_ADDRESSES_ENTRY_BYTES>().0 {
            let [low, high, addresses @ ..] = *entry;
            let country = match u16::from_le_bytes([low, high]) {
                0 => None,
                code => Some(CountryCode::from_u16(code).ok_or(Error::Decode(
                    "postcode address country is not a country code",
                ))?),
            };
            counts.insert(country, u64::from_le_bytes(addresses));
        }
        Ok(Self(counts))
    }
}

const COUNTRY_CODES_ENTRY_BYTES: usize = 10;

fn country_codes_to_bytes(codes: &HashMap<RowIndex, CountryCode>) -> Vec<u8> {
    let mut sorted = codes.iter().collect::<Vec<_>>();
    sorted.sort_unstable();
    let mut bytes = Vec::with_capacity(sorted.len() * COUNTRY_CODES_ENTRY_BYTES);
    for (record_id, code) in sorted {
        bytes.extend_from_slice(&record_id.to_le_bytes());
        bytes.extend_from_slice(&code.to_u16().to_le_bytes());
    }
    bytes
}

fn country_codes_from_bytes(bytes: &[u8]) -> Result<HashMap<RowIndex, CountryCode>> {
    if !bytes.len().is_multiple_of(COUNTRY_CODES_ENTRY_BYTES) {
        return Err(Error::Decode("country codes are truncated"));
    }
    bytes
        .as_chunks::<COUNTRY_CODES_ENTRY_BYTES>()
        .0
        .iter()
        .map(|&entry| {
            let [record_id @ .., low, high] = entry;
            let code = CountryCode::from_u16(u16::from_le_bytes([low, high]))
                .ok_or(Error::Decode("country record's code is not a country code"))?;
            Ok((RowIndex::from_le_bytes(record_id), code))
        })
        .collect()
}

fn area_codes_to_bytes(codes: &HashMap<RowIndex, String>) -> Vec<u8> {
    let mut sorted = codes
        .iter()
        .filter(|(_, code)| u8::try_from(code.len()).is_ok())
        .collect::<Vec<_>>();
    sorted.sort_unstable();
    let mut bytes = Vec::new();
    for (record_id, code) in sorted {
        bytes.extend_from_slice(&record_id.to_le_bytes());
        bytes.push(u8::try_from(code.len()).expect("filtered to fit"));
        bytes.extend_from_slice(code.as_bytes());
    }
    bytes
}

fn area_codes_from_bytes(mut bytes: &[u8]) -> Result<HashMap<RowIndex, String>> {
    let truncated = || Error::Decode("area codes are truncated");
    let mut codes = HashMap::new();
    while !bytes.is_empty() {
        let (record_id, rest) = bytes.split_first_chunk().ok_or_else(truncated)?;
        let (&length, rest) = rest.split_first().ok_or_else(truncated)?;
        let (code, rest) = rest
            .split_at_checked(usize::from(length))
            .ok_or_else(truncated)?;
        let code =
            std::str::from_utf8(code).map_err(|_| Error::Decode("an area code is not text"))?;
        codes.insert(RowIndex::from_le_bytes(*record_id), code.to_string());
        bytes = rest;
    }
    Ok(codes)
}

pub type LanguageNames = Vec<(String, String)>;

fn language_names_to_bytes(names: &HashMap<RowIndex, LanguageNames>) -> Vec<u8> {
    let fits = |(code, name): &&(String, String)| {
        u8::try_from(code.len()).is_ok() && u16::try_from(name.len()).is_ok()
    };
    let mut sorted = names.iter().collect::<Vec<_>>();
    sorted.sort_unstable_by_key(|(record_id, _)| **record_id);
    let mut bytes = Vec::new();
    for (record_id, names) in sorted {
        let kept = names
            .iter()
            .filter(fits)
            .take(usize::from(u16::MAX))
            .collect::<Vec<_>>();
        if kept.is_empty() {
            continue;
        }
        bytes.extend_from_slice(&record_id.to_le_bytes());
        let count = u16::try_from(kept.len()).expect("taken to fit");
        bytes.extend_from_slice(&count.to_le_bytes());
        for (code, name) in kept {
            bytes.push(u8::try_from(code.len()).expect("filtered to fit"));
            bytes.extend_from_slice(code.as_bytes());
            let length = u16::try_from(name.len()).expect("filtered to fit");
            bytes.extend_from_slice(&length.to_le_bytes());
            bytes.extend_from_slice(name.as_bytes());
        }
    }
    bytes
}

fn language_names_from_bytes(mut bytes: &[u8]) -> Result<HashMap<RowIndex, LanguageNames>> {
    let truncated = || Error::Decode("language names are truncated");
    let text = |bytes: &[u8]| {
        std::str::from_utf8(bytes)
            .map(str::to_string)
            .map_err(|_| Error::Decode("a language name is not text"))
    };
    let mut all = HashMap::new();
    while !bytes.is_empty() {
        let (record_id, rest) = bytes.split_first_chunk().ok_or_else(truncated)?;
        let (count, mut rest) = rest.split_first_chunk().ok_or_else(truncated)?;
        let count = u16::from_le_bytes(*count);
        let mut names = Vec::with_capacity(usize::from(count));
        for _ in 0..count {
            let (&length, after) = rest.split_first().ok_or_else(truncated)?;
            let (code, after) = after
                .split_at_checked(usize::from(length))
                .ok_or_else(truncated)?;
            let (length, after) = after.split_first_chunk().ok_or_else(truncated)?;
            let length = u16::from_le_bytes(*length);
            let (name, after) = after
                .split_at_checked(usize::from(length))
                .ok_or_else(truncated)?;
            names.push((text(code)?, text(name)?));
            rest = after;
        }
        all.insert(RowIndex::from_le_bytes(*record_id), names);
        bytes = rest;
    }
    Ok(all)
}

const EXTENT_ENTRY_BYTES: usize = 24;

fn extents_to_bytes(mut extents: Vec<(RowIndex, Extent)>) -> Vec<u8> {
    extents.sort_unstable();
    extents.dedup_by_key(|(record_id, _)| *record_id);
    let mut bytes = Vec::with_capacity(extents.len() * EXTENT_ENTRY_BYTES);
    for (record_id, extent) in extents {
        bytes.extend_from_slice(&record_id.to_le_bytes());
        for side in extent.sides() {
            bytes.extend_from_slice(&side.to_le_bytes());
        }
    }
    bytes
}

#[derive(Debug, Default)]
struct Extents(Option<container::Bytes>);

impl Extents {
    fn open(bytes: container::Bytes) -> Result<Self> {
        let (entries, rest) = bytes.as_chunks::<EXTENT_ENTRY_BYTES>();
        if !rest.is_empty() {
            return Err(Error::Decode("area extents are truncated"));
        }
        if !entries.is_sorted_by(|left, right| leading_id(left) < leading_id(right)) {
            return Err(Error::Decode("area extents are out of order"));
        }
        Ok(Self(Some(bytes)))
    }

    fn get(&self, record_id: RowIndex) -> Option<Extent> {
        let entries = self.0.as_ref()?.as_chunks::<EXTENT_ENTRY_BYTES>().0;
        let at = entries.binary_search_by_key(&record_id, leading_id).ok()?;
        let entry = &entries[at];
        Some(Extent::from_sides(std::array::from_fn(|index| {
            let from = 8 + 4 * index;
            i32::from_le_bytes(entry[from..from + 4].try_into().expect("four bytes"))
        })))
    }
}

const TOWN_RANK_BYTES: usize = 9;

fn town_ranks_to_bytes(mut ranks: Vec<(RowIndex, u8)>) -> Vec<u8> {
    ranks.sort_unstable();
    ranks.dedup_by_key(|(record_id, _)| *record_id);
    let mut bytes = Vec::with_capacity(ranks.len() * TOWN_RANK_BYTES);
    for (record_id, rank) in ranks {
        bytes.extend_from_slice(&record_id.to_le_bytes());
        bytes.push(rank);
    }
    bytes
}

#[derive(Debug, Default)]
struct TownRanks(Option<container::Bytes>);

impl TownRanks {
    fn open(bytes: container::Bytes) -> Result<Self> {
        let (entries, rest) = bytes.as_chunks::<TOWN_RANK_BYTES>();
        if !rest.is_empty() {
            return Err(Error::Decode("town ranks are truncated"));
        }
        if !entries.is_sorted_by(|left, right| leading_id(left) < leading_id(right)) {
            return Err(Error::Decode("town ranks are out of order"));
        }
        Ok(Self(Some(bytes)))
    }

    fn get(&self, record_id: RowIndex) -> Option<u8> {
        let entries = self.0.as_ref()?.as_chunks::<TOWN_RANK_BYTES>().0;
        let at = entries.binary_search_by_key(&record_id, leading_id).ok()?;
        entries[at].last().copied()
    }
}

const AREA_ZONE_BYTES: usize = 10;

fn timezones_to_bytes(names: &[String], mut areas: Vec<(RowIndex, u16)>) -> Result<Vec<u8>> {
    let count = u16::try_from(names.len())
        .map_err(|_| Error::Inconsistent("more timezones than the Pack names".into()))?;
    let mut bytes = count.to_le_bytes().to_vec();
    for name in names {
        let length = u8::try_from(name.len()).map_err(|_| {
            Error::Inconsistent(format!("timezone name {name:?} is longer than 255 bytes"))
        })?;
        bytes.push(length);
        bytes.extend_from_slice(name.as_bytes());
    }
    areas.sort_unstable();
    areas.dedup_by_key(|(record_id, _)| *record_id);
    for (record_id, zone) in areas {
        if zone >= count {
            return Err(Error::Inconsistent(format!(
                "area record {record_id} lies in timezone {zone} of {count}"
            )));
        }
        bytes.extend_from_slice(&record_id.to_le_bytes());
        bytes.extend_from_slice(&zone.to_le_bytes());
    }
    Ok(bytes)
}

#[derive(Debug, Default)]
struct Timezones {
    names: Vec<String>,
    areas: Option<(container::Bytes, usize)>,
}

impl Timezones {
    fn open(bytes: container::Bytes) -> Result<Self> {
        let truncated = || Error::Decode("timezones are truncated");
        let (count, mut rest) = bytes.split_first_chunk().ok_or_else(truncated)?;
        let count = u16::from_le_bytes(*count);
        let mut names = Vec::with_capacity(usize::from(count));
        for _ in 0..count {
            let (&length, after) = rest.split_first().ok_or_else(truncated)?;
            let (name, after) = after
                .split_at_checked(usize::from(length))
                .ok_or_else(truncated)?;
            let name = std::str::from_utf8(name)
                .map_err(|_| Error::Decode("a timezone name is not text"))?;
            names.push(name.to_string());
            rest = after;
        }
        let (entries, cut) = rest.as_chunks::<AREA_ZONE_BYTES>();
        if !cut.is_empty() {
            return Err(truncated());
        }
        if !entries.is_sorted_by(|left, right| leading_id(left) < leading_id(right)) {
            return Err(Error::Decode("area timezones are out of order"));
        }
        if entries.iter().any(|entry| zone_of(entry) >= count) {
            return Err(Error::Decode(
                "an area lies in a timezone the Pack does not name",
            ));
        }
        let areas_at = bytes.len() - rest.len();
        Ok(Self {
            names,
            areas: Some((bytes, areas_at)),
        })
    }

    fn of_area(&self, record_id: RowIndex) -> Option<u16> {
        let (bytes, at) = self.areas.as_ref()?;
        let entries = bytes[*at..].as_chunks::<AREA_ZONE_BYTES>().0;
        let found = entries.binary_search_by_key(&record_id, leading_id).ok()?;
        Some(zone_of(&entries[found]))
    }
}

fn leading_id<const N: usize>(entry: &[u8; N]) -> RowIndex {
    RowIndex::from_le_bytes(
        *entry
            .first_chunk()
            .expect("an entry starts with its record id"),
    )
}

fn zone_of(entry: &[u8; AREA_ZONE_BYTES]) -> u16 {
    u16::from_le_bytes([entry[8], entry[9]])
}

#[derive(Debug, Clone)]
pub struct WriterOptions {
    pub memory: Arc<MemoryBudget>,
    pub text_index_memory_bytes: usize,
    pub sorter_bytes: usize,
}

impl Default for WriterOptions {
    fn default() -> Self {
        Self {
            memory: MemoryBudget::unlimited(),
            text_index_memory_bytes: DEFAULT_TEXT_INDEX_MEMORY_BYTES,
            sorter_bytes: MAX_DERIVED_BUDGET_BYTES,
        }
    }
}

fn indexed_area_names<'a>(
    context: &RecordContext,
    names: &'a HashMap<RowIndex, Vec<String>>,
) -> impl Iterator<Item = &'a str> {
    let tuple = &context.admin_context;
    let large = [tuple.country_record_id(), tuple.place_record_id()];
    context
        .admin_context
        .parent_record_ids()
        .filter_map(move |id| {
            let names = names.get(&id)?;
            Some(if large.contains(&Some(id)) {
                &names[..names.len().min(1)]
            } else {
                &names[..]
            })
        })
        .flatten()
        .map(String::as_str)
}

#[derive(Debug)]
struct AreaZones {
    names: Vec<String>,
    areas: Vec<(RowIndex, u16)>,
}

#[derive(Debug)]
pub struct Writer {
    scratch: Arc<Scratch>,
    pub(crate) memory: Arc<MemoryBudget>,
    pub(crate) sorter_bytes: usize,
    records: records::Writer,
    contexts: TupleWriter,
    text: text_index::Writer,
    spatial: spatial_index::Writer,
    layer_counts: BTreeMap<Layer, u64>,
    context_names: Arc<HashMap<RowIndex, Vec<String>>>,
    country_codes: Arc<HashMap<RowIndex, CountryCode>>,
    territories: Arc<HashMap<RowIndex, CountryCode>>,
    subdivision_codes: HashMap<RowIndex, String>,
    plate_codes: HashMap<RowIndex, String>,
    census_codes: HashMap<RowIndex, String>,
    default_languages: HashMap<RowIndex, String>,
    language_names: HashMap<RowIndex, LanguageNames>,
    settlement_names: HashMap<RowIndex, LanguageNames>,
    street_names: street_names::Writer,
    town_ranks: Vec<(RowIndex, u8)>,
    extents: Vec<(RowIndex, Extent)>,
    timezones: Option<AreaZones>,
    postcode_areas: Arc<PostcodeAreas>,
    postcode_addresses: PostcodeAddresses,
    dictionaries: Builder,
    generation: PathBuf,
}

#[derive(Debug)]
pub struct SealedPack {
    generation: PathBuf,
    manifest: Manifest,
    bytes: u64,
    sections: container::State,
    text: Option<Merging>,
}

#[derive(Debug)]
pub struct Generation {
    destination: PathBuf,
    path: PathBuf,
    keep: bool,
    scratch: Option<Arc<Scratch>>,
}

pub const SCRATCH_POINTER_FILE: &str = "scratch";

impl Generation {
    pub fn create(destination: impl AsRef<Path>) -> Result<Self> {
        let destination = destination.as_ref().to_path_buf();
        Ok(Self {
            path: publication::create_generation(&destination)?,
            destination,
            keep: false,
            scratch: None,
        })
    }

    pub fn reopen(destination: impl AsRef<Path>, path: impl AsRef<Path>) -> Self {
        Self {
            destination: destination.as_ref().to_path_buf(),
            path: path.as_ref().to_path_buf(),
            keep: false,
            scratch: None,
        }
    }

    pub fn create_scratch(
        &mut self,
        scratch_dir: Option<&Path>,
        budget: Option<u64>,
    ) -> Result<Arc<Scratch>> {
        let scratch = Scratch::create(self.scratch_path(scratch_dir))?;
        scratch.set_budget(budget);
        self.scratch = Some(Arc::clone(&scratch));
        Ok(scratch)
    }

    pub fn scratch_path(&self, scratch_dir: Option<&Path>) -> PathBuf {
        scratch_dir.map_or_else(
            || self.path.join(SCRATCH_DIR),
            |dir| dir.join(self.path.file_name().expect("generation name")),
        )
    }

    pub fn attach(&mut self, scratch: &Arc<Scratch>) {
        self.scratch = Some(Arc::clone(scratch));
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn destination(&self) -> &Path {
        &self.destination
    }
}

impl Drop for Generation {
    fn drop(&mut self) {
        let resumable = self
            .scratch
            .as_ref()
            .is_some_and(|scratch| scratch.resumable());
        if !self.keep && !resumable {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

#[derive(Debug)]
pub struct InGeneration<T> {
    contents: T,
    generation: Generation,
}

impl<T> InGeneration<T> {
    pub fn new(generation: Generation, contents: T) -> Self {
        Self {
            contents,
            generation,
        }
    }

    pub fn split_mut(&mut self) -> (&mut T, &Generation) {
        (&mut self.contents, &self.generation)
    }

    pub fn map<U>(self, change: impl FnOnce(T, &Path) -> Result<U>) -> Result<InGeneration<U>> {
        let Self {
            contents,
            generation,
        } = self;
        let contents = change(contents, &generation.path)?;
        Ok(InGeneration {
            contents,
            generation,
        })
    }

    pub fn publish_as(self, manifest: &Manifest) -> Result<()> {
        let Self {
            contents,
            mut generation,
        } = self;
        drop(contents);
        publication::publish(
            &generation.destination,
            &generation.path,
            manifest,
            &mut generation.keep,
        )
    }
}

impl<T> Deref for InGeneration<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.contents
    }
}

impl<T> DerefMut for InGeneration<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.contents
    }
}

impl InGeneration<Writer> {
    pub fn write(
        self,
        record: &Record,
        context: Option<RecordContext>,
    ) -> Result<(Self, RowIndex)> {
        let first = self.record_count();
        let batch = self.preparer().prepare(vec![(record.clone(), context)])?;
        let writer = self.map(|writer, _| writer.commit(batch))?;
        Ok((writer, first))
    }

    pub fn seal(self) -> Result<(InGeneration<SealedPack>, BuildStats)> {
        use crate::builder::osm::areas::runtime;

        let mut stats = BuildStats::default();
        let sealed = self.map(|writer, _| {
            let mut sealing = writer.into_sealing()?;
            while sealing.seal_part()?.is_some() {}
            let (mut sealed, mut sealed_stats) = sealing.finish()?;
            let mut sections = vec![NewSection {
                name: runtime::SECTION.into(),
                version: runtime::VERSION,
                content: Content::Bytes(runtime::EMPTY.to_vec()),
            }];
            let mut merged = None;
            if let Some(text) = sealed.take_text() {
                let text = text.into_merged()?;
                sections.extend(text.sections);
                sealed_stats.text_index_bytes = text.bytes;
                merged = Some(text.files);
            }
            sealed.add_sections(sections)?;
            if let Some(merged) = merged {
                merged.remove()?;
            }
            sealed_stats.sections = sealed.section_bytes();
            sealed_stats.bytes = sealed.bytes();
            stats = sealed_stats;
            Ok(sealed)
        })?;
        Ok((sealed, stats))
    }
}

impl InGeneration<SealedPack> {
    pub fn publish(self) -> Result<Manifest> {
        let manifest = self.manifest.clone();
        self.publish_as(&manifest)?;
        Ok(manifest)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct BuildStats {
    pub bytes: u64,
    pub sections: BTreeMap<String, u64>,
    pub text_index_bytes: u64,
}

impl Writer {
    pub fn create(destination: impl AsRef<Path>) -> Result<InGeneration<Self>> {
        Self::create_with(destination, &WriterOptions::default())
    }

    pub fn create_with(
        destination: impl AsRef<Path>,
        options: &WriterOptions,
    ) -> Result<InGeneration<Self>> {
        let mut generation = Generation::create(destination)?;
        let scratch = generation.create_scratch(None, None)?;
        let writer = Self::create_in(&generation.path, scratch, options)?;
        Ok(InGeneration::new(generation, writer))
    }

    pub fn create_in(
        generation: &Path,
        scratch: Arc<Scratch>,
        options: &WriterOptions,
    ) -> Result<Self> {
        Ok(Self {
            records: records::Writer::create(&scratch, &options.memory)?,
            contexts: TupleWriter::default(),
            text: text_index::Writer::create(
                &scratch,
                &options.memory,
                options.text_index_memory_bytes,
            )?,
            spatial: spatial_index::Writer::new(&scratch)?,
            street_names: street_names::Writer::new(&scratch)?,
            dictionaries: Builder::new(&scratch, &options.memory, options.sorter_bytes),
            scratch,
            memory: Arc::clone(&options.memory),
            sorter_bytes: options.sorter_bytes,
            generation: generation.to_path_buf(),
            layer_counts: BTreeMap::new(),
            context_names: Arc::default(),
            country_codes: Arc::default(),
            territories: Arc::default(),
            subdivision_codes: HashMap::new(),
            plate_codes: HashMap::new(),
            census_codes: HashMap::new(),
            default_languages: HashMap::new(),
            language_names: HashMap::new(),
            settlement_names: HashMap::new(),
            town_ranks: Vec::new(),
            extents: Vec::new(),
            timezones: None,
            postcode_areas: Arc::default(),
            postcode_addresses: PostcodeAddresses::default(),
        })
    }

    pub fn scratch(&self) -> &Arc<Scratch> {
        &self.scratch
    }

    pub fn generation(&self) -> &Path {
        &self.generation
    }

    pub fn record_count(&self) -> u64 {
        self.records.record_count()
    }

    pub fn set_context_names(&mut self, names: HashMap<RowIndex, Vec<String>>) {
        self.context_names = Arc::new(names);
    }

    pub fn set_area_tags(&mut self, tags: BTreeMap<RowIndex, AreaTags>) {
        self.territories = Arc::new(
            tags.iter()
                .filter_map(|(area, tags)| Some((*area, tags.territory?)))
                .collect(),
        );
        self.contexts.set_area_tags(tags);
    }

    pub fn set_country_codes(&mut self, codes: HashMap<RowIndex, CountryCode>) {
        self.country_codes = Arc::new(codes.clone());
        self.dictionaries.set_country_codes(codes);
    }

    pub fn set_dataset_meta(&mut self, meta: BTreeMap<String, crate::record::DatasetMeta>) {
        self.records.set_dataset_meta(meta);
    }

    pub fn set_subdivision_codes(&mut self, codes: HashMap<RowIndex, String>) {
        self.subdivision_codes = codes;
    }

    pub(crate) fn set_census_codes(&mut self, codes: HashMap<RowIndex, String>) {
        self.census_codes = codes;
    }

    pub fn set_plate_codes(&mut self, codes: HashMap<RowIndex, String>) {
        self.plate_codes = codes;
    }

    pub fn set_default_languages(&mut self, languages: HashMap<RowIndex, String>) {
        self.default_languages = languages;
    }

    pub fn set_language_names(&mut self, names: HashMap<RowIndex, LanguageNames>) {
        self.language_names = names;
    }

    pub fn set_settlement_names(&mut self, names: HashMap<RowIndex, LanguageNames>) {
        self.settlement_names = names;
    }

    pub(crate) fn set_town_ranks(&mut self, ranks: Vec<(RowIndex, u8)>) {
        self.town_ranks = ranks;
    }

    pub fn set_extents(&mut self, extents: Vec<(RowIndex, Extent)>) {
        self.extents = extents;
    }

    pub fn set_timezones(&mut self, names: Vec<String>, areas: Vec<(RowIndex, u16)>) {
        self.timezones = Some(AreaZones { names, areas });
    }

    pub fn set_region_groups(&mut self, groups: HashMap<RowIndex, Vec<RowIndex>>) {
        self.dictionaries.set_region_groups(groups);
    }

    pub fn set_postcode_areas(&mut self, areas: PostcodeAreas) {
        self.postcode_areas = Arc::new(areas);
    }

    pub fn preparer(&self) -> BatchPreparer {
        BatchPreparer {
            next: self.records.record_count(),
            fields: self.text.fields(),
            context_names: Arc::clone(&self.context_names),
            country_codes: Arc::clone(&self.country_codes),
            territories: Arc::clone(&self.territories),
            postcode_areas: Arc::clone(&self.postcode_areas),
            parcels: Arc::from(self.records.parcel_datasets()),
        }
    }

    pub fn commit(self, batch: PreparedBatch) -> Result<Self> {
        self.commit_stream(std::iter::once(Ok(batch)), |_| Ok(()))
    }

    pub(crate) fn commit_stream(
        mut self,
        batches: impl IntoIterator<Item = Result<PreparedBatch>>,
        mut committed: impl FnMut(u64) -> Result<()>,
    ) -> Result<Self> {
        const IN_FLIGHT: usize = 2;

        struct PlacedRecord {
            record: Record,
            context: Option<RecordContext>,
        }

        struct PlacedBatch {
            records: Vec<PlacedRecord>,
        }

        struct NamedBatch {
            first: RowIndex,
            names: Vec<Option<RecordNames>>,
            placed: Arc<PlacedBatch>,
        }

        struct Commit {
            records: u64,
            stored: Result<()>,
        }

        let Self {
            records,
            contexts,
            text,
            spatial,
            layer_counts,
            street_names,
            postcode_addresses,
            dictionaries,
            ..
        } = &mut self;
        let stopped =
            || Error::Inconsistent("a commit worker stopped before its batch ended".into());
        let parallel_text = rayon::current_thread_index().is_none();
        std::thread::scope(|scope| -> Result<()> {
            let (to_named, named_batches) = std::sync::mpsc::sync_channel::<NamedBatch>(1);
            let (to_index, text_batches) =
                std::sync::mpsc::sync_channel::<Vec<text_index::Prepared>>(1);
            let (report_named, named_done) = std::sync::mpsc::sync_channel(IN_FLIGHT);
            let (report_indexed, indexed_done) = std::sync::mpsc::sync_channel(IN_FLIGHT);
            let named = scope.spawn(move || {
                for NamedBatch {
                    first,
                    names,
                    placed,
                } in named_batches
                {
                    let result = names
                        .into_iter()
                        .zip(&placed.records)
                        .enumerate()
                        .try_for_each(|(offset, (names, placed))| {
                            let Some(names) = names else { return Ok(()) };
                            let context = placed
                                .context
                                .as_ref()
                                .filter(|context| !context.is_area_list());
                            if let Some(context) = context
                                && names.is_place()
                            {
                                dictionaries.add_place(first + offset as u64, context, &names);
                            }
                            dictionaries.add(names, context)
                        });
                    let failed = result.is_err();
                    if report_named.send(result).is_err() || failed {
                        break;
                    }
                }
            });
            let indexed = scope.spawn(move || {
                for documents in text_batches {
                    let result = text.add_batch(documents, parallel_text);
                    let failed = result.is_err();
                    if report_indexed.send(result).is_err() || failed {
                        break;
                    }
                }
            });
            let result = (|| {
                let mut finish = |commit: Commit| -> Result<()> {
                    named_done.recv().map_err(|_| stopped())??;
                    indexed_done.recv().map_err(|_| stopped())??;
                    commit.stored?;
                    committed(commit.records)
                };
                let mut pending = VecDeque::with_capacity(IN_FLIGHT);
                let mut batches = batches.into_iter();
                let input = loop {
                    if pending.len() == IN_FLIGHT {
                        finish(pending.pop_front().expect("full commit queue"))?;
                    }
                    let batch = match batches.next() {
                        Some(Ok(batch)) => batch,
                        Some(Err(error)) => break Err(error),
                        None => break Ok(()),
                    };
                    let first = records.record_count();
                    if batch.first != first {
                        break Err(Error::Inconsistent(format!(
                            "batch prepared for record {} was committed at record {first}",
                            batch.first
                        )));
                    }
                    let count = batch.records.len();
                    let mut placed = Vec::with_capacity(count);
                    let mut names = Vec::with_capacity(count);
                    let mut documents = Vec::with_capacity(count);
                    for prepared in batch.records {
                        placed.push(PlacedRecord {
                            record: prepared.record,
                            context: prepared.context,
                        });
                        names.push(prepared.names);
                        documents.push(prepared.document);
                    }
                    let placed = Arc::new(PlacedBatch { records: placed });
                    if to_named
                        .send(NamedBatch {
                            first,
                            names,
                            placed: Arc::clone(&placed),
                        })
                        .is_err()
                        || to_index.send(documents).is_err()
                    {
                        break Err(stopped());
                    }
                    let stored = placed.records.iter().enumerate().try_for_each(
                        |(offset, PlacedRecord { record, context })| {
                            let context = match context {
                                Some(context) => contexts.intern(context)?,
                                None => None,
                            };
                            records.write(record, context)?;
                            spatial.add(first + offset as u64, record)?;
                            street_names.add(first + offset as u64, record)?;
                            if let Record::Postcode(postcode) = record {
                                postcode_addresses
                                    .add(postcode.country, postcode.source.record_count);
                            }
                            *layer_counts.entry(record.layer()).or_default() += 1;
                            Ok(())
                        },
                    );
                    let failed = stored.is_err();
                    pending.push_back(Commit {
                        records: count as u64,
                        stored,
                    });
                    if failed {
                        break Ok(());
                    }
                };
                drop((to_named, to_index));
                pending.into_iter().try_for_each(finish)?;
                input
            })();
            drop((named_done, indexed_done));
            named
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
            indexed
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
            result
        })?;
        Ok(self)
    }

    pub fn into_sealing(self) -> Result<Sealing> {
        let Self {
            generation,
            scratch,
            records,
            contexts,
            mut text,
            spatial,
            layer_counts,
            context_names,
            country_codes,
            subdivision_codes,
            plate_codes,
            census_codes,
            default_languages,
            language_names,
            settlement_names,
            street_names,
            town_ranks,
            extents,
            timezones,
            postcode_addresses,
            dictionaries,
            ..
        } = self;
        let document_count = text.close()?;
        let text = Merging::start(text);
        let mut pack = container::Writer::create(generation.join(PACK_FILE))?;
        let counts = SealCounts {
            record_count: records.record_count(),
            string_count: records.string_count(),
            context_tuple_count: contexts.tuple_count(),
            layer_counts: layer_counts
                .iter()
                .map(|(layer, count)| (layer.as_str().to_string(), *count))
                .collect(),
            document_count,
            spatial: None,
        };
        let tuples = contexts.finish(&mut pack)?;
        dictionaries.finish(&mut pack, &context_names, &tuples)?;
        drop(tuples);
        drop(context_names);
        pack.add(
            POSTCODE_ADDRESSES_SECTION,
            POSTCODE_ADDRESSES_VERSION,
            &postcode_addresses.to_bytes(),
        )?;
        pack.add(
            COUNTRY_CODES_SECTION,
            COUNTRY_CODES_VERSION,
            &country_codes_to_bytes(&country_codes),
        )?;
        drop(country_codes);
        pack.add(
            SUBDIVISION_CODES_SECTION,
            SUBDIVISION_CODES_VERSION,
            &area_codes_to_bytes(&subdivision_codes),
        )?;
        drop(subdivision_codes);
        pack.add(
            PLATE_CODES_SECTION,
            PLATE_CODES_VERSION,
            &area_codes_to_bytes(&plate_codes),
        )?;
        drop(plate_codes);
        if !census_codes.is_empty() {
            pack.add(
                CENSUS_CODES_SECTION,
                CENSUS_CODES_VERSION,
                &area_codes_to_bytes(&census_codes),
            )?;
        }
        pack.add(
            DEFAULT_LANGUAGES_SECTION,
            DEFAULT_LANGUAGES_VERSION,
            &area_codes_to_bytes(&default_languages),
        )?;
        drop(default_languages);
        pack.add(
            LANGUAGE_NAMES_SECTION,
            LANGUAGE_NAMES_VERSION,
            &language_names_to_bytes(&language_names),
        )?;
        drop(language_names);
        if !settlement_names.is_empty() {
            pack.add(
                SETTLEMENT_NAMES_SECTION,
                SETTLEMENT_NAMES_VERSION,
                &language_names_to_bytes(&settlement_names),
            )?;
        }
        street_names.finish(&mut pack)?;
        pack.add(EXTENTS_SECTION, EXTENTS_VERSION, &extents_to_bytes(extents))?;
        if !town_ranks.is_empty() {
            pack.add(
                TOWN_RANKS_SECTION,
                TOWN_RANKS_VERSION,
                &town_ranks_to_bytes(town_ranks),
            )?;
        }
        if let Some(AreaZones { names, areas }) = timezones {
            pack.add(
                TIMEZONES_SECTION,
                TIMEZONES_VERSION,
                &timezones_to_bytes(&names, areas)?,
            )?;
        }
        Ok(Sealing {
            generation,
            scratch,
            pack,
            records: Some(records),
            text: Some(text),
            spatial: Some(spatial.into_sealing()),
            counts,
        })
    }
}

#[derive(Debug)]
pub struct Sealing {
    scratch: Arc<Scratch>,
    pack: container::Writer,
    records: Option<records::Writer>,
    text: Option<Merging>,
    spatial: Option<spatial_index::Sealing>,
    counts: SealCounts,
    generation: PathBuf,
}

#[derive(Debug)]
pub(crate) struct Merging {
    path: PathBuf,
    state: MergeState,
}

#[derive(Debug)]
enum MergeState {
    Running {
        task: std::thread::JoinHandle<Result<text_index::Writer>>,
        ready: Mutex<std::sync::mpsc::Receiver<text_index::WriterState>>,
        snapshot: Option<text_index::WriterState>,
    },
    Done(Box<text_index::Writer>),
    Failed {
        error: Option<Error>,
        snapshot: Option<text_index::WriterState>,
    },
    Taken,
}

impl Merging {
    fn start(mut text: text_index::Writer) -> Self {
        let (parts_ready, ready) = std::sync::mpsc::sync_channel(1);
        Self {
            path: text.path().to_path_buf(),
            state: MergeState::Running {
                task: std::thread::spawn(move || {
                    text.merge_with_checkpoint(|state| {
                        let _ = parts_ready.send(state);
                    })?;
                    Ok(text)
                }),
                ready: Mutex::new(ready),
                snapshot: None,
            },
        }
    }

    fn restore(
        scratch: &Arc<Scratch>,
        options: &WriterOptions,
        state: &text_index::WriterState,
    ) -> Result<Self> {
        text_index::Writer::restore(
            scratch,
            &options.memory,
            options.text_index_memory_bytes,
            state,
        )
        .map(Self::start)
    }

    fn checkpoint_directory(
        &self,
        state: Option<&text_index::WriterState>,
    ) -> Option<CheckpointDirectory> {
        Some(CheckpointDirectory {
            path: self.path.clone(),
            durable: state?.durable_directories(&self.path),
        })
    }

    pub(crate) fn into_merged(self) -> Result<text_index::Merged> {
        self.into_writer()?.into_merged()
    }

    fn checkpoint(&mut self) -> Result<text_index::WriterState> {
        if let MergeState::Running {
            task,
            ready,
            snapshot,
        } = &mut self.state
            && !task.is_finished()
        {
            if let Some(snapshot) = snapshot {
                return Ok(snapshot.clone());
            }
            if let Ok(state) = ready.get_mut().expect("text checkpoint receiver").recv() {
                *snapshot = Some(state.clone());
                return Ok(state);
            }
        }
        self.wait();
        if let MergeState::Failed {
            snapshot: Some(snapshot),
            ..
        } = &self.state
        {
            return Ok(snapshot.clone());
        }
        self.writer()?.state()
    }

    fn wait(&mut self) {
        if matches!(self.state, MergeState::Running { .. })
            && let MergeState::Running {
                task,
                ready,
                snapshot,
            } = std::mem::replace(&mut self.state, MergeState::Taken)
        {
            self.state = match task
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            {
                Ok(text) => MergeState::Done(Box::new(text)),
                Err(error) => MergeState::Failed {
                    error: Some(error),
                    snapshot: snapshot.or_else(|| {
                        ready
                            .into_inner()
                            .expect("text checkpoint receiver")
                            .try_recv()
                            .ok()
                    }),
                },
            };
        }
    }

    fn writer(&mut self) -> Result<&mut text_index::Writer> {
        self.wait();
        match &mut self.state {
            MergeState::Done(text) => return Ok(text),
            MergeState::Failed { error, .. } => {
                if let Some(error) = error.take() {
                    return Err(error);
                }
            }
            _ => {}
        }
        Err(Error::Inconsistent(
            "the text index was asked for after its merge failed".into(),
        ))
    }

    fn into_writer(mut self) -> Result<text_index::Writer> {
        self.writer()?;
        match std::mem::replace(&mut self.state, MergeState::Taken) {
            MergeState::Done(text) => Ok(*text),
            _ => unreachable!("the merge is over"),
        }
    }
}

impl Drop for Merging {
    fn drop(&mut self) {
        if let MergeState::Running { task, .. } =
            std::mem::replace(&mut self.state, MergeState::Taken)
        {
            let _ = task.join();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SealCounts {
    record_count: u64,
    string_count: u64,
    context_tuple_count: u64,
    layer_counts: BTreeMap<String, u64>,
    document_count: u64,
    spatial: Option<spatial_index::Commit>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SealingState {
    pack: container::State,
    records: Option<records::WriterState>,
    text: Option<text_index::WriterState>,
    spatial: Option<spatial_index::WriterState>,
    counts: SealCounts,
}

impl Sealing {
    pub fn seal_part(&mut self) -> Result<Option<&'static str>> {
        self.scratch.check_cancelled()?;
        if let Some(records) = self.records.take() {
            records.finish(&mut self.pack)?;
            return Ok(Some("records"));
        }
        if let Some(spatial) = self.spatial.take() {
            self.counts.spatial = Some(spatial.finish(&mut self.pack)?);
            return Ok(Some("spatial index"));
        }
        Ok(None)
    }

    pub fn state(&mut self) -> Result<SealingState> {
        Ok(SealingState {
            pack: self.pack.state()?,
            records: self
                .records
                .as_mut()
                .map(records::Writer::state)
                .transpose()?,
            text: match &mut self.text {
                Some(text) => Some(text.checkpoint()?),
                None => None,
            },
            spatial: match &mut self.spatial {
                Some(spatial) => Some(spatial.state(&self.scratch)?),
                None => None,
            },
            counts: self.counts.clone(),
        })
    }

    pub fn files(&self) -> Vec<PathBuf> {
        let mut files = Vec::new();
        if let Some(records) = &self.records {
            files.extend(records.files());
        }
        if let Some(text) = &self.text {
            files.push(text.path.clone());
        }
        if let Some(spatial) = &self.spatial {
            files.extend(spatial.files());
        }
        files
    }

    pub(crate) fn checkpoint_directory(&self, state: &SealingState) -> Option<CheckpointDirectory> {
        self.text
            .as_ref()?
            .checkpoint_directory(state.text.as_ref())
    }

    pub fn restore(
        generation: &Path,
        scratch: Arc<Scratch>,
        options: &WriterOptions,
        state: &SealingState,
    ) -> Result<Self> {
        let pack = container::Writer::resume(generation.join(PACK_FILE), &state.pack)?;
        Ok(Self {
            records: state
                .records
                .as_ref()
                .map(|records| records::Writer::restore(&scratch, &options.memory, records))
                .transpose()?,
            text: state
                .text
                .as_ref()
                .map(|text| Merging::restore(&scratch, options, text))
                .transpose()?,
            spatial: state
                .spatial
                .as_ref()
                .map(|spatial| spatial_index::Sealing::restore(&scratch, spatial))
                .transpose()?,
            generation: generation.to_path_buf(),
            scratch,
            pack,
            counts: state.counts.clone(),
        })
    }

    pub fn finish(mut self) -> Result<(SealedPack, BuildStats)> {
        if self.records.is_some() || self.spatial.is_some() {
            return Err(Error::Inconsistent(
                "a Pack was finished before every part was sealed".into(),
            ));
        }
        let counts = &self.counts;
        let spatial = counts.spatial.clone().unwrap_or_default();
        let manifest = Manifest {
            schema_version: PACK_SCHEMA_VERSION,
            crate_version: env!("CARGO_PKG_VERSION").to_string(),
            built_at_unix: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_secs())
                .unwrap_or_default(),
            record_count: counts.record_count,
            layer_counts: counts.layer_counts.clone(),
            string_count: counts.string_count,
            context_tuple_count: counts.context_tuple_count,
            text_document_count: counts.document_count,
            spatial: SpatialManifest {
                point_count: spatial.point_count,
                line_count: spatial.line_count,
                block_count: spatial.block_count,
                context_point_count: spatial.context_point_count,
            },
        };
        self.pack.add(
            MANIFEST_SECTION,
            MANIFEST_VERSION,
            &serde_json::to_vec_pretty(&manifest)?,
        )?;
        let sections = self.pack.state()?;
        let bytes = self.pack.finish()?;
        let stats = BuildStats {
            bytes,
            sections: sections
                .sections
                .iter()
                .map(|(name, info)| (name.clone(), info.len))
                .collect(),
            text_index_bytes: 0,
        };
        Ok((
            SealedPack {
                generation: self.generation,
                manifest,
                bytes,
                sections,
                text: self.text,
            },
            stats,
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SealedState {
    manifest: Manifest,
    sections: container::State,
    stats: BuildStats,
    text: Option<text_index::WriterState>,
}

impl SealedPack {
    pub fn state(&mut self, stats: &BuildStats) -> Result<SealedState> {
        Ok(SealedState {
            manifest: self.manifest.clone(),
            sections: self.sections.clone(),
            stats: stats.clone(),
            text: self.text.as_mut().map(Merging::checkpoint).transpose()?,
        })
    }

    pub fn files(&self) -> Vec<PathBuf> {
        self.text.iter().map(|text| text.path.clone()).collect()
    }

    pub(crate) fn checkpoint_directory(&self, state: &SealedState) -> Option<CheckpointDirectory> {
        self.text
            .as_ref()?
            .checkpoint_directory(state.text.as_ref())
    }

    pub(crate) fn take_text(&mut self) -> Option<Merging> {
        self.text.take()
    }

    pub fn restore(
        generation: &Path,
        scratch: &Arc<Scratch>,
        options: &WriterOptions,
        state: &SealedState,
    ) -> Result<(Self, BuildStats)> {
        let pack = container::Writer::resume(generation.join(PACK_FILE), &state.sections)?;
        let bytes = pack.finish()?;
        Ok((
            Self {
                generation: generation.to_path_buf(),
                manifest: state.manifest.clone(),
                bytes,
                sections: state.sections.clone(),
                text: state
                    .text
                    .as_ref()
                    .map(|text| Merging::restore(scratch, options, text))
                    .transpose()?,
            },
            state.stats.clone(),
        ))
    }

    pub fn generation(&self) -> &Path {
        &self.generation
    }

    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    pub fn path(&self) -> PathBuf {
        self.generation.join(PACK_FILE)
    }

    pub fn add_sections(&mut self, sections: impl IntoIterator<Item = NewSection>) -> Result<()> {
        let mut pack = container::Writer::append(self.path())?;
        for NewSection {
            name,
            version,
            content,
        } in sections
        {
            match content {
                Content::Bytes(bytes) => pack.add(&name, version, &bytes)?,
                Content::Scratch(file) => pack.add_file(&name, version, file.path())?,
                Content::File(path) => {
                    pack.add_file(&name, version, &path)?;
                    fs::remove_file(&path).at("failed to remove", &path)?;
                }
                Content::Kept(path) => pack.add_file(&name, version, &path)?,
            }
        }
        let state = pack.state()?;
        self.bytes = pack.finish()?;
        self.sections = state;
        Ok(())
    }

    pub fn section_bytes(&self) -> BTreeMap<String, u64> {
        self.sections
            .sections
            .iter()
            .map(|(name, info)| (name.clone(), info.len))
            .collect()
    }
}

#[derive(Debug)]
pub struct NewSection {
    pub name: Cow<'static, str>,
    pub version: u32,
    pub content: Content,
}

impl NewSection {
    pub fn is_empty(&self) -> bool {
        matches!(&self.content, Content::Bytes(bytes) if bytes.is_empty())
    }
}

#[derive(Debug)]
pub enum Content {
    Bytes(Vec<u8>),
    Scratch(ScratchFile),
    File(PathBuf),
    Kept(PathBuf),
}

const HYDRATED_RECORDS: usize = 1 << 14;

pub struct Reader {
    path: PathBuf,
    container: Container,
    manifest: Manifest,
    records: records::Reader,
    spatial: spatial_index::Reader,
    context: context::Reader,
    enclosing: Option<enclosing::Reader>,
    atoms: areas::runtime::Reader,
    postcode_addresses: PostcodeAddresses,
    country_codes: HashMap<RowIndex, CountryCode>,
    subdivision_codes: HashMap<RowIndex, String>,
    plate_codes: HashMap<RowIndex, String>,
    census_codes: HashMap<RowIndex, String>,
    default_languages: HashMap<RowIndex, String>,
    language_names: HashMap<RowIndex, LanguageNames>,
    settlement_names: HashMap<RowIndex, LanguageNames>,
    street_names: street_names::Reader,
    town_ranks: TownRanks,
    extents: Extents,
    timezones: Timezones,
    pub(crate) tiger_ranges: tiger::Ranges,
    pub(crate) tiger_blocks: tiger::Blocks,
    pub(crate) tiger_historical: tiger::Blocks,
    pub(crate) tiger_side_blocks: tiger::Blocks,
    pub(crate) tiger_side_zips: tiger::Blocks,
    pub(crate) tiger_zcta: tiger::Blocks,
    hydrated: records::ReadMemo<RowIndex, Arc<Hydrated>>,
    context_records: records::ReadMemo<RowIndex, Option<ContextRecord>>,
}

#[derive(Debug)]
pub(crate) struct Hydrated {
    pub(crate) summary: Summary,
    pub(crate) disputed: bool,
    pub(crate) place_rank: Option<u8>,
    pub(crate) prominence: Option<Prominence>,
}

impl std::fmt::Debug for Reader {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Reader")
            .field("path", &self.path)
            .field("manifest", &self.manifest)
            .finish_non_exhaustive()
    }
}

impl Reader {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = resolve_pack_path(path)?;
        let container = Container::open(&path)?;
        let manifest: Manifest =
            serde_json::from_slice(&container.section(MANIFEST_SECTION, MANIFEST_VERSION)?)?;
        if !(MIN_PACK_SCHEMA_VERSION..=PACK_SCHEMA_VERSION).contains(&manifest.schema_version) {
            return Err(Error::UnsupportedFormat {
                part: "schema".to_string(),
                found: manifest.schema_version,
                expected: PACK_SCHEMA_VERSION,
            });
        }
        let records = records::Reader::open(&container)?;
        if records.record_count() != manifest.record_count {
            return Err(Error::ManifestMismatch);
        }
        let spatial = spatial_index::Reader::open(&container, records.clone())?;
        let context = context::Reader::open(&container)?;
        let enclosing = enclosing::Reader::open(
            &container,
            manifest.context_tuple_count,
            manifest.record_count,
        )?;
        let postcode_addresses = PostcodeAddresses::from_bytes(
            &container.section(POSTCODE_ADDRESSES_SECTION, POSTCODE_ADDRESSES_VERSION)?,
        )?;
        let country_codes = container
            .optional_section(COUNTRY_CODES_SECTION, COUNTRY_CODES_VERSION)?
            .map(|bytes| country_codes_from_bytes(&bytes))
            .transpose()?
            .unwrap_or_default();
        let codes = |section: &str, version: u32| -> Result<HashMap<RowIndex, String>> {
            Ok(container
                .optional_section(section, version)?
                .map(|bytes| area_codes_from_bytes(&bytes))
                .transpose()?
                .unwrap_or_default())
        };
        let subdivision_codes = codes(SUBDIVISION_CODES_SECTION, SUBDIVISION_CODES_VERSION)?;
        let plate_codes = codes(PLATE_CODES_SECTION, PLATE_CODES_VERSION)?;
        let census_codes = codes(CENSUS_CODES_SECTION, CENSUS_CODES_VERSION)?;
        let default_languages = codes(DEFAULT_LANGUAGES_SECTION, DEFAULT_LANGUAGES_VERSION)?;
        let names = |section, version| -> Result<_> {
            let names = container
                .optional_section(section, version)?
                .map(|bytes| language_names_from_bytes(&bytes));
            Ok(names.transpose()?.unwrap_or_default())
        };
        let language_names = names(LANGUAGE_NAMES_SECTION, LANGUAGE_NAMES_VERSION)?;
        let settlement_names = names(SETTLEMENT_NAMES_SECTION, SETTLEMENT_NAMES_VERSION)?;
        let street_names = street_names::Reader::open(&container)?;
        let atoms = areas::runtime::Reader::open(&container, manifest.record_count)?;
        let extents = container
            .optional_section(EXTENTS_SECTION, EXTENTS_VERSION)?
            .map(Extents::open)
            .transpose()?
            .unwrap_or_default();
        let town_ranks = container
            .optional_section(TOWN_RANKS_SECTION, TOWN_RANKS_VERSION)?
            .map(TownRanks::open)
            .transpose()?
            .unwrap_or_default();
        let timezones = container
            .optional_section(TIMEZONES_SECTION, TIMEZONES_VERSION)?
            .map(Timezones::open)
            .transpose()?
            .unwrap_or_default();
        let tiger_ranges = tiger::Ranges::open(&container)?;
        let points = |section| tiger::Blocks::open(&container, section);
        let tiger_blocks = points(tiger::BLOCKS_SECTION)?;
        let tiger_historical = points(tiger::HISTORICAL_SECTION)?;
        let tiger_side_blocks = points(tiger::SIDE_BLOCKS_SECTION)?;
        let tiger_side_zips = points(tiger::SIDE_ZIPS_SECTION)?;
        let tiger_zcta = points(tiger::ZCTA_SECTION)?;
        Ok(Self {
            path,
            container,
            manifest,
            records,
            spatial,
            context,
            enclosing,
            atoms,
            postcode_addresses,
            country_codes,
            subdivision_codes,
            plate_codes,
            census_codes,
            default_languages,
            language_names,
            settlement_names,
            street_names,
            town_ranks,
            extents,
            timezones,
            tiger_ranges,
            tiger_blocks,
            tiger_historical,
            tiger_side_blocks,
            tiger_side_zips,
            tiger_zcta,
            hydrated: records::ReadMemo::holding(HYDRATED_RECORDS),
            context_records: records::ReadMemo::holding(HYDRATED_RECORDS),
        })
    }

    pub const fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn container(&self) -> &Container {
        &self.container
    }

    pub fn verify(&self) -> Result<areas::ChainReport> {
        self.container.verify()?;
        let report = self.atoms.check_chains()?;
        if let Some(reason) = report.misordered() {
            return Err(Error::Inconsistent(reason));
        }
        self.check_stored_tiers()?;
        Ok(report)
    }

    fn check_stored_tiers(&self) -> Result<()> {
        let areas = self.atoms.areas();
        let tuples = usize::try_from(self.manifest.context_tuple_count)?;
        let missing = || Error::Inconsistent("a record names a context that is not stored".into());
        let mut lies_at_a_point = vec![false; tuples];
        for record in 0..self.manifest.record_count {
            if let Some(context) = self.records.header(record)?.context
                && !areas.contains_key(&record)
            {
                *(lies_at_a_point.get_mut(context.tuple_id as usize)).ok_or_else(missing)? = true;
            }
        }
        for (tuple, lies_at_a_point) in (0..).zip(lies_at_a_point) {
            let stored = self.tuple_chain(tuple)?;
            let list = self.tuple_enclosing(tuple)?;
            let town = match stored.locality_record_id() {
                Some(town) if areas.contains_key(&town) => {
                    list.contains(&town).then_some(ChainTown::Area(town))
                }
                Some(town) => {
                    let rank = match self.records.record(town)? {
                        Record::Place(_, place) => place_rank(&place.place_type),
                        _ => None,
                    };
                    Some(ChainTown::Point(town, rank.unwrap_or(u8::MAX)))
                }
                None => None,
            };
            let named = name_chain(
                list.iter().filter_map(|area| areas.get(area)).copied(),
                town,
            );
            let differs = PlaceLayer::ALL.into_iter().find(|&tier| {
                let held = stored
                    .get(tier)
                    .filter(|area| tier == PlaceLayer::Locality || areas.contains_key(area));
                if lies_at_a_point {
                    held != named[tier as usize]
                } else {
                    held.is_some_and(|area| areas.contains_key(&area) && !list.contains(&area))
                }
            });
            if let Some(tier) = differs {
                return Err(Error::Inconsistent(format!(
                    "the {} stored in context {tuple} is not the one its areas name",
                    tier.as_str()
                )));
            }
        }
        Ok(())
    }

    pub fn country_code(&self, record_id: RowIndex) -> Option<CountryCode> {
        self.country_codes.get(&record_id).copied()
    }

    pub(crate) fn territories<'a>(
        &'a self,
        record_id: RowIndex,
        around: &'a [RowIndex],
    ) -> impl Iterator<Item = &'a CountryCode> {
        self.enclosing
            .iter()
            .flat_map(move |enclosing| territories(record_id, around, &enclosing.territories))
    }

    pub fn countries_of(&self, code: CountryCode) -> Vec<RowIndex> {
        self.country_codes
            .iter()
            .filter(|(_, held)| **held == code)
            .map(|(record, _)| *record)
            .collect()
    }

    pub fn subdivision_code(&self, record_id: RowIndex) -> Option<&str> {
        self.subdivision_codes.get(&record_id).map(String::as_str)
    }

    pub(crate) fn census_code(&self, record_id: RowIndex) -> Option<&str> {
        self.census_codes.get(&record_id).map(String::as_str)
    }

    pub fn plate_code(&self, record_id: RowIndex) -> Option<&str> {
        self.plate_codes.get(&record_id).map(String::as_str)
    }

    pub fn default_languages(&self, record_id: RowIndex) -> impl Iterator<Item = &str> {
        self.default_languages
            .get(&record_id)
            .into_iter()
            .flat_map(|languages| languages.split(';'))
            .map(str::trim)
            .filter(|code| !code.is_empty())
    }

    pub fn language_name(&self, record_id: RowIndex, language: &str) -> Option<&str> {
        self.language_name_as(record_id, language)
            .map(|(_, name)| name)
    }

    pub(crate) fn town_rank(&self, area: RowIndex) -> Option<u8> {
        self.town_ranks.get(area)
    }

    pub(crate) fn settlement_name(&self, area: RowIndex) -> Option<&str> {
        let (_, name) = self.settlement_names.get(&area)?.first()?;
        Some(name)
    }

    pub(crate) fn names_of_area(&self, area: &ContextArea) -> &[(String, String)] {
        if area.settlement_name {
            let names = self.settlement_names.get(&area.record_id);
            names.map_or(&[], |names| &names[1..])
        } else {
            self.names_by_language(area.record_id)
        }
    }

    pub fn names_by_language(&self, record_id: RowIndex) -> &[(String, String)] {
        self.language_names
            .get(&record_id)
            .map_or(&[][..], Vec::as_slice)
    }

    pub fn language_names(&self, record_id: RowIndex) -> impl Iterator<Item = &str> {
        self.language_names
            .get(&record_id)
            .into_iter()
            .flatten()
            .map(|(_, name)| name.as_str())
    }

    pub fn language_name_as(&self, record_id: RowIndex, language: &str) -> Option<(&str, &str)> {
        name_as(self.names_by_language(record_id), language)
    }

    pub(crate) fn names_no_street(&self) -> bool {
        self.street_names.is_empty()
    }

    pub(crate) fn street_names(&self, street: RowIndex) -> Result<LanguageNames> {
        self.street_names.of(street)
    }

    pub fn timezone(&self, record_id: RowIndex) -> Result<Option<&str>> {
        if self.timezones.names.is_empty() {
            return Ok(None);
        }
        let zone = match self.timezones.of_area(record_id) {
            Some(zone) => Some(zone),
            None => self.boundary_context(record_id)?.and_then(|context| {
                context
                    .admin_context
                    .parent_record_ids()
                    .find_map(|area| self.timezones.of_area(area))
                    .or(context.zone)
            }),
        };
        zone.map(|zone| {
            self.timezones
                .names
                .get(usize::from(zone))
                .map(String::as_str)
                .ok_or(Error::Decode(
                    "a record lies in a timezone the Pack does not name",
                ))
        })
        .transpose()
    }

    pub fn postcode_addresses(&self) -> &PostcodeAddresses {
        &self.postcode_addresses
    }

    pub fn records(&self) -> &records::Reader {
        &self.records
    }

    pub fn overture_notices(&self) -> Result<Option<String>> {
        let Some(bytes) = self
            .container
            .optional_section(OVERTURE_NOTICES_SECTION, 1)?
        else {
            return Ok(None);
        };
        String::from_utf8(bytes.as_slice().to_vec())
            .map(Some)
            .map_err(|_| Error::Decode("Overture notices are not UTF-8"))
    }

    pub fn section_sizes(&self) -> BTreeMap<String, u64> {
        self.container
            .sections()
            .iter()
            .map(|(name, info)| (name.clone(), info.len))
            .collect()
    }

    pub(crate) fn spatial(&self) -> &spatial_index::Reader {
        &self.spatial
    }

    pub fn record_summary(&self, record_id: RowIndex) -> Result<Summary> {
        Ok(self.hydrated(record_id)?.summary.clone())
    }

    pub(crate) fn hydrated(&self, record_id: RowIndex) -> Result<Arc<Hydrated>> {
        self.hydrated.get_or(record_id, || {
            let records = &self.records;
            Ok(Arc::new(Hydrated {
                summary: self.read_summary(record_id)?,
                disputed: records.header(record_id)?.disputed,
                place_rank: records
                    .place_type(record_id)?
                    .as_deref()
                    .and_then(place_rank),
                prominence: records.prominence(record_id)?,
            }))
        })
    }

    fn read_summary(&self, record_id: RowIndex) -> Result<Summary> {
        let mut summary = self.records.summary(record_id)?;
        if summary.bbox.is_none() {
            summary.bbox = self.extents.get(record_id).map(records::bbox);
        }
        summary.timezone = self.timezone(record_id)?.map(str::to_string);
        if summary.layer == Layer::Poi.as_str()
            && (summary.name.is_empty() || summary.address.locality.is_none())
            && let Record::Poi(poi) = self.records.record(record_id)?
        {
            let mut relabelled = poi.name.is_empty();
            if relabelled {
                summary.name = self.kind_as_name(record_id, &poi.category)?;
            }
            let mut locality = None;
            if poi
                .address
                .as_ref()
                .is_none_or(|address| address.locality.is_none())
            {
                locality = self.locality(record_id)?;
                relabelled |= locality.is_some();
            }
            if relabelled {
                summary.label =
                    labels::poi_label(&summary.name, poi.address.as_ref(), locality.as_deref());
            }
        }
        Ok(summary)
    }

    fn kind_as_name(&self, record_id: RowIndex, category: &str) -> Result<String> {
        let kind = category.replacen(':', " ", 1);
        let country = self
            .boundary_context(record_id)?
            .and_then(|context| context.admin_context.country_record_id());
        let code = country.and_then(|country| self.country_code(country));
        let code = code.map(|code| code.to_string()).unwrap_or_default();
        Ok(country
            .into_iter()
            .flat_map(|country| self.default_languages(country))
            .chain(["en"])
            .find_map(|language| crate::categories::title(&kind, &format!("{language}-{code}")))
            .unwrap_or(category)
            .to_string())
    }

    pub fn name_in(&self, record_id: RowIndex, language: &str) -> Option<String> {
        if let Some(name) = self.language_name(record_id, language) {
            return Some(name.to_string());
        }
        if self.records.poi_is_named(record_id).ok()? {
            return None;
        }
        let Record::Poi(poi) = self.records.record(record_id).ok()? else {
            return None;
        };
        crate::categories::title(&poi.category.replacen(':', " ", 1), language).map(str::to_string)
    }

    pub fn locality(&self, record_id: RowIndex) -> Result<Option<String>> {
        let Some(context) = self.boundary_context(record_id)? else {
            return Ok(None);
        };
        let town = context.admin_context.locality_record_id();
        let settlement = context.town.filter(|town| town.settlement_name).and(town);
        if let Some(name) = settlement.and_then(|town| self.settlement_name(town)) {
            return Ok(Some(name.to_string()));
        }
        let Some(area) = town.or_else(|| context.admin_context.district_record_id()) else {
            return Ok(None);
        };
        Ok(self.context_record(area)?.map(|record| record.name))
    }

    pub fn record_json(&self, record_id: RowIndex) -> Result<Value> {
        self.records.record_json(record_id)
    }

    pub fn records_json_by_layer(&self, layer: &str, limit: usize) -> Result<Vec<Value>> {
        let layer = Layer::parse(layer).ok_or(Error::Decode("unknown record layer"))?;
        let mut records = Vec::new();
        for record_id in 0..self.records.record_count() {
            if self.records.header(record_id)?.layer != layer {
                continue;
            }
            records.push(self.record_json(record_id)?);
            if limit > 0 && records.len() >= limit {
                break;
            }
        }
        Ok(records)
    }

    #[cfg(test)]
    pub(crate) fn find_by_source_id(&self, source_id: &str) -> Result<Option<RowIndex>> {
        for record_id in 0..self.records.record_count() {
            if self.record_summary(record_id)?.id == source_id {
                return Ok(Some(record_id));
            }
        }
        Ok(None)
    }

    pub fn interpolation(&self, record_id: RowIndex) -> Result<Option<InterpolationRecord>> {
        if self.records.header(record_id)?.layer != Layer::Interpolation {
            return Ok(None);
        }
        Ok(match self.records.record(record_id)? {
            Record::Interpolation(record) => Some(record),
            _ => None,
        })
    }

    pub fn street(&self, record_id: RowIndex) -> Result<Option<StreetRecord>> {
        if self.records.header(record_id)?.layer != Layer::Street {
            return Ok(None);
        }
        Ok(match self.records.record(record_id)? {
            Record::Street(record) => Some(record),
            _ => None,
        })
    }

    pub fn context_record(&self, record_id: RowIndex) -> Result<Option<ContextRecord>> {
        self.context_records
            .get_or(record_id, || self.records.context_record(record_id))
    }

    pub fn boundary_context(&self, record_id: RowIndex) -> Result<Option<RecordContext>> {
        let context = self
            .records
            .header(record_id)?
            .context
            .map(|reference| self.context.resolve(reference))
            .transpose()?;
        Ok(context.filter(|context| !context.admin_context.is_empty() || context.zone.is_some()))
    }

    pub(crate) fn atoms(&self) -> &areas::runtime::Reader {
        &self.atoms
    }

    pub(crate) fn covering_record(&self, record_id: RowIndex) -> Result<Covering> {
        let mut covering = Covering {
            areas: self.enclosing_areas(record_id)?,
            ..Covering::default()
        };
        covering.areas.reverse();
        if let Some(context) = self.boundary_context(record_id)? {
            covering.basis = context.town;
            for (tier, area) in context.admin_context.tiers() {
                covering.name(tier, area);
            }
        }
        Ok(covering)
    }

    pub(crate) fn covering_point(&self, point: [f64; 2], record_id: RowIndex) -> Result<Covering> {
        let mut covering = self.atoms.covering(point)?;
        self.add_derived_country(&mut covering)?;
        self.complete_from_record(record_id, &mut covering)?;
        Ok(covering)
    }

    pub(crate) fn add_derived_country(&self, covering: &mut Covering) -> Result<()> {
        if covering.tier(PlaceLayer::Country).is_none()
            && let Some(region) = covering.tier(PlaceLayer::Region)
            && let Some(context) = self.boundary_context(region)?
            && let Some(country) = context.admin_context.country_record_id()
        {
            covering.name(PlaceLayer::Country, country);
            covering.areas.insert(0, country);
        }
        Ok(())
    }

    pub(crate) fn complete_from_record(
        &self,
        record_id: RowIndex,
        covering: &mut Covering,
    ) -> Result<()> {
        let own = self.covering_record(record_id)?;
        if covering.areas == own.areas {
            *covering = own;
            return Ok(());
        }
        if covering.areas.is_empty() && covering.nearby.is_empty() {
            *covering = Covering {
                areas: Vec::new(),
                nearby: own.areas,
                ..own
            };
            return Ok(());
        }
        let countries = [&*covering, &own].map(|held| held.tier(PlaceLayer::Country));
        if let [Some(here), Some(there)] = countries
            && here != there
        {
            return Ok(());
        }
        for (tier, area) in PlaceLayer::ALL.into_iter().zip(own.tiers) {
            if covering.tier(tier).is_none()
                && let Some(area) = area.filter(|area| {
                    !covering.areas.contains(area) && !covering.nearby.contains(area)
                })
            {
                covering.name(tier, area);
                if tier == PlaceLayer::Locality {
                    covering.basis = own.basis;
                }
            }
        }
        Ok(())
    }

    pub fn enclosing_areas(&self, record_id: RowIndex) -> Result<Vec<RowIndex>> {
        match (&self.enclosing, self.records.header(record_id)?.context) {
            (Some(enclosing), Some(reference)) => enclosing.areas(reference.tuple_id),
            _ => Ok(Vec::new()),
        }
    }

    pub fn tuple_enclosing(&self, tuple: u32) -> Result<Vec<RowIndex>> {
        self.enclosing
            .as_ref()
            .map_or(Ok(Vec::new()), |enclosing| enclosing.areas(tuple))
    }

    pub fn tuple_chain(&self, tuple: u32) -> Result<AdminContextTuple> {
        Ok(self
            .context
            .resolve(ContextRef { tuple_id: tuple })?
            .admin_context)
    }

    pub fn area_bbox(&self, record_id: RowIndex) -> Option<[i32; 4]> {
        self.extents.get(record_id).map(Extent::sides)
    }

    pub fn area_tags(&self, area: RowIndex) -> Result<Option<AreaTags>> {
        self.enclosing
            .as_ref()
            .map_or(Ok(None), |enclosing| enclosing.tags(area))
    }

    pub fn rejections(&self, limit: usize) -> Result<Vec<RejectedRecord>> {
        let path = self
            .path
            .parent()
            .map(|dir| dir.join(AUDIT_DIR).join(REJECTIONS_FILE))
            .ok_or_else(|| Error::Inconsistent("Pack file has no parent directory".into()))?;
        let file = fs::File::open(&path).at("failed to open build audit", &path)?;
        let mut rejections = Vec::new();
        for line in BufReader::new(file).lines() {
            if limit > 0 && rejections.len() >= limit {
                break;
            }
            rejections.push(serde_json::from_str(&line?)?);
        }
        Ok(rejections)
    }
}

fn territories<'a>(
    record_id: RowIndex,
    enclosing: &'a [RowIndex],
    codes: &'a HashMap<RowIndex, CountryCode>,
) -> impl Iterator<Item = &'a CountryCode> {
    std::iter::once(record_id)
        .chain(enclosing.iter().copied())
        .filter_map(|area| codes.get(&area))
}

#[derive(Debug)]
pub struct BatchPreparer {
    next: RowIndex,
    fields: text_index::Fields,
    context_names: Arc<HashMap<RowIndex, Vec<String>>>,
    country_codes: Arc<HashMap<RowIndex, CountryCode>>,
    territories: Arc<HashMap<RowIndex, CountryCode>>,
    postcode_areas: Arc<PostcodeAreas>,
    parcels: Arc<[String]>,
}

impl BatchPreparer {
    pub fn prepare(
        &mut self,
        batch: Vec<(Record, Option<RecordContext>)>,
    ) -> Result<PreparedBatch> {
        self.prepare_with(batch, |(record, context)| Ok((record, context, ())))
            .map(|(prepared, _)| prepared)
    }

    pub(crate) fn prepare_with<T: Send, Extra: Send>(
        &mut self,
        batch: Vec<T>,
        convert: impl Fn(T) -> Result<(Record, Option<RecordContext>, Extra)> + Sync,
    ) -> Result<(PreparedBatch, Vec<Extra>)> {
        let first = self.next;
        let (records, extras): (Vec<_>, Vec<_>) = batch
            .into_par_iter()
            .enumerate()
            .map_init(Option::default, |last, (offset, item)| {
                let (record, context, extra) = convert(item)?;
                let record_id = first + offset as u64;
                let names = context
                    .iter()
                    .flat_map(|context| indexed_area_names(context, &self.context_names))
                    .collect::<Vec<_>>();
                let country = self
                    .country_codes
                    .get(&record_id)
                    .or_else(|| {
                        let country = context.as_ref()?.admin_context.country_record_id()?;
                        self.country_codes.get(&country)
                    })
                    .map(CountryCode::as_str);
                let enclosing = context
                    .as_ref()
                    .map_or(&[][..], |context| &context.enclosing);
                let territories = territories(record_id, enclosing, &self.territories);
                let mut countries = country
                    .into_iter()
                    .chain(territories.map(CountryCode::as_str))
                    .collect::<Vec<_>>();
                countries.dedup();
                let countries = countries.join(" ");
                let parcel = matches!(&record, Record::Address(address)
                    if self.parcels.contains(&address.source.dataset));
                let text = text_index::TextContext {
                    names: &names,
                    country: (!countries.is_empty()).then_some(&countries),
                    parcel,
                };
                let document =
                    self.fields
                        .prepare(last, record_id, &record, &text, &self.postcode_areas);
                Ok((
                    PreparedRecord {
                        document,
                        names: if parcel {
                            Some(RecordNames::default())
                        } else {
                            (!matches!(&record, Record::Poi(poi) if poi.source.gers().is_some()))
                                .then(|| RecordNames::of(&record))
                        },
                        record,
                        context,
                    },
                    extra,
                ))
            })
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .unzip();
        self.next += records.len() as u64;
        Ok((PreparedBatch { first, records }, extras))
    }
}

#[derive(Debug)]
pub struct PreparedBatch {
    first: RowIndex,
    records: Vec<PreparedRecord>,
}

impl PreparedBatch {
    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    pub fn records(&self) -> impl Iterator<Item = (RowIndex, &Record)> {
        self.records
            .iter()
            .enumerate()
            .map(|(offset, prepared)| (self.first + offset as u64, &prepared.record))
    }
}

#[derive(Debug)]
struct PreparedRecord {
    record: Record,
    context: Option<RecordContext>,
    document: text_index::Prepared,
    names: Option<RecordNames>,
}

fn is_script_subtag(subtag: &str) -> bool {
    subtag.len() == 4 && subtag.bytes().all(|byte| byte.is_ascii_alphabetic())
}

fn written_in(name: &str, code: &str) -> bool {
    use unicode_script::{Script, UnicodeScript};
    let wanted = match code.to_ascii_lowercase().as_str() {
        "hans" | "hant" | "hani" => Some(Script::Han),
        _ => {
            let mut chars = code.chars();
            let titled = chars.next().map(|first| {
                first.to_ascii_uppercase().to_string() + &chars.as_str().to_ascii_lowercase()
            });
            titled.as_deref().and_then(Script::from_short_name)
        }
    };
    let Some(wanted) = wanted else {
        return false;
    };
    let mut letters = name
        .chars()
        .map(|character| character.script())
        .filter(|script| !matches!(script, Script::Common | Script::Inherited))
        .peekable();
    letters.peek().is_some() && letters.all(|script| script == wanted)
}

pub(crate) fn name_as<'a>(
    names: &'a [(String, String)],
    language: &str,
) -> Option<(&'a str, &'a str)> {
    let find = |wanted: &str| {
        names
            .iter()
            .find(|(code, _)| code.eq_ignore_ascii_case(wanted))
            .map(|(code, name)| (code.as_str(), name.as_str()))
    };
    find(language).or_else(|| {
        let mut subtags = language.split(['-', '_']);
        let base = subtags.next()?;
        if base.len() == language.len() {
            return None;
        }
        let found = find(base)?;
        match subtags.find(|subtag| is_script_subtag(subtag)) {
            Some(script) => written_in(found.1, script).then_some(found),
            None => Some(found),
        }
    })
}

impl crate::parse::lattice::LatticeTagger {
    pub fn open(pack: &Path) -> Result<Self> {
        let pack = Reader::open(pack)?;
        let tagger = Self::from_container(pack.container())?;
        let table = places::Reader::open(
            &places::sidecar_path(pack.path()),
            pack.container().fingerprint(),
        );
        Ok(match table {
            Ok(table) => tagger.with_places(std::sync::Arc::new(table)),
            Err(_) => tagger,
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::pack::fixture::PackFixture;

    use std::io::Write;

    use crate::geo::point_geometry;
    use crate::{
        record::{
            AddressComponents, AddressRecord, LocationPrecision, ObjectType, PoiRecord,
            SourceProvenance,
        },
        search::{TextSearchOptions, TextSearcher},
        test_support::TempDir,
    };

    use super::*;

    #[test]
    fn a_script_subtag_takes_a_base_name_only_in_that_script() {
        assert!(written_in("Beograd", "Latn"));
        assert!(!written_in("Београд", "Latn"));
        assert!(written_in("Београд", "cyrl"));
        assert!(written_in("北京市", "Hans"));
        assert!(!written_in("Beijing", "Hant"));
        assert!(!written_in("123", "Latn"), "no letters, no script");
        assert!(!written_in("Beograd", "Zzzz"));
        assert!(is_script_subtag("Latn"));
        assert!(!is_script_subtag("CH"));
        assert!(!is_script_subtag("419"));
    }

    #[test]
    fn language_names_survive_the_section_and_a_cut_one_fails() {
        let names = HashMap::from([
            (
                3,
                vec![
                    ("de".to_string(), "Genf".to_string()),
                    ("it".to_string(), "Ginevra".to_string()),
                ],
            ),
            (9, vec![("zh-Hant".to_string(), "日內瓦".to_string())]),
        ]);
        let bytes = language_names_to_bytes(&names);
        assert_eq!(language_names_from_bytes(&bytes).expect("decodes"), names);
        assert!(language_names_from_bytes(&bytes[..bytes.len() - 1]).is_err());
    }

    #[test]
    fn extents_are_found_by_record_id_and_a_bad_section_fails() {
        let crossing =
            Extent::from_sides([1_770_000_000, -190_000_000, -1_785_000_000, -155_000_000]);
        let monaco = Extent::from_sides([74_090_279, 437_247_599, 74_398_704, 437_519_311]);
        let bytes = extents_to_bytes(vec![(9, crossing), (3, monaco), (3, crossing)]);
        assert_eq!(bytes.len(), 2 * EXTENT_ENTRY_BYTES);
        let extents = Extents::open(container::Bytes::new(bytes.clone())).expect("opens");
        assert_eq!(extents.get(3), Some(monaco));
        assert_eq!(extents.get(9), Some(crossing));
        assert_eq!(extents.get(4), None);
        assert_eq!(Extents::default().get(3), None);
        assert!(matches!(
            Extents::open(container::Bytes::new(bytes[..bytes.len() - 1].to_vec())),
            Err(Error::Decode("area extents are truncated"))
        ));
        let mut swapped = bytes[EXTENT_ENTRY_BYTES..].to_vec();
        swapped.extend_from_slice(&bytes[..EXTENT_ENTRY_BYTES]);
        assert!(matches!(
            Extents::open(container::Bytes::new(swapped)),
            Err(Error::Decode("area extents are out of order"))
        ));
        let mut twice = bytes[..EXTENT_ENTRY_BYTES].to_vec();
        twice.extend_from_slice(&bytes[..EXTENT_ENTRY_BYTES]);
        assert!(matches!(
            Extents::open(container::Bytes::new(twice)),
            Err(Error::Decode("area extents are out of order"))
        ));
    }

    #[test]
    fn timezones_are_found_by_area_and_a_bad_section_fails() {
        let names = vec!["Europe/Monaco".to_string(), "Europe/Paris".to_string()];
        let bytes = timezones_to_bytes(&names, vec![(9, 1), (3, 0), (3, 1)]).expect("the section");
        let zones = Timezones::open(container::Bytes::new(bytes.clone())).expect("opens");
        assert_eq!(zones.names, names);
        assert_eq!(zones.of_area(3), Some(0));
        assert_eq!(zones.of_area(9), Some(1));
        assert_eq!(zones.of_area(4), None);
        assert_eq!(Timezones::default().of_area(3), None);
        let none = Timezones::open(container::Bytes::new(
            timezones_to_bytes(&names, Vec::new()).expect("the section"),
        ))
        .expect("opens");
        assert_eq!((none.of_area(3), none.names), (None, names.clone()));

        let refused = |bytes: Vec<u8>| {
            Timezones::open(container::Bytes::new(bytes))
                .expect_err("refused")
                .to_string()
        };
        let decode = |message: &'static str| Error::Decode(message).to_string();
        for cut in [0, 1, 5, bytes.len() - 1] {
            assert_eq!(
                refused(bytes[..cut].to_vec()),
                decode("timezones are truncated"),
                "{cut}"
            );
        }
        let areas_at = bytes.len() - 2 * AREA_ZONE_BYTES;
        let mut swapped = bytes[..areas_at].to_vec();
        swapped.extend_from_slice(&bytes[areas_at + AREA_ZONE_BYTES..]);
        swapped.extend_from_slice(&bytes[areas_at..areas_at + AREA_ZONE_BYTES]);
        assert_eq!(refused(swapped), decode("area timezones are out of order"));
        let mut unnamed = bytes.clone();
        *unnamed.last_mut().expect("a zone") = 2;
        unnamed[bytes.len() - 2] = 2;
        assert_eq!(
            refused(unnamed),
            decode("an area lies in a timezone the Pack does not name")
        );
        let mut garbled = bytes.clone();
        garbled[3] = 0xff;
        assert_eq!(refused(garbled), decode("a timezone name is not text"));

        assert_eq!(
            timezones_to_bytes(&names, vec![(3, 2)])
                .expect_err("no such zone")
                .to_string(),
            Error::Inconsistent("area record 3 lies in timezone 2 of 2".into()).to_string()
        );
        assert_eq!(
            timezones_to_bytes(&["x".repeat(256)], Vec::new())
                .expect_err("too long")
                .to_string(),
            Error::Inconsistent(format!(
                "timezone name {:?} is longer than 255 bytes",
                "x".repeat(256)
            ))
            .to_string()
        );
    }

    #[test]
    fn subdivision_codes_survive_the_section_and_a_cut_one_fails() {
        let codes = HashMap::from([(3, "CA-ON".to_string()), (9, "NZ-AUK".to_string())]);
        let bytes = area_codes_to_bytes(&codes);
        assert_eq!(area_codes_from_bytes(&bytes).expect("decodes"), codes);
        assert!(area_codes_from_bytes(&bytes[..bytes.len() - 1]).is_err());
    }

    fn address_record(object_id: i64, number: &str, street: &str) -> Record {
        Record::Address(AddressRecord {
            building: None,
            access: Vec::new(),
            disputed: false,
            street_postcodes: Vec::new(),
            address: AddressComponents {
                block_number_len: None,
                areas: Vec::new(),
                number: number.to_string(),
                street: Some(street.to_string()),
                place: None,
                unit: None,
                locality: None,
                region: None,
                postcode: None,
                country: None,
            },
            geometry: point_geometry(-79.0, 43.0),
            location_precision: LocationPrecision::Point,
            source: SourceProvenance::osm(ObjectType::Node, object_id),
        })
    }

    fn write_pack(root: &Path, records: &[Record]) -> Manifest {
        let mut writer = PackFixture::create(root).expect("writer");
        for record in records {
            writer.add(record, None).expect("write");
        }
        writer.finish().expect("finish")
    }

    fn first_hit(root: &Path, query: &str) -> Option<String> {
        TextSearcher::open(root)
            .expect("searcher")
            .search(&TextSearchOptions {
                query: query.into(),
                limit: 1,
                layer: None,
                countries: Vec::new(),
                focus: None,
                bbox: None,
            })
            .expect("search")
            .first()
            .map(|hit| hit.record.id.clone())
    }

    #[test]
    fn search_compatibility_depends_on_the_pack_schema_and_not_the_crate_version() {
        let dir = TempDir::new("search-compatibility");
        let root = dir.join("original");
        let mut manifest = write_pack(
            &root,
            &[
                address_record(1, "12", "Queen Street"),
                address_record(2, "21", "King Street"),
                address_record(3, "12", "King Street"),
            ],
        );
        let original = Reader::open(&root).expect("original Pack");
        manifest.crate_version = "0.1.0".into();
        let mut copy = |name: &str, schema_version: u32| {
            let path = dir.join(name);
            let mut writer = container::Writer::create(&path).expect("copy");
            let source = original.container();
            for (section, info) in source.sections() {
                if section != MANIFEST_SECTION {
                    let bytes = source.raw_section(section).expect("read section");
                    writer
                        .add(section, info.version, &bytes)
                        .expect("copy section");
                }
            }
            manifest.schema_version = schema_version;
            writer
                .add(
                    MANIFEST_SECTION,
                    MANIFEST_VERSION,
                    &serde_json::to_vec(&manifest).expect("encode manifest"),
                )
                .expect("copy manifest");
            writer.finish().expect("finish copy");
            path
        };

        let compatible = copy("compatible.ogp", PACK_SCHEMA_VERSION);
        for (query, expected) in [
            ("12 King Street", "osm:node:3"),
            ("21 King Street", "osm:node:2"),
            ("12 Queen Street", "osm:node:1"),
        ] {
            assert_eq!(
                first_hit(&compatible, query).as_deref(),
                Some(expected),
                "{query}"
            );
        }

        let older = MIN_PACK_SCHEMA_VERSION - 1;
        let newer = PACK_SCHEMA_VERSION + 1;
        for (path, version, guidance) in [
            (
                copy("older.ogp", older),
                older,
                format!(
                    "the Pack's schema is format {older}, older than this og reads ({PACK_SCHEMA_VERSION}); download a current Pack from https://opengeocode.com/docs/guides/download-packs/ or rebuild the Pack"
                ),
            ),
            (
                copy("newer.ogp", newer),
                newer,
                format!(
                    "the Pack's schema is format {newer}, newer than this og reads ({PACK_SCHEMA_VERSION}); update og from https://opengeocode.com/docs/installation/"
                ),
            ),
        ] {
            let error = Reader::open(path).expect_err("unsupported schema");
            assert!(matches!(
                error,
                Error::UnsupportedFormat { ref part, found, expected: PACK_SCHEMA_VERSION }
                    if part == "schema" && found == version
            ));
            assert_eq!(error.to_string(), guidance);
        }
    }

    #[test]
    fn writes_one_file_and_reads_records_by_row_layer_and_source_id() {
        let dir = TempDir::new("pack");
        let root = dir.join("pack");
        let manifest = write_pack(
            &root,
            &[
                address_record(1, "10", "King Street"),
                address_record(2, "20", "Queen Street"),
            ],
        );
        assert_eq!(manifest.record_count, 2);
        assert_eq!(manifest.text_document_count, 2);
        assert_eq!(manifest.spatial.point_count, 2);

        let reader = Reader::open(&root).expect("reader");
        assert_eq!(
            reader.path().file_name().and_then(|name| name.to_str()),
            Some(PACK_FILE)
        );
        assert_eq!(reader.record_summary(1).expect("row 1").id, "osm:node:2");
        assert_eq!(
            reader.find_by_source_id("osm:node:1").expect("lookup"),
            Some(0)
        );
        assert_eq!(
            reader
                .records_json_by_layer("address", 10)
                .expect("layer")
                .len(),
            2
        );
        assert!(
            reader
                .records_json_by_layer("street", 10)
                .expect("layer")
                .is_empty()
        );
        assert!(reader.records_json_by_layer("nope", 10).is_err());
        let sections = reader.section_sizes();
        assert!(sections.contains_key("records/blocks"));
        assert!(sections.keys().any(|name| name.starts_with("text/")));
        assert!(sections.contains_key("spatial/blocks"));
        assert_eq!(first_hit(&root, "queen").as_deref(), Some("osm:node:2"));

        let copy = dir.join("copy.ogp");
        fs::copy(reader.path(), &copy).expect("copy");
        assert_eq!(first_hit(&copy, "king").as_deref(), Some("osm:node:1"));
        assert!(!reader.path().parent().unwrap().join(SCRATCH_DIR).exists());
    }

    #[test]
    fn the_record_stream_preserves_write_order_and_address_groups_across_batches() {
        let dir = TempDir::new("record-stream");
        let root = dir.join("pack");
        let writer = Writer::create(&root).expect("writer");
        let mut preparer = writer.preparer();
        let batches = [
            vec![(7, "10", "King Street"), (3, "12", "King Street")],
            vec![(8, "14", "King Street")],
            vec![(2, "20", "Queen Street")],
        ]
        .map(|batch| {
            let expected = batch.iter().map(|(id, _, _)| *id).collect::<Vec<_>>();
            let (batch, ids) = preparer
                .prepare_with(batch, |(id, number, street)| {
                    Ok((address_record(id, number, street), None, id))
                })
                .expect("prepare");
            assert_eq!(ids, expected);
            Ok(batch)
        });
        let mut committed = Vec::new();
        let writer = writer
            .map(|writer, _| {
                writer.commit_stream(batches, |count| {
                    committed.push(count);
                    Ok(())
                })
            })
            .expect("commit");
        assert_eq!(committed, [2, 1, 1]);
        let (sealed, _) = writer.seal().expect("seal");
        let manifest = sealed.publish().expect("publish");
        assert_eq!(manifest.record_count, 4);
        assert_eq!(manifest.text_document_count, 2);
        let reader = Reader::open(&root).expect("reader");
        let ids = (0..4)
            .map(|index| reader.record_summary(index).expect("record").id)
            .collect::<Vec<_>>();
        assert_eq!(
            ids,
            ["osm:node:7", "osm:node:3", "osm:node:8", "osm:node:2"]
        );
    }

    fn prepared_address(text: &text_index::Writer) -> text_index::Prepared {
        text.fields().prepare(
            &mut None,
            0,
            &address_record(1, "10", "King Street"),
            &text_index::TextContext {
                names: &[],
                country: None,
                parcel: false,
            },
            &PostcodeAreas::default(),
        )
    }

    #[test]
    fn a_text_checkpoint_resumes_from_the_parts_during_a_merge() {
        let dir = TempDir::new("text-checkpoint");
        let scratch_path = dir.join("scratch");
        let scratch = Scratch::create(&scratch_path).expect("scratch");
        let budget = MemoryBudget::new(32 << 20);
        let mut text = text_index::Writer::create(&scratch, &budget, 16 << 20).expect("text");
        let document = prepared_address(&text);
        text.add_batch(vec![document], false).expect("add document");
        let path = text.path().to_path_buf();
        let (parts_ready, ready) = std::sync::mpsc::sync_channel(1);
        let (resume, paused) = std::sync::mpsc::channel();
        let mut merging = Merging {
            path: path.clone(),
            state: MergeState::Running {
                task: std::thread::spawn(move || {
                    text.merge_with_checkpoint(|state| {
                        parts_ready.send(state).expect("the owner is waiting");
                        paused
                            .recv_timeout(std::time::Duration::from_secs(10))
                            .expect("resume the merge after taking the checkpoint");
                    })?;
                    Ok(text)
                }),
                ready: Mutex::new(ready),
                snapshot: None,
            },
        };
        let state = merging.checkpoint().expect("parts are ready");
        let durable = state.durable_directories(&path);
        assert_eq!(durable, [path.join("part-0")]);
        let manifest = serde_json::to_vec(&state).expect("serialize text state");
        let directory = CheckpointDirectory {
            path: path.clone(),
            durable,
        };
        let files = [path.clone()];
        scratch
            .commit_with_directory(&files, Some(&directory), &manifest)
            .expect("save the parts");
        resume.send(()).expect("resume original merge");
        drop(merging.into_writer().expect("initial merge"));
        fs::write(path.join("merged/meta.json"), b"incomplete").expect("partial merge");
        let state = serde_json::from_slice(&manifest).expect("read checkpoint");
        drop(scratch);
        let scratch = Scratch::reopen(scratch_path, &files, 0).expect("reopen scratch");
        let restored =
            text_index::Writer::restore(&scratch, &budget, 16 << 20, &state).expect("restore text");
        let merged = restored.into_merged().expect("finish text after resume");
        let searcher = merged.index.reader().expect("reader").searcher();
        assert_eq!(searcher.num_docs(), 1);
    }

    #[test]
    fn a_failed_text_merge_keeps_its_committed_parts_for_resume() {
        let dir = TempDir::new("failed-text-merge");
        let scratch_path = dir.join("scratch");
        let scratch = Scratch::create(&scratch_path).expect("scratch");
        let budget = MemoryBudget::new(32 << 20);
        let mut text = text_index::Writer::create(&scratch, &budget, 16 << 20).expect("text");
        let document = prepared_address(&text);
        text.add_batch(vec![document], false).expect("add document");
        let path = text.path().to_path_buf();
        let merged = path.join("merged");
        let (parts_ready, ready) = std::sync::mpsc::sync_channel(1);
        let mut merging = Merging {
            path: path.clone(),
            state: MergeState::Running {
                task: std::thread::spawn(move || {
                    let state = text.state()?;
                    drop(text);
                    parts_ready.send(state).expect("the checkpoint is queued");
                    fs::create_dir_all(&merged)?;
                    fs::write(merged.join("meta.json"), b"incomplete")?;
                    Err(Error::Inconsistent(
                        "injected late text merge failure".into(),
                    ))
                }),
                ready: Mutex::new(ready),
                snapshot: None,
            },
        };
        merging.wait();
        let state = merging.checkpoint().expect("durable text parts");
        assert_eq!(merging.checkpoint().expect("still durable"), state);
        let durable = state.durable_directories(&path);
        assert_eq!(durable, [path.join("part-0")]);
        let directory = CheckpointDirectory {
            path: path.clone(),
            durable,
        };
        let manifest = serde_json::to_vec(&state).expect("serialize text state");
        let files = [path];
        scratch
            .commit_with_directory(&files, Some(&directory), &manifest)
            .expect("save the parts");
        assert!(matches!(
            merging.into_writer(),
            Err(Error::Inconsistent(message)) if message == "injected late text merge failure"
        ));

        drop(scratch);
        let scratch = Scratch::reopen(scratch_path, &files, 0).expect("reopen scratch");
        let state = serde_json::from_slice(&manifest).expect("read checkpoint");
        let restored =
            text_index::Writer::restore(&scratch, &budget, 16 << 20, &state).expect("restore text");
        let merged = restored.into_merged().expect("finish text after resume");
        let searcher = merged.index.reader().expect("reader").searcher();
        assert_eq!(searcher.num_docs(), 1);
    }

    #[test]
    fn a_poi_between_same_street_addresses_closes_the_text_group() {
        let dir = TempDir::new("mixed-text-batch");
        let root = dir.join("pack");
        let writer = Writer::create(&root).expect("writer");
        let mut preparer = writer.preparer();
        let poi = Record::Poi(PoiRecord {
            name: "Park Cafe".to_string(),
            alt_names: Vec::new(),
            category: "amenity:cafe".to_string(),
            address: None,
            geometry: point_geometry(-79.0, 43.0),
            location_precision: LocationPrecision::Point,
            source: SourceProvenance::osm(ObjectType::Node, 4),
            prominence: Default::default(),
            wikidata: None,
            brand: None,
            details: None,
            aliases: Vec::new(),
            gers_aliases: Vec::new(),
        });
        let batches = [
            vec![
                address_record(1, "10", "King Street"),
                address_record(2, "12", "King Street"),
            ],
            vec![
                address_record(3, "14", "King Street"),
                poi,
                address_record(5, "16", "King Street"),
                address_record(6, "18", "King Street"),
            ],
        ]
        .map(|batch| preparer.prepare(batch.into_iter().map(|record| (record, None)).collect()));
        let writer = writer
            .map(|writer, _| writer.commit_stream(batches, |_| Ok(())))
            .expect("commit");
        let (sealed, _) = writer.seal().expect("seal");
        let manifest = sealed.publish().expect("publish");
        assert_eq!(manifest.text_document_count, 3);
        let pack = Reader::open(&root).expect("pack");
        let index = text_index::open_text_index(pack.container()).expect("index");
        let searcher = index.reader().expect("index reader").searcher();
        let mut spans = Vec::new();
        for segment in searcher.segment_readers() {
            let fields = segment.fast_fields();
            let ids = fields.u64("record_id").expect("record ids");
            let counts = fields
                .u64(text_index::RECORD_COUNT_FIELD)
                .expect("record spans");
            spans.extend((0..segment.max_doc()).map(|doc| (ids.first(doc), counts.first(doc))));
        }
        spans.sort_unstable();
        assert_eq!(
            spans,
            [(Some(0), Some(3)), (Some(3), Some(1)), (Some(4), Some(2))]
        );
        assert_eq!(
            first_hit(&root, "14 King Street").as_deref(),
            Some("osm:node:3")
        );
        assert_eq!(
            first_hit(&root, "18 King Street").as_deref(),
            Some("osm:node:6")
        );
    }

    #[test]
    fn the_record_stream_returns_the_first_failed_batch_and_counts_earlier_writes() {
        let dir = TempDir::new("failed-record-stream");
        let root = dir.join("pack");
        let writer = Writer::create(&root).expect("writer");
        let mut preparer = writer.preparer();
        let mut broken = address_record(5, "14", "King Street");
        let Record::Address(address) = &mut broken else {
            unreachable!("the fixture creates an address");
        };
        address.geometry = point_geometry(f64::NAN, 43.0);
        let batches = [
            preparer.prepare(vec![(address_record(1, "10", "King Street"), None)]),
            preparer.prepare(vec![(broken, None)]),
            Err(Error::Decode("later source failure")),
        ];
        let mut committed = Vec::new();
        let error = writer
            .map(|writer, _| {
                writer.commit_stream(batches, |count| {
                    committed.push(count);
                    Ok(())
                })
            })
            .expect_err("invalid record is refused");
        assert!(matches!(
            error,
            Error::BadGeometry(message) if message == "record osm:node:5 has no finite display point"
        ));
        assert_eq!(committed, [1]);
    }

    #[test]
    fn what_a_generation_holds_drops_before_the_generation_removes_its_folder() {
        struct Holder {
            folder: PathBuf,
            found: Arc<std::sync::Mutex<Option<bool>>>,
        }
        impl Drop for Holder {
            fn drop(&mut self) {
                *self.found.lock().expect("found") = Some(self.folder.exists());
            }
        }
        let dir = TempDir::new("generation-drop");
        let generation = Generation::create(dir.join("pack")).expect("generation");
        let folder = generation.path().to_path_buf();
        let found = Arc::default();
        drop(InGeneration::new(
            generation,
            Holder {
                folder: folder.clone(),
                found: Arc::clone(&found),
            },
        ));
        assert_eq!(
            (*found.lock().expect("found"), folder.exists()),
            (Some(true), false)
        );
    }

    #[test]
    fn failed_osm_rebuild_preserves_published_pack() {
        let dir = TempDir::new("rebuild");
        let root = dir.join("pack");
        write_pack(&root, &[address_record(1, "10", "King Street")]);
        let generations = fs::read_dir(root.join("generations")).expect("dir").count();

        let result = crate::builder::build_osm_pack(&crate::builder::BuildOsmOptions {
            inputs: vec![root.join("missing.osm.pbf")],
            pack: root.clone(),
            ..crate::builder::BuildOsmOptions::default()
        });
        assert!(result.is_err());
        assert_eq!(first_hit(&root, "king").as_deref(), Some("osm:node:1"));
        assert_eq!(
            fs::read_dir(root.join("generations")).expect("dir").count(),
            generations,
            "the failed generation is removed"
        );
    }

    #[test]
    fn publishes_replacement_without_changing_existing_readers() {
        let dir = TempDir::new("publish");
        let root = dir.join("pack");
        write_pack(&root, &[address_record(1, "10", "King Street")]);
        let original = Reader::open(&root).expect("original reader");
        let searcher = TextSearcher::open(&root).expect("original searcher");

        let mut replacement = PackFixture::create(&root).expect("replacement");
        replacement
            .add(&address_record(2, "20", "Queen Street"), None)
            .expect("address");
        assert_eq!(first_hit(&root, "king").as_deref(), Some("osm:node:1"));
        replacement.finish().expect("publish");

        assert_eq!(first_hit(&root, "queen").as_deref(), Some("osm:node:2"));
        assert_eq!(
            original.record_summary(0).expect("original").id,
            "osm:node:1"
        );
        let hits = searcher
            .search(&TextSearchOptions {
                query: "king".into(),
                limit: 5,
                layer: None,
                countries: Vec::new(),
                focus: None,
                bbox: None,
            })
            .expect("existing searcher after publish");
        assert_eq!(hits[0].record.id, "osm:node:1");
    }

    #[test]
    fn validation_failure_does_not_publish_replacement() {
        let dir = TempDir::new("validation");
        let root = dir.join("pack");
        write_pack(&root, &[address_record(1, "10", "King Street")]);
        let published = fs::read(root.join("CURRENT")).expect("pointer");

        let mut replacement = PackFixture::create(&root).expect("replacement");
        replacement
            .add(&address_record(2, "20", "Queen Street"), None)
            .expect("address");
        let (sealed, _) = replacement.seal().expect("seal");
        let generation = sealed.generation().to_path_buf();
        let pack = generation.join(PACK_FILE);
        let mut bytes = fs::read(&pack).expect("read");
        let len = bytes.len();
        bytes[len - 1] ^= 0xff;
        fs::File::create(&pack)
            .and_then(|mut file| file.write_all(&bytes))
            .expect("corrupt");
        assert!(sealed.publish().is_err());
        assert_eq!(fs::read(root.join("CURRENT")).expect("pointer"), published);
        assert!(!generation.exists());
        assert_eq!(first_hit(&root, "king").as_deref(), Some("osm:node:1"));
    }

    #[test]
    fn publishing_refuses_a_pack_corrupted_inside_a_section() {
        let dir = TempDir::new("checksum");
        let root = dir.join("pack");
        write_pack(&root, &[address_record(1, "10", "King Street")]);
        let published = fs::read(root.join("CURRENT")).expect("pointer");

        let mut replacement = PackFixture::create(&root).expect("replacement");
        replacement
            .add(&address_record(2, "20", "Queen Street"), None)
            .expect("address");
        let (sealed, _) = replacement.seal().expect("seal");
        let pack = sealed.generation().join(PACK_FILE);
        let offset = Container::open(&pack).expect("open").sections()["records/strings"].offset;
        let mut bytes = fs::read(&pack).expect("read");
        let last = bytes.len() - 1;
        bytes[(offset as usize + 20).min(last)] ^= 0x55;
        fs::write(&pack, &bytes).expect("corrupt");

        let error = sealed.publish().unwrap_err();
        assert!(format!("{error:#}").contains("checksum"), "{error:#}");
        assert_eq!(fs::read(root.join("CURRENT")).expect("pointer"), published);
    }

    #[test]
    fn a_failure_after_the_pointer_switch_keeps_the_published_generation() {
        let dir = TempDir::new("switch-failure");
        let root = dir.join("pack");
        write_pack(&root, &[address_record(1, "10", "King Street")]);
        let mut replacement = PackFixture::create(&root).expect("replacement");
        replacement
            .add(&address_record(2, "20", "Queen Street"), None)
            .expect("address");
        let (sealed, _) = replacement.seal().expect("seal");

        publication::FAIL_AFTER_SWITCH.set(true);
        let result = sealed.publish();
        publication::FAIL_AFTER_SWITCH.set(false);
        assert!(result.is_err());
        assert_eq!(first_hit(&root, "queen").as_deref(), Some("osm:node:2"));
    }

    #[test]
    fn text_index_memory_fits_the_budget_and_waits_for_records() {
        let dir = TempDir::new("text-memory");
        let root = dir.join("pack");
        let memory = MemoryBudget::new(64 << 20);
        let writer = Writer::create_with(
            &root,
            &WriterOptions {
                memory: Arc::clone(&memory),
                text_index_memory_bytes: 16 << 20,
                ..WriterOptions::default()
            },
        )
        .expect("writer");
        assert_eq!(
            memory.used(),
            0,
            "nothing is reserved before records arrive"
        );
        let (writer, _) = writer
            .write(&address_record(1, "10", "King Street"), None)
            .expect("address");
        assert!(memory.used() > 0);
        assert!(
            memory.peak() <= memory.limit(),
            "peak {} of {}",
            memory.peak(),
            memory.limit()
        );
        writer.finish().expect("finish");
        assert_eq!(first_hit(&root, "king").as_deref(), Some("osm:node:1"));
    }

    #[test]
    fn rejects_paths_without_a_pack() {
        let root = TempDir::new("empty");
        assert!(Reader::open(&root).is_err());
    }
}
