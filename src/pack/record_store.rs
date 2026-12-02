mod strings;

use std::{
    collections::BTreeMap,
    fs::File,
    io::{BufReader, BufWriter, Read, Write},
    path::PathBuf,
    sync::Arc,
};

use crate::error::{Error, Result};
use geojson::{Geometry, GeometryValue};
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    api::Address,
    container::{self, Container},
    extsort::{Delta, ExternalSorter, Scratch, ScratchFile, Spill, Spool},
    licences::Licence,
    memory::{Budget, MAX_DERIVED_BUDGET_BYTES, Reservation},
    pack::RecordId,
    parse::lattice::CountryCode,
    record::{
        AccessPoint, AddressComponents, AddressRecord, Brand, Building, Contact,
        DERIVED_FROM_ADDRESS_RECORDS, DatasetMeta, DerivedSourceProvenance, Entrance, Extent,
        InterpolationAddressComponents, InterpolationRange, InterpolationRecord, Layer,
        LocationPrecision, OSM_DATASET, ObjectType, PlaceRecord, PoiDetails, PoiRecord,
        PostcodeRecord, Prominence, Record, RoadClass, SourceProvenance, StreetRecord,
        point_geometry,
    },
    util::{
        bits::{BitReader, BitWriter, Code, get, get_rice_run, put_rice_run, width as bit_width},
        codec::{
            get_bytes, get_front, get_i64, get_opt_string, get_str, get_u8, get_u32, get_u64,
            put_bytes, put_front, put_i64, put_opt_str, put_str, put_u64, read_u64_le, unzigzag,
            zigzag,
        },
        geo::{box_around, line_geometry, line_parts, narrowest_box},
    },
};

pub const SECTION_INDEX: &str = "records/index";
pub const SECTION_BLOCKS: &str = "records/blocks";
pub const SECTION_DATASETS: &str = "records/datasets";
const SECTION_PARCEL_DATASETS: &str = "records/parcel_datasets";
const PARCEL_DATASETS_VERSION: u32 = 1;
pub const SECTION_STRINGS: &str = "records/strings";
pub const RECORDS_VERSION: u32 = 18;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CatalogueId {
    pub record_id: RecordId,
    pub object_type: ObjectType,
    pub object_id: i64,
    pub street: bool,
}

pub const BLOCK_RECORDS: u64 = 64;
const LABEL: &str = "pack-records";
const STRING_SORT_LABEL: &str = "records-strings";
const STRING_IDS_LABEL: &str = "records-string-ids";
const UNIQUE_STRINGS_LABEL: &str = "records-unique-strings";
const TRANSCODE_BATCH: u64 = 4096;
const DICTIONARY_ENTRY_OVERHEAD: usize = 48;
pub const SEGMENT_RECORDS: u64 = 1 << 20;
const DICTIONARY_BUDGET_FRACTION: usize = 8;
const COORDINATE_SCALE: f64 = 10_000_000.0;
const BLOCK_HEADER_BYTES: usize = 17;
const COLUMN_LENGTH_BITS: u32 = 13;
const BLOCK_CENTROIDS: u8 = 1;
const BLOCK_WAYS: u8 = 2;
const BLOCK_RELATIONS: u8 = 4;
const BLOCK_DISPUTED: u8 = 8;

const TAG_LAYER_MASK: u8 = 0x0f;
const TAG_CENTROID: u8 = 0x10;
const TAG_LINE: u8 = 0x20;
const TAG_SOURCE_SHIFT: u8 = 6;
const POI_EXTENT: u8 = 1 << 4;
const POI_ACCESS: u8 = 1 << 5;
const POI_CUISINE: u8 = 1 << 6;
const POI_FAX: u8 = 1 << 7;
const ADDRESS_DETAILS: u8 = 1 << 7;
const DETAIL_ACCESS: u8 = 1;
const DETAIL_BUILDING: u8 = 2;
const DETAIL_BUILDING_NAME: u8 = 4;
const DETAIL_BLOCK_NUMBER: u8 = 8;
const NUMBER_TEXT: u64 = 1;
const NUMBER_UNIT: u64 = 2;
const NUMBER_SHIFT: u32 = 2;
const ADDRESS_UNIT_FIELD: u8 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceKind {
    Node = 0,
    Way = 1,
    Relation = 2,
    Other = 3,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextRef {
    pub tuple_id: u32,
    pub ambiguous: bool,
}

impl ContextRef {
    fn code(context: Option<Self>) -> u64 {
        context.map_or(0, |context| {
            (u64::from(context.tuple_id) + 1) << 1 | u64::from(context.ambiguous)
        })
    }

    fn of_code(code: u64) -> Result<Option<Self>> {
        if code == 0 {
            return Ok(None);
        }
        let tuple_id = (code >> 1)
            .checked_sub(1)
            .and_then(|tuple| u32::try_from(tuple).ok())
            .ok_or(Error::Decode("context id out of range"))?;
        Ok(Some(Self {
            tuple_id,
            ambiguous: code & 1 == 1,
        }))
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Summary {
    pub id: String,
    pub layer: String,
    pub name: String,
    pub label: String,
    #[serde(skip_serializing_if = "Address::is_empty")]
    pub address: Address,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub road_class: Option<RoadClass>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub brand: Option<Brand>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contact: Option<Contact>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opening_hours: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cuisine: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bbox: Option<[f64; 4]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub street_postcode: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub access: Vec<AccessPoint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub building: Option<Building>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub point: Option<Point>,
    pub source: Source,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq)]
pub struct Point {
    pub lon: f64,
    pub lat: f64,
    pub precision: PointPrecision,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PointPrecision {
    Point,
    Centroid,
    Estimated,
    RepresentativePoint,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq, utoipa::ToSchema)]
pub struct Source {
    pub dataset: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object_type: Option<ObjectType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub derived_from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record_count: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ContextRecord {
    pub id: String,
    pub layer: String,
    pub label: String,
    pub name: String,
    pub postcode: Option<String>,
    pub point: Option<Point>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub layer: Layer,
    pub lon_e7: i32,
    pub lat_e7: i32,
    pub context: Option<ContextRef>,
    pub disputed: bool,
    centroid: bool,
    line: bool,
    source_kind: SourceKind,
    source_value: u64,
    dataset: Option<u32>,
    gers: Option<u32>,
}

impl Header {
    pub fn lon(&self) -> f64 {
        dequantize(self.lon_e7)
    }

    pub fn lat(&self) -> f64 {
        dequantize(self.lat_e7)
    }

    pub fn has_line(&self) -> bool {
        self.line
    }

    fn point(&self) -> Point {
        let precision = if self.line {
            PointPrecision::RepresentativePoint
        } else if matches!(self.layer, Layer::Address | Layer::Poi) && !self.centroid {
            PointPrecision::Point
        } else {
            PointPrecision::Centroid
        };
        Point {
            lon: self.lon(),
            lat: self.lat(),
            precision,
        }
    }

    pub(crate) fn object(&self) -> Result<(ObjectType, i64)> {
        let object_type = match (self.source_kind, self.dataset) {
            (SourceKind::Node, _) => ObjectType::Node,
            (SourceKind::Way, _) => ObjectType::Way,
            (SourceKind::Relation, _) => ObjectType::Relation,
            (SourceKind::Other, Some(_)) => ObjectType::Row,
            (SourceKind::Other, None) => {
                return Err(Error::Inconsistent(
                    "derived record has no source object".into(),
                ));
            }
        };
        Ok((object_type, unzigzag(self.source_value)))
    }

    fn dataset<'a>(&self, datasets: &'a [String]) -> Result<&'a str> {
        match self.dataset {
            None => Ok(OSM_DATASET),
            Some(index) => datasets
                .get(index as usize)
                .map(String::as_str)
                .ok_or(Error::Decode("record names an unknown dataset")),
        }
    }

    fn record_id(&self, datasets: &[String]) -> Result<String> {
        let (object_type, object_id) = self.object()?;
        Ok(crate::labels::record_id(
            self.dataset(datasets)?,
            object_type,
            object_id,
        ))
    }

    fn source(&self, datasets: &[String]) -> Result<Source> {
        if self.source_kind == SourceKind::Other && self.dataset.is_none() {
            return Ok(Source {
                dataset: "osm".into(),
                object_type: None,
                object_id: None,
                derived_from: Some(DERIVED_FROM_ADDRESS_RECORDS.into()),
                record_count: Some(self.source_value),
            });
        }
        let (object_type, object_id) = self.object()?;
        Ok(Source {
            dataset: self.dataset(datasets)?.to_string(),
            object_type: Some(object_type),
            object_id: Some(object_id),
            derived_from: None,
            record_count: None,
        })
    }

    fn provenance(&self, datasets: &[String]) -> Result<SourceProvenance> {
        let (object_type, object_id) = self.object()?;
        Ok(match self.dataset {
            None => SourceProvenance::osm(object_type, object_id),
            Some(_) => SourceProvenance::imported(self.dataset(datasets)?, object_id),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriterState {
    blocks: (String, u64),
    record_count: u64,
    segments: Vec<(u64, u64)>,
    string_count: u64,
    strings_len: u64,
    strings: (String, u64),
    string_ends: (String, u64),
    datasets: Vec<String>,
    dataset_meta: BTreeMap<String, DatasetMeta>,
}

#[derive(Debug)]
pub struct Writer {
    scratch: Arc<Scratch>,
    budget: Arc<Budget>,
    blocks: BufWriter<ScratchFile>,
    block: PendingBlock,
    record_count: u64,
    strings: StringTable,
    body: Vec<u8>,
    refs: Vec<u32>,
    run: AddressRun,
    datasets: Vec<String>,
    dataset_meta: BTreeMap<String, DatasetMeta>,
}

#[derive(Debug, Default)]
struct PendingBlock {
    base: (i32, i32),
    slots: u64,
    continued: u64,
    centroids: u64,
    ways: u64,
    relations: u64,
    disputed: u64,
    plain_count: u64,
    plain: Vec<u8>,
    continuations: Vec<u8>,
    first: Option<(u64, u64)>,
    payload: Vec<u8>,
}

impl PendingBlock {
    fn flush(&mut self, out: &mut impl Write) -> Result<()> {
        if self.slots == 0 {
            return Ok(());
        }
        let payload = &mut self.payload;
        payload.clear();
        put_i64(payload, i64::from(self.base.0));
        put_i64(payload, i64::from(self.base.1));
        put_u64(payload, self.slots);
        for bitmap in [
            self.continued,
            self.centroids,
            self.ways,
            self.relations,
            self.disputed,
        ] {
            put_u64(payload, bitmap);
        }
        let (context, source) = self.first.unwrap_or_default();
        put_u64(payload, context);
        put_u64(payload, source);
        put_u64(payload, self.plain_count);
        payload.extend_from_slice(&self.plain);
        put_u64(payload, u64::from(self.continued.count_ones()));
        payload.extend_from_slice(&self.continuations);
        out.write_all(&(payload.len() as u64).to_le_bytes())?;
        out.write_all(payload)?;
        self.slots = 0;
        self.continued = 0;
        self.centroids = 0;
        self.ways = 0;
        self.relations = 0;
        self.disputed = 0;
        self.plain_count = 0;
        self.plain.clear();
        self.continuations.clear();
        self.first = None;
        Ok(())
    }
}

#[derive(Debug, Default)]
struct AddressRun {
    open: bool,
    street: Option<String>,
    place: Option<String>,
    locality: Option<String>,
    region: Option<String>,
    postcode: Option<String>,
    country: Option<String>,
    areas: Vec<String>,
    block_number_len: Option<std::num::NonZeroU16>,
    street_postcodes: Vec<String>,
    building: Option<Building>,
    dataset: Option<String>,
    context: Option<ContextRef>,
    point: (i32, i32),
    object_id: i64,
    number: u32,
}

impl AddressRun {
    fn continues(&self, record: &AddressRecord, context: Option<ContextRef>) -> bool {
        let address = &record.address;
        self.open
            && self.dataset.as_deref() == imported_dataset(record)
            && self.context == context
            && self.street == address.street
            && self.place == address.place
            && self.locality == address.locality
            && self.region == address.region
            && self.postcode == address.postcode
            && self.country == address.country
            && self.areas == address.areas
            && self.block_number_len == address.block_number_len
            && self.street_postcodes == record.street_postcodes
            && self.building == record.building
            && record.access.is_empty()
    }

    fn start(&mut self, record: &AddressRecord, context: Option<ContextRef>, point: (i32, i32)) {
        let address = &record.address;
        self.open = true;
        self.street.clone_from(&address.street);
        self.place.clone_from(&address.place);
        self.locality.clone_from(&address.locality);
        self.region.clone_from(&address.region);
        self.postcode.clone_from(&address.postcode);
        self.country.clone_from(&address.country);
        self.areas.clone_from(&address.areas);
        self.block_number_len = address.block_number_len;
        self.street_postcodes.clone_from(&record.street_postcodes);
        self.building.clone_from(&record.building);
        match imported_dataset(record) {
            Some(dataset) => {
                let held = self.dataset.get_or_insert_default();
                held.clear();
                held.push_str(dataset);
            }
            None => self.dataset = None,
        }
        self.context = context;
        self.point = point;
        self.object_id = record.source.object_id;
        self.number = plain_number(&address.number).unwrap_or(0);
    }
}

fn imported_dataset(record: &AddressRecord) -> Option<&str> {
    (record.source.object_type == ObjectType::Row).then_some(record.source.dataset.as_str())
}

fn plain_number(number: &str) -> Option<u32> {
    let canonical = !number.is_empty()
        && number.bytes().all(|byte| byte.is_ascii_digit())
        && (number.len() == 1 || !number.starts_with('0'));
    canonical.then(|| number.parse().ok()).flatten()
}

#[derive(Debug)]
struct StringTable {
    ids: FxHashMap<Box<str>, u32>,
    memory: Reservation,
    memory_share: usize,
    segment_records: u64,
    segments: Vec<(u64, u64)>,
    count: u64,
    bytes_len: u64,
    bytes: BufWriter<ScratchFile>,
    ends: BufWriter<ScratchFile>,
}

impl StringTable {
    fn id(&mut self, value: &str) -> Result<u32> {
        if let Some(&id) = self.ids.get(value) {
            return Ok(id);
        }
        let id = u32::try_from(self.ids.len())
            .map_err(|_| Error::Inconsistent("string segment is full".into()))?;
        self.bytes.write_all(value.as_bytes())?;
        self.bytes_len += value.len() as u64;
        self.ends.write_all(&self.bytes_len.to_le_bytes())?;
        self.count += 1;
        self.ids.insert(value.into(), id);
        let bytes = value.len() + DICTIONARY_ENTRY_OVERHEAD;
        if !self.memory.try_grow(bytes) {
            self.memory.force_grow(bytes);
        }
        Ok(id)
    }

    fn start_segment(&mut self, first_record: u64) {
        self.ids = FxHashMap::default();
        self.memory.release_all();
        self.segments.push((first_record, self.count));
    }

    fn segment_full(&self, record_id: u64) -> bool {
        let Some((first_record, _)) = self.segments.last() else {
            return true;
        };
        record_id - first_record >= self.segment_records || self.memory.bytes() >= self.memory_share
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Interned {
    text: Vec<u8>,
    index: u64,
}

impl Spill for Interned {
    fn encode(&self, out: &mut Vec<u8>) {
        put_bytes(out, &self.text);
        put_u64(out, self.index);
    }

    fn decode(input: &mut &[u8]) -> Result<Self> {
        Ok(Self {
            text: get_bytes(input)?.to_vec(),
            index: get_u64(input)?,
        })
    }

    fn resident_bytes(&self) -> usize {
        std::mem::size_of::<Self>() + self.text.capacity()
    }

    fn encode_after(&self, delta: &mut Delta, out: &mut Vec<u8>) {
        put_front(out, delta, &self.text);
        put_u64(out, self.index);
    }

    fn decode_after(delta: &mut Delta, input: &mut &[u8]) -> Result<Self> {
        Ok(Self {
            text: get_front(input, delta)?.to_vec(),
            index: get_u64(input)?,
        })
    }
}

impl Writer {
    pub fn create(scratch: &Arc<Scratch>, budget: &Arc<Budget>) -> Result<Self> {
        let create = |name: &str| -> Result<BufWriter<ScratchFile>> {
            Ok(BufWriter::with_capacity(
                1 << 20,
                ScratchFile::create(scratch, LABEL, name)?,
            ))
        };
        Ok(Self {
            scratch: Arc::clone(scratch),
            budget: Arc::clone(budget),
            blocks: create("records-blocks.bin")?,
            block: PendingBlock::default(),
            record_count: 0,
            strings: StringTable {
                ids: FxHashMap::default(),
                memory: Reservation::empty(budget),
                memory_share: budget.limit() / DICTIONARY_BUDGET_FRACTION,
                segment_records: SEGMENT_RECORDS,
                segments: Vec::new(),
                count: 0,
                bytes_len: 0,
                bytes: create("records-strings.bin")?,
                ends: create("records-string-ends.bin")?,
            },
            body: Vec::new(),
            refs: Vec::new(),
            run: AddressRun::default(),
            datasets: Vec::new(),
            dataset_meta: BTreeMap::new(),
        })
    }

    pub fn record_count(&self) -> u64 {
        self.record_count
    }

    pub fn string_count(&self) -> u64 {
        self.strings.count
    }

    pub fn state(&mut self) -> Result<WriterState> {
        self.block.flush(&mut self.blocks)?;
        let file = |file: &mut BufWriter<ScratchFile>| -> Result<(String, u64)> {
            file.flush()?;
            Ok((file.get_ref().name(), file.get_ref().bytes()))
        };
        Ok(WriterState {
            blocks: file(&mut self.blocks)?,
            record_count: self.record_count,
            segments: self.strings.segments.clone(),
            string_count: self.strings.count,
            strings_len: self.strings.bytes_len,
            strings: file(&mut self.strings.bytes)?,
            string_ends: file(&mut self.strings.ends)?,
            datasets: self.datasets.clone(),
            dataset_meta: self.dataset_meta.clone(),
        })
    }

    pub fn set_dataset_meta(&mut self, meta: BTreeMap<String, DatasetMeta>) {
        self.dataset_meta = meta;
    }

    pub fn parcel_datasets(&self) -> Vec<String> {
        self.dataset_meta
            .iter()
            .filter(|(_, meta)| meta.parcels)
            .map(|(name, _)| name.clone())
            .collect()
    }

    pub fn files(&self) -> Vec<PathBuf> {
        [&self.blocks, &self.strings.bytes, &self.strings.ends]
            .into_iter()
            .map(|file| file.get_ref().path().to_path_buf())
            .collect()
    }

    pub fn restore(
        scratch: &Arc<Scratch>,
        budget: &Arc<Budget>,
        state: &WriterState,
    ) -> Result<Self> {
        let reopen = |(name, bytes): &(String, u64)| -> Result<BufWriter<ScratchFile>> {
            Ok(BufWriter::with_capacity(
                1 << 20,
                ScratchFile::reopen(scratch, LABEL, name, *bytes)?,
            ))
        };
        Ok(Self {
            scratch: Arc::clone(scratch),
            budget: Arc::clone(budget),
            blocks: reopen(&state.blocks)?,
            block: PendingBlock::default(),
            record_count: state.record_count,
            strings: StringTable {
                ids: FxHashMap::default(),
                memory: Reservation::empty(budget),
                memory_share: budget.limit() / DICTIONARY_BUDGET_FRACTION,
                segment_records: SEGMENT_RECORDS,
                segments: state.segments.clone(),
                count: state.string_count,
                bytes_len: state.strings_len,
                bytes: reopen(&state.strings)?,
                ends: reopen(&state.string_ends)?,
            },
            body: Vec::new(),
            refs: Vec::new(),
            run: AddressRun::default(),
            datasets: state.datasets.clone(),
            dataset_meta: state.dataset_meta.clone(),
        })
    }

    #[cfg(test)]
    fn with_segment_records(mut self, segment_records: u64) -> Self {
        self.strings.segment_records = segment_records;
        self
    }

    pub fn resident_strings(&self) -> usize {
        self.strings.ids.len()
    }

    pub fn write(&mut self, record: &Record, context: Option<ContextRef>) -> Result<RecordId> {
        let [lon, lat] = record.display_point().ok_or_else(|| {
            Error::BadGeometry(format!(
                "record {} has no finite display point",
                record.id()
            ))
        })?;
        let point = (quantize(lon)?, quantize(lat)?);
        if self.record_count.is_multiple_of(BLOCK_RECORDS) {
            if self.strings.segment_full(self.record_count) {
                self.strings.start_segment(self.record_count);
            }
            self.block.flush(&mut self.blocks)?;
            self.block.base = point;
            self.run.open = false;
        }

        let mut body = std::mem::take(&mut self.body);
        body.clear();
        self.refs.clear();
        let slot = 1u64 << self.block.slots;
        if let Record::Address(address) = record
            && address.disputed
        {
            self.block.disputed |= slot;
        }
        match record {
            Record::Address(address) if self.run.continues(address, context) => {
                self.encode_continuation(address, point)?;
                let block = &mut self.block;
                block.continued |= slot;
                if address.location_precision == LocationPrecision::Centroid {
                    block.centroids |= slot;
                }
                match address.source.object_type {
                    ObjectType::Node | ObjectType::Row => {}
                    ObjectType::Way => block.ways |= slot,
                    ObjectType::Relation => block.relations |= slot,
                }
            }
            _ => {
                self.encode_body(&mut body, record, point, context)?;
                let block = &mut self.block;
                put_bytes(&mut block.plain, &body);
                put_u64(&mut block.plain, self.refs.len() as u64);
                for id in &self.refs {
                    put_u64(&mut block.plain, u64::from(*id));
                }
                block.plain_count += 1;
                match record {
                    Record::Address(address) => self.run.start(address, context, point),
                    _ => self.run.open = false,
                }
            }
        }
        self.block.slots += 1;
        self.body = body;

        let id = self.record_count;
        self.record_count += 1;
        Ok(id)
    }

    fn put_string(&mut self, value: &str) -> Result<()> {
        let id = self.strings.id(value)?;
        self.refs.push(id);
        Ok(())
    }

    fn encode_body(
        &mut self,
        out: &mut Vec<u8>,
        record: &Record,
        point: (i32, i32),
        context: Option<ContextRef>,
    ) -> Result<()> {
        let line = line_coordinates(record.geometry())?;
        let (source_kind, source_value) = match record {
            Record::Address(record) => osm_source(&record.source),
            Record::Interpolation(record) => osm_source(&record.source),
            Record::Street(record) => osm_source(&record.source),
            Record::Place(_, record) => osm_source(&record.source),
            Record::Poi(record) => osm_source(&record.source),
            Record::Postcode(record) => (SourceKind::Other, record.source.record_count),
        };
        let precision = match record {
            Record::Address(address) => Some(address.location_precision),
            Record::Poi(poi) => Some(poi.location_precision),
            _ => None,
        };
        let centroid = precision == Some(LocationPrecision::Centroid);
        let mut tag = layer_code(record.layer()) | (source_kind as u8) << TAG_SOURCE_SHIFT;
        if centroid {
            tag |= TAG_CENTROID;
        }
        if line.is_some() {
            tag |= TAG_LINE;
        }
        out.push(tag);
        put_i64(out, i64::from(point.0) - i64::from(self.block.base.0));
        put_i64(out, i64::from(point.1) - i64::from(self.block.base.1));
        let context = ContextRef::code(context);
        match self.block.first {
            None => {
                self.block.first = Some((context, source_value));
            }
            Some((first_context, first_source)) => {
                put_i64(out, context.wrapping_sub(first_context) as i64);
                put_i64(
                    out,
                    unzigzag(source_value).wrapping_sub(unzigzag(first_source)),
                );
            }
        }
        match record {
            Record::Address(record) if record.source.object_type == ObjectType::Row => {
                put_u64(out, u64::from(self.dataset_id(&record.source.dataset)?));
            }
            Record::Poi(record) if record.source.object_type == ObjectType::Row => {
                let gers = record
                    .source
                    .gers()
                    .ok_or(Error::Decode("imported POI has no GERS ID"))?;
                put_u64(out, u64::from(self.dataset_id(&record.source.dataset)?));
                self.put_string(gers)?;
            }
            _ => {}
        }

        match record {
            Record::Address(record) => {
                let present_at = self.put_address(out, &record.address)?;
                self.put_strings(out, &record.street_postcodes)?;
                let name = record
                    .building
                    .as_ref()
                    .and_then(|building| building.name.as_deref());
                let mut details = 0;
                if !record.access.is_empty() {
                    details |= DETAIL_ACCESS;
                }
                if record.building.is_some() {
                    details |= DETAIL_BUILDING;
                }
                if name.is_some() {
                    details |= DETAIL_BUILDING_NAME;
                }
                if record.address.block_number_len.is_some() {
                    details |= DETAIL_BLOCK_NUMBER;
                }
                if details != 0 {
                    out[present_at] |= ADDRESS_DETAILS;
                    out.push(details);
                    if let Some(name) = name {
                        self.put_string(name)?;
                    }
                    if let Some(length) = record.address.block_number_len {
                        put_u64(out, u64::from(length.get()));
                    }
                    if !record.access.is_empty() {
                        self.put_access(out, point, &record.access)?;
                    }
                }
            }
            Record::Poi(record) => {
                self.put_string(&record.name)?;
                self.put_string(&record.category)?;
                self.put_strings(out, &record.alt_names)?;
                out.push(record.prominence.to_byte());
                out.push(record.prominence.importance);
                put_u64(out, record.wikidata.map_or(0, u64::from));
                put_aliases(out, &record.aliases, &record.gers_aliases)?;
                match &record.brand {
                    Some(brand) => {
                        put_u64(out, 1);
                        self.put_string(&brand.name)?;
                        put_u64(out, brand.wikidata.map_or(0, u64::from));
                    }
                    None => put_u64(out, 0),
                }
                let contact = record.contact();
                let details_at = out.len();
                self.put_optional_strings(
                    out,
                    &[
                        contact.and_then(|contact| contact.phone.as_deref()),
                        contact.and_then(|contact| contact.website.as_deref()),
                        contact.and_then(|contact| contact.email.as_deref()),
                        record.opening_hours(),
                    ],
                )?;
                if let Some(extent) = record.extent() {
                    out[details_at] |= POI_EXTENT;
                    for (side, at) in extent.into_iter().zip([point.0, point.1, point.0, point.1]) {
                        put_i64(out, i64::from(side) - i64::from(at));
                    }
                }
                if !record.access().is_empty() {
                    out[details_at] |= POI_ACCESS;
                    self.put_access(out, point, record.access())?;
                }
                if !record.cuisine().is_empty() {
                    out[details_at] |= POI_CUISINE;
                    self.put_strings(out, record.cuisine())?;
                }
                if let Some(fax) = contact.and_then(|contact| contact.fax.as_deref()) {
                    out[details_at] |= POI_FAX;
                    self.put_string(fax)?;
                }
                match &record.address {
                    Some(address) => {
                        out.push(1);
                        let present_at = self.put_address(out, address)?;
                        if let Some(length) = address.block_number_len {
                            out[present_at] |= ADDRESS_DETAILS;
                            put_u64(out, u64::from(length.get()));
                        }
                    }
                    None => out.push(0),
                }
            }
            Record::Interpolation(record) => {
                let address = &record.address;
                self.put_optional_strings(
                    out,
                    &[
                        address.street.as_deref(),
                        address.place.as_deref(),
                        address.locality.as_deref(),
                        address.region.as_deref(),
                        address.postcode.as_deref(),
                        address.country.as_deref(),
                    ],
                )?;
                let range = &record.interpolation;
                self.put_string(&range.kind)?;
                put_u64(out, u64::from(range.start));
                put_u64(out, u64::from(range.end.wrapping_sub(range.start)));
                put_u64(out, u64::from(range.step));
                put_i64(out, record.anchor_node_ids[0]);
                put_i64(out, record.anchor_node_ids[1]);
            }
            Record::Street(record) => {
                self.put_string(&record.name)?;
                self.put_strings(out, &record.alt_names)?;
                self.put_optional_strings(out, &[record.locality.as_deref()])?;
                out.push(record.road_class.to_byte());
                put_other_ways(out, record.source.object_id, &record.other_ways)?;
            }
            Record::Postcode(record) => {
                if record.source.derived_from != DERIVED_FROM_ADDRESS_RECORDS {
                    return Err(Error::Inconsistent(format!(
                        "unsupported postcode source {}",
                        record.source.derived_from
                    )));
                }
                self.put_string(&record.postcode)?;
                put_u64(
                    out,
                    record.country.map_or(0, |country| country.to_u16().into()),
                );
            }
            Record::Place(_, record) => {
                self.put_string(&record.name)?;
                self.put_string(&record.place_type)?;
                self.put_strings(out, &record.alt_names)?;
                out.push(record.prominence.to_byte());
                out.push(record.prominence.importance);
                put_u64(out, record.wikidata.map_or(0, u64::from));
            }
        }

        if let Some(parts) = line {
            put_line(out, point, &parts);
        }
        Ok(())
    }

    fn dataset_id(&mut self, dataset: &str) -> Result<u32> {
        let index = match self.datasets.iter().position(|known| known == dataset) {
            Some(index) => index,
            None => {
                self.datasets.push(dataset.to_string());
                self.datasets.len() - 1
            }
        };
        u32::try_from(index).map_err(|_| Error::Inconsistent("too many imported datasets".into()))
    }

    fn encode_continuation(&mut self, record: &AddressRecord, point: (i32, i32)) -> Result<()> {
        let address = &record.address;
        let number = match plain_number(&address.number) {
            Some(number) => {
                let delta = zigzag(i64::from(number) - i64::from(self.run.number));
                self.run.number = number;
                delta << NUMBER_SHIFT
            }
            None => u64::from(self.strings.id(&address.number)?) << NUMBER_SHIFT | NUMBER_TEXT,
        };
        let unit = address
            .unit
            .as_deref()
            .map(|unit| self.strings.id(unit))
            .transpose()?;
        let run = &mut self.run;
        let out = &mut self.block.continuations;
        put_i64(out, i64::from(point.0) - i64::from(run.point.0));
        put_i64(out, i64::from(point.1) - i64::from(run.point.1));
        put_i64(out, record.source.object_id.wrapping_sub(run.object_id));
        put_u64(out, number | if unit.is_some() { NUMBER_UNIT } else { 0 });
        if let Some(unit) = unit {
            put_u64(out, u64::from(unit));
        }
        run.point = point;
        run.object_id = record.source.object_id;
        Ok(())
    }

    fn put_address(&mut self, out: &mut Vec<u8>, address: &AddressComponents) -> Result<usize> {
        self.put_string(&address.number)?;
        let present_at = out.len();
        self.put_optional_strings(
            out,
            &[
                address.street.as_deref(),
                address.place.as_deref(),
                address.unit.as_deref(),
                address.locality.as_deref(),
                address.region.as_deref(),
                address.postcode.as_deref(),
                address.country.as_deref(),
            ],
        )?;
        self.put_strings(out, &address.areas)?;
        Ok(present_at)
    }

    fn put_access(
        &mut self,
        out: &mut Vec<u8>,
        point: (i32, i32),
        access: &[Entrance],
    ) -> Result<()> {
        put_u64(out, access.len() as u64);
        for entrance in access {
            put_i64(out, i64::from(entrance.at[0]) - i64::from(point.0));
            put_i64(out, i64::from(entrance.at[1]) - i64::from(point.1));
            self.put_string(&entrance.kind)?;
        }
        Ok(())
    }

    fn put_strings(&mut self, out: &mut Vec<u8>, values: &[String]) -> Result<()> {
        put_u64(out, values.len() as u64);
        for value in values {
            self.put_string(value)?;
        }
        Ok(())
    }

    fn put_optional_strings(&mut self, out: &mut Vec<u8>, values: &[Option<&str>]) -> Result<()> {
        let mut present = 0u8;
        for (bit, value) in values.iter().enumerate() {
            if value.is_some() {
                present |= 1 << bit;
            }
        }
        out.push(present);
        for value in values.iter().flatten() {
            self.put_string(value)?;
        }
        Ok(())
    }

    pub fn finish(mut self, pack: &mut container::Writer) -> Result<()> {
        self.block.flush(&mut self.blocks)?;
        self.blocks.flush()?;
        self.strings.bytes.flush()?;
        self.strings.ends.flush()?;

        let ids = self.write_strings(pack)?;

        let mut datasets = Vec::new();
        let mut parcels = Vec::with_capacity(self.datasets.len());
        put_u64(&mut datasets, self.datasets.len() as u64);
        for dataset in &self.datasets {
            put_str(&mut datasets, dataset);
            let meta = self.dataset_meta.get(dataset);
            let licence = meta
                .and_then(|meta| meta.licence.clone())
                .or_else(|| crate::licences::of(dataset));
            parcels.push(u8::from(meta.is_some_and(|meta| meta.parcels)));
            datasets.push(u8::from(licence.is_some()));
            if let Some(licence) = licence {
                put_str(&mut datasets, &licence.name);
                put_opt_str(&mut datasets, licence.url.as_deref());
                put_opt_str(&mut datasets, licence.attribution.as_deref());
            }
        }
        pack.add(SECTION_DATASETS, RECORDS_VERSION, &datasets)?;
        if parcels.contains(&1) {
            pack.add(SECTION_PARCEL_DATASETS, PARCEL_DATASETS_VERSION, &parcels)?;
        }

        self.write_blocks(pack, ids)
    }

    fn sorter_share(&self) -> usize {
        self.budget.limit().min(MAX_DERIVED_BUDGET_BYTES)
    }

    fn write_strings(
        &self,
        pack: &mut container::Writer,
    ) -> Result<crate::extsort::Sorted<(u64, u64)>> {
        let mut sorter = ExternalSorter::<Interned>::new(
            &self.scratch,
            STRING_SORT_LABEL,
            &self.budget,
            self.sorter_share(),
        );
        let mut text =
            BufReader::with_capacity(1 << 20, File::open(self.strings.bytes.get_ref().path())?);
        let mut ends =
            BufReader::with_capacity(1 << 20, File::open(self.strings.ends.get_ref().path())?);
        let mut start = 0u64;
        for index in 0..self.strings.count {
            let mut end = [0; 8];
            ends.read_exact(&mut end)?;
            let end = u64::from_le_bytes(end);
            let len = end
                .checked_sub(start)
                .and_then(|len| usize::try_from(len).ok())
                .ok_or_else(|| Error::Inconsistent("record string offsets go back".into()))?;
            let mut bytes = vec![0; len];
            text.read_exact(&mut bytes)?;
            sorter.push(Interned { text: bytes, index })?;
            start = end;
        }

        let mut unique = Spool::<Interned>::create(&self.scratch, UNIQUE_STRINGS_LABEL)?;
        let mut ids = ExternalSorter::<(u64, u64)>::new(
            &self.scratch,
            STRING_IDS_LABEL,
            &self.budget,
            self.sorter_share(),
        );
        let mut sampler = strings::Sampler::new(self.strings.count);
        let mut previous: Option<Vec<u8>> = None;
        let mut unique_count = 0u64;
        for item in sorter.finish()? {
            let item = item?;
            if previous.as_deref() != Some(item.text.as_slice()) {
                sampler.push(&item.text);
                unique.write(&Interned {
                    text: item.text.clone(),
                    index: unique_count,
                })?;
                unique_count += 1;
                previous = Some(item.text);
            }
            ids.push((item.index, unique_count - 1))?;
        }
        if u32::try_from(unique_count).is_err() {
            return Err(Error::Inconsistent(
                "the Pack holds more strings than a record can name".into(),
            ));
        }

        let compressor = sampler.train();
        pack.begin(SECTION_STRINGS, RECORDS_VERSION)?;
        pack.write_all(&strings::header(&compressor, unique_count))?;
        let directory = BufWriter::new(ScratchFile::create(
            &self.scratch,
            LABEL,
            "records-string-directory.bin",
        )?);
        let mut encoder = strings::Encoder::new(compressor, BufWriter::new(&mut *pack), directory);
        for item in unique.into_reader()? {
            encoder.push(&item?.text)?;
        }
        let (mut data, mut directory, count) = encoder.finish()?;
        data.flush()?;
        drop(data);
        directory.flush()?;
        if count != unique_count {
            return Err(Error::Inconsistent("the string table lost a string".into()));
        }
        std::io::copy(&mut File::open(directory.get_ref().path())?, pack)?;
        pack.end()?;
        ids.finish()
    }

    fn write_blocks(
        &self,
        pack: &mut container::Writer,
        ids: crate::extsort::Sorted<(u64, u64)>,
    ) -> Result<()> {
        let mut input =
            BufReader::with_capacity(1 << 20, File::open(self.blocks.get_ref().path())?);
        let mut offsets = BufWriter::new(ScratchFile::create(
            &self.scratch,
            LABEL,
            "records-block-offsets.bin",
        )?);
        let block_count = self.record_count.div_ceil(BLOCK_RECORDS);
        let mut ids = ids;
        let mut written = 0u64;
        let mut block = 0u64;
        let mut memory = Reservation::empty(&self.budget);
        pack.begin(SECTION_BLOCKS, RECORDS_VERSION)?;
        let segments = &self.strings.segments;
        for (at, &(first_record, first_string)) in segments.iter().enumerate() {
            let (end_record, end_string) = segments
                .get(at + 1)
                .copied()
                .unwrap_or((self.record_count, self.strings.count));
            if first_record != block * BLOCK_RECORDS || end_string < first_string {
                return Err(Error::Inconsistent(
                    "record string segments do not start on a block".into(),
                ));
            }
            memory.release_all();
            let len = usize::try_from(end_string - first_string)?;
            memory.force_grow(len * std::mem::size_of::<u32>());
            let mut local = Vec::with_capacity(len);
            for expected in first_string..end_string {
                let (index, global) = ids.next().ok_or_else(|| {
                    Error::Inconsistent("a record string has no global id".into())
                })??;
                if index != expected {
                    return Err(Error::Inconsistent(
                        "record string ids are out of order".into(),
                    ));
                }
                local.push(u32::try_from(global)?);
            }
            let end_block = end_record.div_ceil(BLOCK_RECORDS);
            while block < end_block {
                let batch_end = (block + TRANSCODE_BATCH).min(end_block);
                let payloads = (block..batch_end)
                    .map(|_| read_payload(&mut input))
                    .collect::<Result<Vec<_>>>()?;
                let encoded = payloads
                    .par_iter()
                    .map(|payload| transcode(payload, &local))
                    .collect::<Result<Vec<_>>>()?;
                for bytes in encoded {
                    offsets.write_all(&written.to_le_bytes())?;
                    pack.write_all(&bytes)?;
                    written += bytes.len() as u64;
                }
                block = batch_end;
            }
        }
        if block != block_count || ids.next().is_some() {
            return Err(Error::Inconsistent(
                "record blocks do not match their string segments".into(),
            ));
        }
        pack.end()?;
        offsets.flush()?;

        pack.begin(SECTION_INDEX, RECORDS_VERSION)?;
        pack.write_all(&self.record_count.to_le_bytes())?;
        std::io::copy(&mut File::open(offsets.get_ref().path())?, pack)?;
        pack.write_all(&written.to_le_bytes())?;
        pack.end()
    }
}

fn read_payload(input: &mut impl Read) -> Result<Vec<u8>> {
    let mut len = [0; 8];
    input.read_exact(&mut len)?;
    let mut payload = vec![0; usize::try_from(u64::from_le_bytes(len))?];
    input.read_exact(&mut payload)?;
    Ok(payload)
}

fn put_line(out: &mut Vec<u8>, point: (i32, i32), parts: &[Vec<(i32, i32)>]) {
    put_u64(out, parts.len() as u64);
    for part in parts {
        put_u64(out, part.len() as u64);
    }
    let mut bits = BitWriter::new(out);
    let mut previous = point;
    let (mut xs, mut ys) = (Vec::new(), Vec::new());
    for part in parts {
        xs.clear();
        ys.clear();
        for &position in part {
            xs.push(zigzag(i64::from(position.0) - i64::from(previous.0)));
            ys.push(zigzag(i64::from(position.1) - i64::from(previous.1)));
            previous = position;
        }
        put_rice_run(&mut bits, &xs);
        put_rice_run(&mut bits, &ys);
    }
    bits.finish();
}

fn ref_width(palette_len: u64) -> u32 {
    bit_width(palette_len.saturating_sub(1))
}

fn transcode(payload: &[u8], local: &[u32]) -> Result<Vec<u8>> {
    let corrupt = || Error::Inconsistent("a spilled record block is corrupt".into());
    let input = &mut &payload[..];
    let coordinate = |input: &mut &[u8]| i32::try_from(get_i64(input)?).map_err(|_| corrupt());
    let base = (coordinate(input)?, coordinate(input)?);
    let slots = get_u64(input)?;
    let [continued, centroids, ways, relations, disputed] = [
        get_u64(input)?,
        get_u64(input)?,
        get_u64(input)?,
        get_u64(input)?,
        get_u64(input)?,
    ];
    let first_context = get_u64(input)?;
    let first_source = get_u64(input)?;
    let global = |id: u64| -> Result<u32> {
        usize::try_from(id)
            .ok()
            .and_then(|id| local.get(id))
            .copied()
            .ok_or_else(|| {
                Error::Inconsistent("a record names a string outside its segment".into())
            })
    };
    let plain_count = get_u64(input)?;
    if slots == 0
        || slots > BLOCK_RECORDS
        || plain_count + u64::from(continued.count_ones()) != slots
    {
        return Err(corrupt());
    }
    let mut palette = Vec::new();
    let mut plain = Vec::new();
    for _ in 0..plain_count {
        let body = get_bytes(input)?;
        let refs = (0..get_u64(input)?)
            .map(|_| global(get_u64(input)?))
            .collect::<Result<Vec<_>>>()?;
        palette.extend_from_slice(&refs);
        plain.push((body, refs));
    }
    let continuation_count = get_u64(input)?;
    if continuation_count != u64::from(continued.count_ones()) {
        return Err(corrupt());
    }
    let mut continuations = Vec::new();
    for _ in 0..continuation_count {
        let dx = get_u64(input)?;
        let dy = get_u64(input)?;
        let object = get_u64(input)?;
        let mut code = get_u64(input)?;
        let unit = (code & NUMBER_UNIT != 0)
            .then(|| global(get_u64(input)?))
            .transpose()?;
        if code & NUMBER_TEXT != 0 {
            let text = global(code >> NUMBER_SHIFT)?;
            palette.push(text);
            code = u64::from(text) << NUMBER_SHIFT | (code & (NUMBER_TEXT | NUMBER_UNIT));
        }
        palette.extend(unit);
        continuations.push((dx, dy, object, code, unit));
    }
    if !input.is_empty() {
        return Err(corrupt());
    }
    palette.sort_unstable();
    palette.dedup();
    let width = ref_width(palette.len() as u64);
    let index = |id: u32| -> Result<u64> {
        palette
            .binary_search(&id)
            .map(|index| index as u64)
            .map_err(|_| corrupt())
    };

    let mut bodies = Vec::new();
    let mut starts = Vec::with_capacity(plain.len());
    for (body, refs) in &plain {
        starts.push(bodies.len() as u64);
        bodies.extend_from_slice(body);
        let total = refs.len() as u64 * u64::from(width);
        let mut packed = BitWriter::new(&mut bodies);
        packed.put(0, ((8 - total % 8) % 8) as u32);
        for id in refs.iter().rev() {
            packed.put(index(*id)?, width);
        }
        packed.finish();
    }

    let bitmaps = [
        (BLOCK_CENTROIDS, centroids),
        (BLOCK_WAYS, ways),
        (BLOCK_RELATIONS, relations),
        (BLOCK_DISPUTED, disputed),
    ];
    let flags = bitmaps
        .iter()
        .filter(|(_, bitmap)| *bitmap != 0)
        .fold(0, |flags, (flag, _)| flags | flag);
    let mut out = Vec::with_capacity(bodies.len() + 64);
    out.extend_from_slice(&base.0.to_le_bytes());
    out.extend_from_slice(&base.1.to_le_bytes());
    out.push(flags);
    out.extend_from_slice(&continued.to_le_bytes());
    for (_, bitmap) in bitmaps.iter().filter(|(_, bitmap)| *bitmap != 0) {
        out.extend_from_slice(&bitmap.to_le_bytes());
    }
    put_u64(&mut out, bodies.len() as u64);
    put_u64(&mut out, first_context);
    put_u64(&mut out, first_source);
    let start_width = bit_width(bodies.len() as u64);
    let mut packed = BitWriter::new(&mut out);
    for start in starts.iter().skip(1) {
        packed.put(*start, start_width);
    }
    packed.finish();
    put_palette(&mut out, &palette);

    if !continuations.is_empty() {
        let mut columns: [Vec<u64>; 4] = Default::default();
        for (dx, dy, object, code, unit) in &continuations {
            let number = if code & NUMBER_TEXT != 0 {
                let text = u32::try_from(code >> NUMBER_SHIFT).map_err(|_| corrupt())?;
                index(text)? << NUMBER_SHIFT | (code & (NUMBER_TEXT | NUMBER_UNIT))
            } else {
                *code
            };
            debug_assert_eq!(number & NUMBER_UNIT != 0, unit.is_some());
            columns[0].push(*dx);
            columns[1].push(*dy);
            columns[2].push(number);
            columns[3].push(*object);
        }
        let codes = columns.each_ref().map(|column| Code::choose(column));
        let mut packed = BitWriter::new(&mut out);
        for (code, column) in codes.iter().zip(&columns) {
            code.write(&mut packed);
            let length = code.cost(column);
            if length >= 1 << COLUMN_LENGTH_BITS {
                return Err(corrupt());
            }
            packed.put(length, COLUMN_LENGTH_BITS);
        }
        for (code, column) in codes.iter().zip(&columns) {
            for value in column {
                code.put(&mut packed, *value);
            }
        }
        for (_, _, _, _, unit) in &continuations {
            if let Some(unit) = unit {
                packed.put(index(*unit)?, width);
            }
        }
        packed.finish();
    }
    out.extend_from_slice(&bodies);
    Ok(out)
}

fn put_palette(out: &mut Vec<u8>, ids: &[u32]) {
    put_u64(out, ids.len() as u64);
    let Some(&max) = ids.last() else {
        return;
    };
    let max = u64::from(max);
    let low_width = bit_width((max + 1) / ids.len() as u64).saturating_sub(1);
    out.push(low_width as u8);
    let high_zeros = max >> low_width;
    put_u64(out, high_zeros);
    let mut bits = BitWriter::new(out);
    for id in ids {
        bits.put_low(u64::from(*id), low_width);
    }
    bits.finish();
    let mut bits = BitWriter::new(out);
    let mut previous = 0;
    for id in ids {
        let high = u64::from(*id) >> low_width;
        let mut zeros = high - previous;
        while zeros > 0 {
            let take = zeros.min(u64::from(u64::BITS));
            bits.put(0, take as u32);
            zeros -= take;
        }
        bits.put(1, 1);
        previous = high;
    }
    bits.finish();
}

#[derive(Debug, Clone)]
pub struct Reader {
    record_count: u64,
    index: container::Bytes,
    blocks: container::Bytes,
    strings: strings::Table,
    datasets: Arc<Vec<String>>,
    licences: Arc<Vec<Option<Licence>>>,
    parcels: Arc<Vec<bool>>,
}

impl Reader {
    pub fn open(container: &Container) -> Result<Self> {
        let index = container.section(SECTION_INDEX, RECORDS_VERSION)?;
        let blocks = container.section(SECTION_BLOCKS, RECORDS_VERSION)?;
        let strings = strings::Table::open(container.section(SECTION_STRINGS, RECORDS_VERSION)?)?;
        let datasets = {
            let bytes = container.section(SECTION_DATASETS, RECORDS_VERSION)?;
            let mut input = bytes.as_slice();
            let count = get_u64(&mut input)?;
            if count > input.len() as u64 {
                return Err(Error::Decode("dataset table is truncated"));
            }
            let mut datasets = Vec::new();
            for _ in 0..count {
                let name = get_str(&mut input)?.to_string();
                let licence = match get_u8(&mut input)? {
                    0 => None,
                    1 => Some(Licence {
                        name: get_str(&mut input)?.to_string(),
                        url: get_opt_string(&mut input)?,
                        attribution: get_opt_string(&mut input)?,
                    }),
                    _ => return Err(Error::Decode("unknown dataset licence flag")),
                };
                datasets.push((name, licence));
            }
            datasets
        };
        let (datasets, licences): (Vec<_>, Vec<_>) = datasets.into_iter().unzip();
        let parcels = if container.sections().contains_key(SECTION_PARCEL_DATASETS) {
            let bytes = container.section(SECTION_PARCEL_DATASETS, PARCEL_DATASETS_VERSION)?;
            if bytes.len() != datasets.len() || bytes.as_slice().iter().any(|&flag| flag > 1) {
                return Err(Error::Decode("invalid parcel dataset table"));
            }
            bytes.as_slice().iter().map(|&flag| flag == 1).collect()
        } else {
            vec![false; datasets.len()]
        };

        let record_count =
            read_u64_le(&index, 0).ok_or(Error::Decode("records index is truncated"))?;
        let block_count = record_count.div_ceil(BLOCK_RECORDS);
        let expected = block_count
            .checked_add(1)
            .and_then(|entries| entries.checked_mul(8))
            .and_then(|bytes| bytes.checked_add(8));
        if Some(index.len() as u64) != expected {
            return Err(Error::Inconsistent(
                "records index does not match its record count".into(),
            ));
        }
        if read_u64_le(&index, index.len() - 8) != Some(blocks.len() as u64) {
            return Err(Error::Inconsistent(
                "records index does not match the blocks section".into(),
            ));
        }
        Ok(Self {
            record_count,
            index,
            blocks,
            strings,
            datasets: Arc::new(datasets),
            licences: Arc::new(licences),
            parcels: Arc::new(parcels),
        })
    }

    pub fn record_count(&self) -> u64 {
        self.record_count
    }

    pub fn header(&self, id: RecordId) -> Result<Header> {
        Ok(self.entry(id, false)?.header)
    }

    pub fn record(&self, id: RecordId) -> Result<Record> {
        let Entry {
            header,
            mut fields,
            continued,
        } = self.body(id)?;
        let fields = &mut fields;
        let location_precision = if header.centroid {
            LocationPrecision::Centroid
        } else {
            LocationPrecision::Point
        };
        Ok(match header.layer {
            Layer::Address => {
                let (mut address, flagged) = self.entry_address(continued.as_ref(), fields)?;
                let street_postcodes = self.string_list(fields)?;
                let (building, access) = self.entry_details(
                    &header,
                    continued.is_some(),
                    flagged,
                    fields,
                    &mut address,
                )?;
                Record::Address(AddressRecord {
                    building,
                    address,
                    street_postcodes,
                    access,
                    geometry: self.geometry(&header, fields)?,
                    location_precision,
                    source: header.provenance(&self.datasets)?,
                    disputed: header.disputed,
                })
            }
            Layer::Poi => {
                let poi = self.poi_fields(&header, fields)?;
                let mut source = header.provenance(&self.datasets)?;
                if let Some(gers) = header.gers {
                    source.set_gers(self.strings.get(gers)?);
                }
                Record::Poi(PoiRecord {
                    name: poi.name,
                    alt_names: poi.alt_names,
                    category: poi.category,
                    address: poi.address,
                    geometry: self.geometry(&header, fields)?,
                    location_precision,
                    source,
                    prominence: poi.prominence,
                    wikidata: poi.wikidata,
                    brand: poi.brand,
                    details: poi.details,
                    gers_aliases: poi.gers_aliases,
                    aliases: poi.aliases,
                })
            }
            Layer::Interpolation => {
                let (address, interpolation, anchor_node_ids) =
                    self.interpolation_fields(fields)?;
                Record::Interpolation(InterpolationRecord {
                    address,
                    interpolation,
                    anchor_node_ids,
                    geometry: self.geometry(&header, fields)?,
                    representative_point: [header.lon(), header.lat()],
                    source: header.provenance(&self.datasets)?,
                })
            }
            Layer::Street => Record::Street(StreetRecord {
                name: self.string_field(fields)?,
                alt_names: self.string_list(fields)?,
                locality: {
                    let [locality] = self.optional_strings(fields)?;
                    locality
                },
                road_class: road_class_field(&mut fields.bytes)?,
                other_ways: other_ways_field(&mut fields.bytes, header.object()?.1)?,
                geometry: self.geometry(&header, fields)?,
                representative_point: [header.lon(), header.lat()],
                source: header.provenance(&self.datasets)?,
            }),
            Layer::Postcode => Record::Postcode(PostcodeRecord {
                postcode: self.string_field(fields)?,
                country: country_field(&mut fields.bytes)?,
                geometry: self.geometry(&header, fields)?,
                source: DerivedSourceProvenance::osm_address_records(header.source_value),
            }),
            layer => {
                let place_layer = layer
                    .place_layer()
                    .ok_or(Error::Decode("record has an unknown layer code"))?;
                Record::Place(
                    place_layer,
                    PlaceRecord {
                        name: self.string_field(fields)?,
                        place_type: self.string_field(fields)?,
                        alt_names: self.string_list(fields)?,
                        prominence: Prominence::from_byte(
                            get_u8(&mut fields.bytes)?,
                            get_u8(&mut fields.bytes)?,
                        ),
                        wikidata: item_field(&mut fields.bytes)?,
                        geometry: self.geometry(&header, fields)?,
                        source: header.provenance(&self.datasets)?,
                    },
                )
            }
        })
    }

    pub fn licence(&self, dataset: &str) -> Option<Licence> {
        if dataset == OSM_DATASET {
            return Some(crate::licences::osm());
        }
        let index = self.datasets.iter().position(|known| known == dataset)?;
        self.licences.get(index).cloned().flatten()
    }

    pub fn holds_parcels(&self) -> bool {
        self.parcels.contains(&true)
    }

    pub fn is_parcel(&self, id: RecordId) -> Result<bool> {
        if !self.holds_parcels() {
            return Ok(false);
        }
        Ok(self
            .header(id)?
            .dataset
            .and_then(|index| self.parcels.get(index as usize).copied())
            .unwrap_or(false))
    }

    /// Whether the numbers of `dataset` are land parcel numbers (地番).
    pub fn parcels(&self, dataset: &str) -> bool {
        self.datasets
            .iter()
            .position(|known| known == dataset)
            .and_then(|index| self.parcels.get(index).copied())
            .unwrap_or(false)
    }

    pub fn summary(&self, id: RecordId) -> Result<Summary> {
        let Entry {
            header,
            mut fields,
            continued,
        } = self.body(id)?;
        let fields = &mut fields;
        let source = header.source(&self.datasets)?;
        let mut category = None;
        let mut road_class = None;
        let mut brand = None;
        let mut contact = None;
        let mut opening_hours = None;
        let mut cuisine = Vec::new();
        let mut extent = None;
        let mut access = Vec::new();
        let mut building = None;
        let mut stated = Address::default();
        let mut street_postcode = None;
        let (record_id, name, label) = match header.layer {
            Layer::Address => {
                let (mut address, flagged) = self.entry_address(continued.as_ref(), fields)?;
                street_postcode = agreed_postcode(&self.string_list(fields)?);
                (building, access) = self.entry_details(
                    &header,
                    continued.is_some(),
                    flagged,
                    fields,
                    &mut address,
                )?;
                stated = Address::from(&address);
                (
                    header.record_id(&self.datasets)?,
                    crate::labels::address_name(&address),
                    crate::labels::address_label(&address),
                )
            }
            Layer::Poi => {
                let poi = self.poi_fields(&header, fields)?;
                brand.clone_from(&poi.brand);
                if let Some(details) = poi.details {
                    (contact, opening_hours) = (details.contact, details.opening_hours);
                    cuisine = details.cuisine;
                    extent = details.extent;
                    access = details.access;
                }
                category = Some(poi.category.clone());
                if let Some(address) = &poi.address {
                    stated = Address::from(address);
                }
                (
                    match header.gers {
                        Some(gers) => format!("overture:places:{}", self.strings.get(gers)?),
                        None => header.record_id(&self.datasets)?,
                    },
                    poi.name.clone(),
                    crate::labels::poi_label(&poi.name, poi.address.as_ref(), None),
                )
            }
            Layer::Interpolation => {
                let (address, range, anchors) = self.interpolation_fields(fields)?;
                let (_, way_id) = header.object()?;
                let name = crate::labels::interpolation_name(&address);
                stated = Address::from(&address);
                (
                    crate::labels::interpolation_record_id(way_id, anchors[0], anchors[1]),
                    name.clone(),
                    crate::labels::interpolation_label(&name, &range, &address),
                )
            }
            Layer::Street => {
                let (object_type, object_id) = header.object()?;
                let name = self.string_field(fields)?;
                skip_list(fields)?;
                let [locality] = self.optional_strings(fields)?;
                road_class = Some(road_class_field(&mut fields.bytes)?);
                other_ways_field(&mut fields.bytes, object_id)?;
                if header.line {
                    let parts = line_points(&header, fields)?;
                    extent = narrowest_box(
                        parts
                            .iter()
                            .filter_map(|part| box_around(part.iter().copied())),
                    );
                }
                (
                    crate::labels::osm_record_id(object_type, object_id),
                    name.clone(),
                    crate::labels::street_label(&name, locality.as_deref()),
                )
            }
            Layer::Postcode => {
                let postcode = self.string_field(fields)?;
                stated = Address::postcode(&postcode);
                (
                    crate::labels::derived_postcode_id(
                        country_field(&mut fields.bytes)?,
                        &postcode,
                    ),
                    postcode.clone(),
                    postcode,
                )
            }
            _ => {
                let name = self.string_field(fields)?;
                let place_type = self.string_field(fields)?;
                let (object_type, object_id) = header.object()?;
                (
                    crate::labels::place_record_id(object_type, object_id, &place_type),
                    name.clone(),
                    name,
                )
            }
        };
        Ok(Summary {
            id: record_id,
            layer: header.layer.as_str().to_string(),
            name,
            label,
            address: stated,
            category,
            road_class,
            brand,
            contact,
            opening_hours,
            cuisine,
            bbox: extent.map(bbox),
            timezone: None,
            street_postcode,
            access: access.iter().map(AccessPoint::from).collect(),
            building,
            point: Some(header.point()),
            source,
        })
    }

    pub fn postcode(&self, id: RecordId) -> Result<Option<String>> {
        let Entry {
            header, mut fields, ..
        } = self.body(id)?;
        let fields = &mut fields;
        Ok(match header.layer {
            Layer::Address => self.address_fields(fields)?.0.postcode,
            Layer::Poi => self
                .poi_fields(&header, fields)?
                .address
                .and_then(|address| address.postcode),
            Layer::Interpolation => self.interpolation_fields(fields)?.0.postcode,
            Layer::Postcode => Some(self.string_field(fields)?),
            _ => None,
        })
    }

    pub fn prominence(&self, id: RecordId) -> Result<Option<Prominence>> {
        let Entry {
            header, mut fields, ..
        } = self.body(id)?;
        match header.layer {
            Layer::Poi => Ok(Some(self.poi_fields(&header, &mut fields)?.prominence)),
            layer if layer.place_layer().is_some() => Ok(Some(place_prominence(&mut fields)?)),
            _ => Ok(None),
        }
    }

    pub fn wikidata(&self, id: RecordId) -> Result<Option<u32>> {
        let Entry {
            header, mut fields, ..
        } = self.body(id)?;
        match header.layer {
            Layer::Poi => Ok(self.poi_fields(&header, &mut fields)?.wikidata),
            layer if layer.place_layer().is_some() => {
                place_prominence(&mut fields)?;
                item_field(&mut fields.bytes)
            }
            _ => Ok(None),
        }
    }

    pub fn poi_category_is(&self, id: RecordId, accept: impl Fn(&str) -> bool) -> Result<bool> {
        let Entry {
            header, mut fields, ..
        } = self.body(id)?;
        if header.layer != Layer::Poi {
            return Ok(false);
        }
        fields.skip_ref()?;
        Ok(accept(&self.string_field(&mut fields)?))
    }

    pub fn place_type(&self, id: RecordId) -> Result<Option<String>> {
        let Entry {
            header, mut fields, ..
        } = self.body(id)?;
        if header.layer.place_layer().is_none() {
            return Ok(None);
        }
        fields.skip_ref()?;
        Ok(Some(self.string_field(&mut fields)?))
    }

    pub fn postcodes(&self, id: RecordId) -> Result<Vec<String>> {
        let Entry {
            header, mut fields, ..
        } = self.body(id)?;
        if header.layer != Layer::Address {
            return Ok(self.postcode(id)?.into_iter().collect());
        }
        let address = self.address_fields(&mut fields)?.0;
        match address.postcode {
            Some(postcode) => Ok(vec![postcode]),
            None => self.string_list(&mut fields),
        }
    }

    pub fn names(&self, id: RecordId) -> Result<Vec<String>> {
        let Entry {
            header, mut fields, ..
        } = self.body(id)?;
        let fields = &mut fields;
        let (name, alt_names) = match header.layer {
            Layer::Address | Layer::Interpolation | Layer::Postcode => return Ok(Vec::new()),
            Layer::Poi => {
                let poi = self.poi_fields(&header, fields)?;
                (poi.name, poi.alt_names)
            }
            Layer::Street => {
                let name = self.string_field(fields)?;
                (name, self.string_list(fields)?)
            }
            _ => {
                let name = self.string_field(fields)?;
                fields.skip_ref()?;
                (name, self.string_list(fields)?)
            }
        };
        Ok(std::iter::once(name).chain(alt_names).collect())
    }

    pub fn context_record(&self, id: RecordId) -> Result<Option<ContextRecord>> {
        let header = self.header(id)?;
        if !header.layer.is_context() {
            return Ok(None);
        }
        let summary = self.summary(id)?;
        Ok(Some(ContextRecord {
            id: summary.id,
            layer: summary.layer,
            name: summary.name,
            postcode: (header.layer == Layer::Postcode).then(|| summary.label.clone()),
            label: summary.label,
            point: summary.point,
        }))
    }

    /// Line geometry as 1e-7 degree coordinates, `None` for point records.
    /// The lines of a line record, one per part, `None` for a point record.
    pub fn line(&self, id: RecordId) -> Result<Option<Vec<Vec<[i32; 2]>>>> {
        let Entry {
            header, mut fields, ..
        } = self.body(id)?;
        if !header.line {
            return Ok(None);
        }
        self.skip_fields(&header, &mut fields)?;
        line_points(&header, &mut fields).map(Some)
    }

    pub fn record_json(&self, id: RecordId) -> Result<Value> {
        let record = self.record(id)?;
        let mut value = serde_json::to_value(&record)?;
        let object = value
            .as_object_mut()
            .ok_or_else(|| Error::BadGeometry("record JSON must be an object".into()))?;
        object.insert("layer".to_string(), json!(record.layer().as_str()));
        Ok(value)
    }

    /// Blocks in the store; block `b` holds records `b * 64` up to 64 more.
    pub fn block_count(&self) -> u64 {
        self.record_count.div_ceil(BLOCK_RECORDS)
    }

    fn block(&self, block: u64) -> Result<Block<'_>> {
        let offset = |entry: u64| {
            entry
                .checked_mul(8)
                .and_then(|at| at.checked_add(8))
                .and_then(|at| usize::try_from(at).ok())
                .and_then(|at| read_u64_le(&self.index, at))
                .and_then(|offset| usize::try_from(offset).ok())
                .ok_or(Error::Decode("record block is out of range"))
        };
        let bytes = self
            .blocks
            .get(offset(block)?..offset(block + 1)?)
            .ok_or(Error::Decode("record block is out of range"))?;
        let truncated = || Error::Decode("record block is truncated");
        let count = usize::try_from(
            self.record_count
                .checked_sub(block * BLOCK_RECORDS)
                .ok_or(Error::Decode("record block is out of range"))?
                .min(BLOCK_RECORDS),
        )?;
        let (header, mut rest) = bytes
            .split_at_checked(BLOCK_HEADER_BYTES)
            .ok_or_else(truncated)?;
        let flags = header[8];
        let continued = read_u64_le(header, 9).ok_or_else(truncated)?;
        let mut bitmap = |flag: u8| -> Result<u64> {
            if flags & flag == 0 {
                return Ok(0);
            }
            let value = read_u64_le(rest, 0).ok_or_else(truncated)?;
            rest = &rest[8..];
            Ok(value)
        };
        let centroids = bitmap(BLOCK_CENTROIDS)?;
        let ways = bitmap(BLOCK_WAYS)?;
        let relations = bitmap(BLOCK_RELATIONS)?;
        let disputed = bitmap(BLOCK_DISPUTED)?;
        let mask = low_slots(count);
        if continued & !mask != 0 || continued & 1 != 0 || count == 0 {
            return Err(Error::Decode("record block marks a slot it does not have"));
        }
        let plain = count - continued.count_ones() as usize;
        let bodies_len = get_u64(&mut rest)?;
        let first_context = get_u64(&mut rest)?;
        let first_source = get_u64(&mut rest)?;
        let start_width = bit_width(bodies_len);
        let starts_len =
            usize::try_from(((plain as u64 - 1) * u64::from(start_width)).div_ceil(8))?;
        let (starts, rest) = rest.split_at_checked(starts_len).ok_or_else(truncated)?;
        let (mut rest, bodies) = usize::try_from(bodies_len)
            .ok()
            .and_then(|len| rest.len().checked_sub(len))
            .and_then(|at| rest.split_at_checked(at))
            .ok_or_else(truncated)?;
        let palette = Palette::read(&mut rest)?;
        Ok(Block {
            first: block * BLOCK_RECORDS,
            base: (
                i32::from_le_bytes([header[0], header[1], header[2], header[3]]),
                i32::from_le_bytes([header[4], header[5], header[6], header[7]]),
            ),
            count,
            plain,
            continued,
            centroids,
            ways,
            relations,
            disputed,
            first_context,
            first_source,
            start_width,
            starts,
            bodies,
            palette,
            tail: rest,
        })
    }

    pub fn block_ids(&self, block: u64) -> Result<Vec<CatalogueId>> {
        let found = self.block(block)?;
        let mut ids = Vec::new();
        for slot in 0..found.count {
            if found.is_continued(slot) {
                continue;
            }
            let (header, mut fields) = found.plain_header(slot)?;
            let fields = &mut fields;
            let street = header.layer == Layer::Street;
            let place = header.layer == Layer::Poi || header.layer.place_layer().is_some();
            if !(place || street)
                || (header.source_kind == SourceKind::Other && header.gers.is_none())
            {
                continue;
            }
            let record_id = found.first + slot as u64;
            let (object_type, object_id) = header.object()?;
            let id = |object_type, object_id| CatalogueId {
                record_id,
                object_type,
                object_id,
                street,
            };
            ids.push(id(object_type, object_id));
            if header.layer == Layer::Poi {
                fields.skip_ref()?;
                fields.skip_ref()?;
                skip_list(fields)?;
                get_u8(&mut fields.bytes)?;
                get_u8(&mut fields.bytes)?;
                item_field(&mut fields.bytes)?;
                let (osm, gers) = aliases_field(&mut fields.bytes)?;
                ids.extend(osm.into_iter().map(|(kind, alias)| id(kind, alias)));
                ids.extend(
                    gers.iter()
                        .map(|alias| id(ObjectType::Row, crate::record::gers_object_id(alias))),
                );
            } else if street {
                fields.skip_ref()?;
                skip_list(fields)?;
                skip_optional(fields)?;
                road_class_field(&mut fields.bytes)?;
                ids.extend(
                    other_ways_field(&mut fields.bytes, object_id)?
                        .into_iter()
                        .map(|way| id(ObjectType::Way, way)),
                );
            }
        }
        Ok(ids)
    }

    fn locate(&self, id: RecordId) -> Result<(Block<'_>, usize)> {
        if id >= self.record_count {
            return Err(Error::IdOutOfRange { what: "record", id });
        }
        Ok((
            self.block(id / BLOCK_RECORDS)?,
            (id % BLOCK_RECORDS) as usize,
        ))
    }

    pub fn point(&self, id: RecordId) -> Result<(Layer, f64, f64)> {
        let (block, slot) = self.locate(id)?;
        let (layer, (lon, lat)) = if block.is_continued(slot) {
            let anchor = block.anchor(slot)?;
            let mut point = plain_point(block.base, block.plain_body(anchor)?)?;
            let mut continuations = block.continuations()?;
            continuations.skip_points(block.continuation_index(anchor))?;
            for _ in anchor..slot {
                point = continuations.point(point)?;
            }
            (Layer::Address, point)
        } else {
            let body = block.plain_body(slot)?;
            (
                layer_of(*body.first().ok_or(Error::Decode("record body is empty"))?)?,
                plain_point(block.base, body)?,
            )
        };
        Ok((layer, dequantize(lon), dequantize(lat)))
    }

    pub fn block_points(
        &self,
        block: u64,
        mut visit: impl FnMut(RecordId, Layer, i32, i32, bool) -> Result<()>,
    ) -> Result<()> {
        let block = self.block(block)?;
        let mut continuations = block.continuations()?;
        let mut previous = block.base;
        for slot in 0..block.count {
            let (layer, point, line) = if block.is_continued(slot) {
                (Layer::Address, continuations.point(previous)?, false)
            } else {
                let body = block.plain_body(slot)?;
                let tag = *body.first().ok_or(Error::Decode("record body is empty"))?;
                (
                    layer_of(tag)?,
                    plain_point(block.base, body)?,
                    tag & TAG_LINE != 0,
                )
            };
            previous = point;
            visit(block.first + slot as u64, layer, point.0, point.1, line)?;
        }
        Ok(())
    }

    pub fn address_numbers(
        &self,
        first: RecordId,
        count: u64,
        mut visit: impl FnMut(RecordId, &str, Option<&str>) -> Result<()>,
    ) -> Result<()> {
        let end = first.saturating_add(count).min(self.record_count);
        let mut id = first;
        let mut number = String::new();
        while id < end {
            let (block, start) = self.locate(id)?;
            let stop = (end - block.first).min(block.count as u64) as usize;
            let begin = if block.is_continued(start) {
                block.anchor(start)?
            } else {
                start
            };
            let mut continuations = block.continuations()?;
            continuations.skip(block.continuation_index(begin))?;
            let mut plain = 0;
            for slot in begin..stop {
                let unit;
                if block.is_continued(slot) {
                    let (continued, continued_unit) = continuations.number(plain)?;
                    unit = continued_unit;
                    number.clear();
                    match continued {
                        ContinuedNumber::Text(index) => {
                            number.push_str(&self.resolve(&block.palette, index)?);
                        }
                        ContinuedNumber::Plain(value) => {
                            plain = value;
                            number.push_str(&value.to_string());
                        }
                    }
                } else {
                    let (header, mut fields) = block.plain_header(slot)?;
                    if header.layer != Layer::Address {
                        continue;
                    }
                    let text = self.string_field(&mut fields)?;
                    plain = plain_number(&text).unwrap_or(0);
                    number.clear();
                    number.push_str(&text);
                    unit = unit_ref(&mut fields)?;
                }
                if slot >= start {
                    let unit = unit
                        .map(|index| self.resolve(&block.palette, index))
                        .transpose()?;
                    visit(block.first + slot as u64, &number, unit.as_deref())?;
                }
            }
            id = block.first + stop as u64;
        }
        Ok(())
    }

    fn body(&self, id: RecordId) -> Result<Entry<'_>> {
        self.entry(id, true)
    }

    fn entry(&self, id: RecordId, numbers: bool) -> Result<Entry<'_>> {
        let (block, slot) = self.locate(id)?;
        let disputed = block.disputed & 1 << slot != 0;
        if !block.is_continued(slot) {
            let (mut header, fields) = block.plain_header(slot)?;
            header.disputed = disputed;
            return Ok(Entry {
                header,
                fields,
                continued: None,
            });
        }

        let anchor = block.anchor(slot)?;
        let (anchor_header, fields) = block.plain_header(anchor)?;
        if anchor_header.layer != Layer::Address {
            return Err(Error::Decode(
                "continued address follows a record of another layer",
            ));
        }
        let mut point = (anchor_header.lon_e7, anchor_header.lat_e7);
        let mut object_id = unzigzag(anchor_header.source_value);
        let mut plain = if numbers {
            let index = fields.ref_at(fields.refs)?;
            plain_number(&self.resolve(&fields.palette, index)?).unwrap_or(0)
        } else {
            0
        };
        let mut continuations = block.continuations()?;
        continuations.skip(block.continuation_index(anchor))?;
        let mut last = None;
        for _ in anchor..slot {
            point = continuations.point(point)?;
            object_id = object_id.wrapping_add(continuations.object_delta()?);
            if numbers {
                let (number, unit) = continuations.number(plain)?;
                if let ContinuedNumber::Plain(value) = number {
                    plain = value;
                }
                last = Some(Continued { number, unit });
            }
        }
        Ok(Entry {
            header: Header {
                layer: Layer::Address,
                lon_e7: point.0,
                lat_e7: point.1,
                context: anchor_header.context,
                disputed,
                centroid: block.centroids & 1 << slot != 0,
                line: false,
                source_kind: match anchor_header.dataset {
                    Some(_) => SourceKind::Other,
                    None => block.source_kind(slot),
                },
                source_value: zigzag(object_id),
                dataset: anchor_header.dataset,
                gers: None,
            },
            fields,
            continued: last,
        })
    }

    fn resolve(&self, palette: &Palette<'_>, index: u32) -> Result<String> {
        self.strings.get(palette.get(index)?)
    }

    fn string_field(&self, fields: &mut Fields<'_>) -> Result<String> {
        let index = fields.next_ref()?;
        self.resolve(&fields.palette, index)
    }

    fn string_list(&self, fields: &mut Fields<'_>) -> Result<Vec<String>> {
        let count = list_len(fields)?;
        (0..count).map(|_| self.string_field(fields)).collect()
    }

    fn optional_strings<const N: usize>(
        &self,
        fields: &mut Fields<'_>,
    ) -> Result<[Option<String>; N]> {
        let present = get_u8(&mut fields.bytes)?;
        let mut values: [Option<String>; N] = std::array::from_fn(|_| None);
        for (bit, value) in values.iter_mut().enumerate() {
            if present & (1 << bit) != 0 {
                *value = Some(self.string_field(fields)?);
            }
        }
        Ok(values)
    }

    fn entry_address(
        &self,
        continued: Option<&Continued>,
        fields: &mut Fields<'_>,
    ) -> Result<(AddressComponents, bool)> {
        let (mut address, flagged) = self.address_fields(fields)?;
        if let Some(continued) = continued {
            address.number = match continued.number {
                ContinuedNumber::Plain(number) => number.to_string(),
                ContinuedNumber::Text(index) => self.resolve(&fields.palette, index)?,
            };
            address.unit = continued
                .unit
                .map(|index| self.resolve(&fields.palette, index))
                .transpose()?;
        }
        Ok((address, flagged))
    }

    fn entry_details(
        &self,
        header: &Header,
        continued: bool,
        flagged: bool,
        fields: &mut Fields<'_>,
        address: &mut AddressComponents,
    ) -> Result<(Option<Building>, Vec<Entrance>)> {
        if !flagged {
            return Ok((None, Vec::new()));
        }
        let (building, has_access, block_number_len) = self.details_field(fields)?;
        address.block_number_len = block_number_len;
        let access = if has_access && !continued {
            self.access_field(header, fields)?
        } else {
            Vec::new()
        };
        Ok((building, access))
    }

    fn details_field(
        &self,
        fields: &mut Fields<'_>,
    ) -> Result<(Option<Building>, bool, Option<std::num::NonZeroU16>)> {
        let details = get_u8(&mut fields.bytes)?;
        let building = if details & DETAIL_BUILDING == 0 {
            None
        } else {
            Some(Building {
                name: if details & DETAIL_BUILDING_NAME == 0 {
                    None
                } else {
                    Some(self.string_field(fields)?)
                },
            })
        };
        let block = (details & DETAIL_BLOCK_NUMBER != 0)
            .then(|| block_number_len(&mut fields.bytes))
            .transpose()?
            .flatten();
        Ok((building, details & DETAIL_ACCESS != 0, block))
    }

    fn access_field(&self, header: &Header, fields: &mut Fields<'_>) -> Result<Vec<Entrance>> {
        let count = get_u64(&mut fields.bytes)?;
        if count > fields.bytes.len() as u64 {
            return Err(Error::Decode("entrances are truncated"));
        }
        (0..count)
            .map(|_| {
                Ok(Entrance {
                    at: [
                        add_delta(header.lon_e7, get_i64(&mut fields.bytes)?)?,
                        add_delta(header.lat_e7, get_i64(&mut fields.bytes)?)?,
                    ],
                    kind: self.string_field(fields)?,
                })
            })
            .collect()
    }

    fn address_fields(&self, fields: &mut Fields<'_>) -> Result<(AddressComponents, bool)> {
        let number = self.string_field(fields)?;
        let flagged = fields
            .bytes
            .first()
            .is_some_and(|present| present & ADDRESS_DETAILS != 0);
        let [street, place, unit, locality, region, postcode, country] =
            self.optional_strings(fields)?;
        let areas = self.string_list(fields)?;
        Ok((
            AddressComponents {
                block_number_len: None,
                areas,
                number,
                street,
                place,
                unit,
                locality,
                region,
                postcode,
                country,
            },
            flagged,
        ))
    }

    fn poi_fields(&self, header: &Header, fields: &mut Fields<'_>) -> Result<PoiFields> {
        let point = [header.lon_e7, header.lat_e7];
        let name = self.string_field(fields)?;
        let category = self.string_field(fields)?;
        let alt_names = self.string_list(fields)?;
        let prominence =
            Prominence::from_byte(get_u8(&mut fields.bytes)?, get_u8(&mut fields.bytes)?);
        let wikidata = item_field(&mut fields.bytes)?;
        let (aliases, gers_aliases) = aliases_field(&mut fields.bytes)?;
        let brand = match get_u64(&mut fields.bytes)? {
            0 => None,
            1 => Some(Brand {
                name: self.string_field(fields)?,
                wikidata: item_field(&mut fields.bytes)?,
            }),
            _ => return Err(Error::Decode("a POI's brand flag is not 0 or 1")),
        };
        let flags = fields.bytes.first().copied().unwrap_or_default();
        let [phone, website, email, opening_hours] = self.optional_strings(fields)?;
        let extent = if flags & POI_EXTENT != 0 {
            let mut sides = [0; 4];
            for (side, at) in sides
                .iter_mut()
                .zip([point[0], point[1], point[0], point[1]])
            {
                *side = add_delta(at, get_i64(&mut fields.bytes)?)?;
            }
            Some(sides)
        } else {
            None
        };
        let access = if flags & POI_ACCESS != 0 {
            self.access_field(header, fields)?
        } else {
            Vec::new()
        };
        let cuisine = if flags & POI_CUISINE != 0 {
            self.string_list(fields)?
        } else {
            Vec::new()
        };
        let fax = (flags & POI_FAX != 0)
            .then(|| self.string_field(fields))
            .transpose()?;
        let address = match get_u8(&mut fields.bytes)? {
            0 => None,
            _ => {
                let (mut address, flagged) = self.address_fields(fields)?;
                if flagged {
                    address.block_number_len = block_number_len(&mut fields.bytes)?;
                }
                Some(address)
            }
        };
        Ok(PoiFields {
            name,
            category,
            alt_names,
            prominence,
            wikidata,
            aliases,
            gers_aliases,
            brand,
            details: PoiDetails {
                contact: Contact::with_fax(phone, website, email, fax),
                opening_hours,
                extent,
                access,
                cuisine,
            }
            .kept(),
            address,
        })
    }

    fn interpolation_fields(
        &self,
        fields: &mut Fields<'_>,
    ) -> Result<(InterpolationAddressComponents, InterpolationRange, [i64; 2])> {
        let [street, place, locality, region, postcode, country] = self.optional_strings(fields)?;
        let kind = self.string_field(fields)?;
        let bytes = &mut fields.bytes;
        let start = get_u32(bytes)?;
        let end = start.wrapping_add(get_u32(bytes)?);
        let step = get_u32(bytes)?;
        let anchors = [get_i64(bytes)?, get_i64(bytes)?];
        Ok((
            InterpolationAddressComponents {
                street,
                place,
                locality,
                region,
                postcode,
                country,
            },
            InterpolationRange {
                kind,
                start,
                end,
                step,
            },
            anchors,
        ))
    }

    fn skip_fields(&self, header: &Header, fields: &mut Fields<'_>) -> Result<()> {
        match header.layer {
            Layer::Address => {
                fields.skip_ref()?;
                let flagged = fields
                    .bytes
                    .first()
                    .is_some_and(|present| present & ADDRESS_DETAILS != 0);
                skip_optional(fields)?;
                skip_list(fields)?;
                skip_list(fields)?;
                if flagged {
                    let details = get_u8(&mut fields.bytes)?;
                    if details & DETAIL_BUILDING_NAME != 0 {
                        fields.skip_ref()?;
                    }
                    if details & DETAIL_BLOCK_NUMBER != 0 {
                        get_u64(&mut fields.bytes)?;
                    }
                    if details & DETAIL_ACCESS != 0 {
                        let count = get_u64(&mut fields.bytes)?;
                        if count > fields.bytes.len() as u64 {
                            return Err(Error::Decode("entrances are truncated"));
                        }
                        for _ in 0..count {
                            get_u64(&mut fields.bytes)?;
                            get_u64(&mut fields.bytes)?;
                            fields.skip_ref()?;
                        }
                    }
                }
            }
            Layer::Poi => {
                self.poi_fields(header, fields)?;
            }
            Layer::Interpolation => {
                self.interpolation_fields(fields)?;
            }
            Layer::Street => {
                fields.skip_ref()?;
                skip_list(fields)?;
                skip_optional(fields)?;
                road_class_field(&mut fields.bytes)?;
                other_ways_field(&mut fields.bytes, header.object()?.1)?;
            }
            Layer::Postcode => {
                fields.skip_ref()?;
                country_field(&mut fields.bytes)?;
            }
            _ => {
                place_prominence(fields)?;
                item_field(&mut fields.bytes)?;
            }
        }
        Ok(())
    }

    fn geometry(&self, header: &Header, fields: &mut Fields<'_>) -> Result<Geometry> {
        if !header.line {
            return Ok(point_geometry(header.lon(), header.lat()));
        }
        let parts = line_points(header, fields)?
            .into_iter()
            .map(|part| {
                part.into_iter()
                    .map(|[lon, lat]| vec![dequantize(lon), dequantize(lat)].into())
                    .collect()
            })
            .collect();
        Ok(line_geometry(parts))
    }
}

fn place_prominence(fields: &mut Fields<'_>) -> Result<Prominence> {
    fields.skip_ref()?;
    fields.skip_ref()?;
    skip_list(fields)?;
    Ok(Prominence::from_byte(
        get_u8(&mut fields.bytes)?,
        get_u8(&mut fields.bytes)?,
    ))
}

fn list_len(fields: &mut Fields<'_>) -> Result<u64> {
    let count = get_u64(&mut fields.bytes)?;
    if count > fields.ref_room() {
        return Err(Error::Decode("string list is truncated"));
    }
    Ok(count)
}

fn skip_list(fields: &mut Fields<'_>) -> Result<()> {
    for _ in 0..list_len(fields)? {
        fields.skip_ref()?;
    }
    Ok(())
}

fn skip_optional(fields: &mut Fields<'_>) -> Result<()> {
    let present = get_u8(&mut fields.bytes)?;
    for _ in 0..(present & !ADDRESS_DETAILS).count_ones() {
        fields.skip_ref()?;
    }
    Ok(())
}

fn unit_ref(fields: &mut Fields<'_>) -> Result<Option<u32>> {
    let present = get_u8(&mut fields.bytes)?;
    for bit in 0..ADDRESS_UNIT_FIELD {
        if present & (1 << bit) != 0 {
            fields.skip_ref()?;
        }
    }
    (present & (1 << ADDRESS_UNIT_FIELD) != 0)
        .then(|| fields.next_ref())
        .transpose()
}

fn line_points(header: &Header, fields: &mut Fields<'_>) -> Result<Vec<Vec<[i32; 2]>>> {
    let bytes = &mut fields.bytes;
    let part_count = usize::try_from(get_u64(bytes)?)?;
    if part_count == 0 || part_count > bytes.len() {
        return Err(Error::BadGeometry(format!(
            "stored line geometry has an invalid part count {part_count}"
        )));
    }
    let counts = (0..part_count)
        .map(|_| {
            let count = usize::try_from(get_u64(bytes)?)?;
            if count < 2 {
                return Err(Error::BadGeometry(format!(
                    "stored line geometry has an invalid point count {count}"
                )));
            }
            Ok(count)
        })
        .collect::<Result<Vec<_>>>()?;
    let mut input = BitReader::new(bytes);
    let mut parts = Vec::with_capacity(part_count);
    let mut previous = [header.lon_e7, header.lat_e7];
    for count in counts {
        if count as u64 * 2 > input.remaining() {
            return Err(Error::BadGeometry(format!(
                "stored line geometry has an invalid point count {count}"
            )));
        }
        let xs = get_rice_run(&mut input, count)?;
        let ys = get_rice_run(&mut input, count)?;
        let mut points = Vec::with_capacity(count);
        for (x, y) in xs.into_iter().zip(ys) {
            previous = [
                add_delta(previous[0], unzigzag(x))?,
                add_delta(previous[1], unzigzag(y))?,
            ];
            points.push(previous);
        }
        parts.push(points);
    }
    Ok(parts)
}

struct PoiFields {
    name: String,
    category: String,
    alt_names: Vec<String>,
    prominence: Prominence,
    wikidata: Option<u32>,
    aliases: Vec<(ObjectType, i64)>,
    gers_aliases: Vec<uuid::Uuid>,
    brand: Option<Brand>,
    details: Option<Box<PoiDetails>>,
    address: Option<AddressComponents>,
}

#[derive(Debug, Clone, Copy)]
struct Palette<'a> {
    len: usize,
    low_width: u32,
    lows: &'a [u8],
    highs: &'a [u8],
}

impl<'a> Palette<'a> {
    fn read(rest: &mut &'a [u8]) -> Result<Self> {
        let truncated = || Error::Decode("a block's string palette is truncated");
        let len = usize::try_from(get_u64(rest)?)?;
        if len == 0 {
            return Ok(Self {
                len,
                low_width: 0,
                lows: &[],
                highs: &[],
            });
        }
        let low_width = u32::from(get_u8(rest)?);
        if low_width > u32::BITS {
            return Err(Error::Decode("a block's string palette is too wide"));
        }
        let high_zeros = get_u64(rest)?;
        let bytes = |bits: Option<u64>| {
            bits.and_then(|bits| usize::try_from(bits.div_ceil(8)).ok())
                .ok_or_else(truncated)
        };
        let len_bits = u64::try_from(len)?;
        let low_bytes = bytes(len_bits.checked_mul(u64::from(low_width)))?;
        let high_bytes = bytes(len_bits.checked_add(high_zeros))?;
        let (lows, tail) = rest.split_at_checked(low_bytes).ok_or_else(truncated)?;
        let (highs, tail) = tail.split_at_checked(high_bytes).ok_or_else(truncated)?;
        *rest = tail;
        Ok(Self {
            len,
            low_width,
            lows,
            highs,
        })
    }

    fn get(&self, index: u32) -> Result<u32> {
        let outside = || Error::Decode("a string reference is outside its block's palette");
        let index = usize::try_from(index)?;
        if index >= self.len {
            return Err(outside());
        }
        let low =
            get(self.lows, index * self.low_width as usize, self.low_width).ok_or_else(outside)?;
        let (words, tail) = self.highs.as_chunks::<8>();
        let mut last = [0; 8];
        last[..tail.len()].copy_from_slice(tail);
        let mut seen = 0;
        for (at, word) in words.iter().chain([&last]).enumerate() {
            let mut word = u64::from_le_bytes(*word);
            let ones = word.count_ones() as usize;
            if seen + ones > index {
                for _ in seen..index {
                    word &= word - 1;
                }
                let high = (at * 64 + word.trailing_zeros() as usize)
                    .checked_sub(index)
                    .ok_or_else(outside)?;
                return u64::try_from(high)
                    .ok()
                    .and_then(|high| high.checked_shl(self.low_width))
                    .and_then(|high| u32::try_from(high | low).ok())
                    .ok_or_else(outside);
            }
            seen += ones;
        }
        Err(outside())
    }
}

#[derive(Debug, Clone)]
struct Fields<'a> {
    bytes: &'a [u8],
    body: &'a [u8],
    refs: u64,
    width: u32,
    palette: Palette<'a>,
}

impl Fields<'_> {
    fn ref_at(&self, position: u64) -> Result<u32> {
        if self.width == 0 {
            return Ok(0);
        }
        let truncated = || Error::Decode("a record's string references are truncated");
        let start = position
            .checked_add(1)
            .and_then(|count| count.checked_mul(u64::from(self.width)))
            .and_then(|bits| (self.body.len() as u64 * 8).checked_sub(bits))
            .and_then(|start| usize::try_from(start).ok())
            .ok_or_else(truncated)?;
        let index = BitReader::starting_at(self.body, start)?.get(self.width)?;
        u32::try_from(index).map_err(|_| truncated())
    }

    fn next_ref(&mut self) -> Result<u32> {
        let index = self.ref_at(self.refs)?;
        self.refs += 1;
        Ok(index)
    }

    fn skip_ref(&mut self) -> Result<()> {
        self.next_ref().map(drop)
    }

    fn ref_room(&self) -> u64 {
        let bits = self.body.len() as u64 * 8;
        match u64::from(self.width) {
            0 => bits,
            width => (bits / width).saturating_sub(self.refs),
        }
    }
}

struct Block<'a> {
    first: RecordId,
    base: (i32, i32),
    count: usize,
    plain: usize,
    continued: u64,
    centroids: u64,
    ways: u64,
    relations: u64,
    disputed: u64,
    first_context: u64,
    first_source: u64,
    start_width: u32,
    starts: &'a [u8],
    bodies: &'a [u8],
    palette: Palette<'a>,
    tail: &'a [u8],
}

impl<'a> Block<'a> {
    fn is_continued(&self, slot: usize) -> bool {
        slot < self.count && self.continued & 1 << slot != 0
    }

    fn start(&self, rank: usize) -> Result<usize> {
        if rank == 0 {
            return Ok(0);
        }
        if rank == self.plain {
            return Ok(self.bodies.len());
        }
        let at = (rank - 1) * self.start_width as usize;
        let start = BitReader::starting_at(self.starts, at)?.get(self.start_width)?;
        Ok(usize::try_from(start)?)
    }

    fn plain_body(&self, slot: usize) -> Result<&'a [u8]> {
        let rank = slot - (self.continued & low_slots(slot)).count_ones() as usize;
        if rank >= self.plain {
            return Err(Error::Decode("record body is out of range"));
        }
        let start = self.start(rank)?;
        let end = self.start(rank + 1)?;
        self.bodies
            .get(start..end)
            .filter(|body| !body.is_empty())
            .ok_or(Error::Decode("record body is out of range"))
    }

    fn ref_width(&self) -> u32 {
        ref_width(self.palette.len as u64)
    }

    fn plain_header(&self, slot: usize) -> Result<(Header, Fields<'a>)> {
        let body = self.plain_body(slot)?;
        let mut bytes = body;
        let tag = get_u8(&mut bytes)?;
        let layer = layer_of(tag)?;
        let lon_e7 = add_delta(self.base.0, get_i64(&mut bytes)?)?;
        let lat_e7 = add_delta(self.base.1, get_i64(&mut bytes)?)?;
        let (context, source_value) = if slot == 0 {
            (self.first_context, self.first_source)
        } else {
            let context = self.first_context.wrapping_add(get_i64(&mut bytes)? as u64);
            let source = zigzag(unzigzag(self.first_source).wrapping_add(get_i64(&mut bytes)?));
            (context, source)
        };
        let source_kind = source_kind_of(tag);
        let imported = source_kind == SourceKind::Other;
        let dataset = (imported && matches!(layer, Layer::Address | Layer::Poi))
            .then(|| get_u32(&mut bytes))
            .transpose()?;
        let mut fields = Fields {
            bytes,
            body,
            refs: 0,
            width: self.ref_width(),
            palette: self.palette,
        };
        let gers = if imported && layer == Layer::Poi {
            let index = fields.next_ref()?;
            Some(fields.palette.get(index)?)
        } else {
            None
        };
        Ok((
            Header {
                layer,
                lon_e7,
                lat_e7,
                context: ContextRef::of_code(context)?,
                disputed: false,
                centroid: tag & TAG_CENTROID != 0,
                line: tag & TAG_LINE != 0,
                source_kind,
                source_value,
                dataset,
                gers,
            },
            fields,
        ))
    }

    fn anchor(&self, slot: usize) -> Result<usize> {
        let plain = !self.continued & low_slots(slot);
        if plain == 0 {
            return Err(Error::Decode(
                "continued address has no anchor in its block",
            ));
        }
        Ok(63 - plain.leading_zeros() as usize)
    }

    fn continuation_index(&self, slot: usize) -> usize {
        (self.continued & low_slots(slot)).count_ones() as usize
    }

    fn continuations(&self) -> Result<Continuations<'a>> {
        let mut input = BitReader::new(self.tail);
        let empty = Column {
            input,
            code: Code::Packed(0),
        };
        let mut columns = [empty; 4];
        if self.continued == 0 {
            return Ok(Continuations {
                columns,
                units: input,
                width: 0,
            });
        }
        let mut lengths = [0; 4];
        for (column, length) in columns.iter_mut().zip(&mut lengths) {
            column.code = Code::read(&mut input)?;
            *length = usize::try_from(input.get(COLUMN_LENGTH_BITS)?)?;
        }
        let mut at = input.position();
        for (column, length) in columns.iter_mut().zip(lengths) {
            column.input = BitReader::starting_at(self.tail, at)?;
            at = at
                .checked_add(length)
                .ok_or(Error::Decode("record block is truncated"))?;
        }
        Ok(Continuations {
            columns,
            units: BitReader::starting_at(self.tail, at)?,
            width: self.ref_width(),
        })
    }

    fn source_kind(&self, slot: usize) -> SourceKind {
        let bit = 1 << slot;
        if self.ways & bit != 0 {
            SourceKind::Way
        } else if self.relations & bit != 0 {
            SourceKind::Relation
        } else {
            SourceKind::Node
        }
    }
}

#[derive(Clone, Copy)]
struct Column<'a> {
    input: BitReader<'a>,
    code: Code,
}

impl Column<'_> {
    fn next(&mut self) -> Result<u64> {
        let (window, available) = self.input.peek();
        if let Some((value, used)) = self.code.take(window, available) {
            self.input.skip(used);
            return Ok(value);
        }
        self.code.get(&mut self.input)
    }
}

struct Continuations<'a> {
    columns: [Column<'a>; 4],
    units: BitReader<'a>,
    width: u32,
}

impl Continuations<'_> {
    fn point(&mut self, previous: (i32, i32)) -> Result<(i32, i32)> {
        let [dx, dy, _, _] = &mut self.columns;
        Ok((
            add_delta(previous.0, unzigzag(dx.next()?))?,
            add_delta(previous.1, unzigzag(dy.next()?))?,
        ))
    }

    fn number(&mut self, plain: u32) -> Result<(ContinuedNumber, Option<u32>)> {
        let code = self.columns[2].next()?;
        let unit = (code & NUMBER_UNIT != 0)
            .then(|| {
                u32::try_from(self.units.get(self.width)?)
                    .map_err(|_| Error::Decode("a unit reference is out of range"))
            })
            .transpose()?;
        let value = code >> NUMBER_SHIFT;
        let number = if code & NUMBER_TEXT != 0 {
            ContinuedNumber::Text(
                u32::try_from(value).map_err(|_| Error::Decode("house number id out of range"))?,
            )
        } else {
            ContinuedNumber::Plain(
                u32::try_from(i64::from(plain) + unzigzag(value))
                    .map_err(|_| Error::Decode("house number out of range"))?,
            )
        };
        Ok((number, unit))
    }

    fn object_delta(&mut self) -> Result<i64> {
        Ok(unzigzag(self.columns[3].next()?))
    }

    fn skip_points(&mut self, count: usize) -> Result<()> {
        let [dx, dy, _, _] = &mut self.columns;
        for _ in 0..count {
            dx.next()?;
            dy.next()?;
        }
        Ok(())
    }

    fn skip(&mut self, count: usize) -> Result<()> {
        self.skip_points(count)?;
        let [_, _, number, object] = &mut self.columns;
        for _ in 0..count {
            if number.next()? & NUMBER_UNIT != 0 {
                self.units.get(self.width)?;
            }
            object.next()?;
        }
        Ok(())
    }
}

struct Entry<'a> {
    header: Header,
    fields: Fields<'a>,
    continued: Option<Continued>,
}

struct Continued {
    number: ContinuedNumber,
    unit: Option<u32>,
}

#[derive(Clone, Copy)]
enum ContinuedNumber {
    Plain(u32),
    Text(u32),
}

fn plain_point(base: (i32, i32), mut body: &[u8]) -> Result<(i32, i32)> {
    get_u8(&mut body)?;
    Ok((
        add_delta(base.0, get_i64(&mut body)?)?,
        add_delta(base.1, get_i64(&mut body)?)?,
    ))
}

fn low_slots(slot: usize) -> u64 {
    if slot >= 64 {
        u64::MAX
    } else {
        (1 << slot) - 1
    }
}

fn block_number_len(fields: &mut &[u8]) -> Result<Option<std::num::NonZeroU16>> {
    Ok(std::num::NonZeroU16::new(
        u16::try_from(get_u64(fields)?)
            .map_err(|_| Error::Decode("invalid block number length"))?,
    ))
}

const ALIAS_KIND_BITS: u32 = 2;
const GERS_ALIAS: u64 = 3;

pub(crate) fn put_aliases(
    out: &mut Vec<u8>,
    aliases: &[(ObjectType, i64)],
    gers: &[uuid::Uuid],
) -> Result<()> {
    put_u64(out, (aliases.len() + gers.len()) as u64);
    for (object_type, object_id) in aliases {
        let kind = match object_type {
            ObjectType::Node => 0,
            ObjectType::Way => 1,
            ObjectType::Relation => 2,
            ObjectType::Row => {
                return Err(Error::Inconsistent("an imported row is no alias".into()));
            }
        };
        let number = u64::try_from(*object_id)
            .ok()
            .filter(|number| number >> (u64::BITS - ALIAS_KIND_BITS) == 0)
            .ok_or_else(|| Error::Inconsistent(format!("alias {object_id} is out of range")))?;
        put_u64(out, number << ALIAS_KIND_BITS | kind);
    }
    for id in gers {
        put_u64(out, GERS_ALIAS);
        out.extend_from_slice(id.as_bytes());
    }
    Ok(())
}

type Aliases = (Vec<(ObjectType, i64)>, Vec<uuid::Uuid>);

pub(crate) fn aliases_field(fields: &mut &[u8]) -> Result<Aliases> {
    let count = get_u64(fields)?;
    if count > fields.len() as u64 {
        return Err(Error::Decode("alias list is truncated"));
    }
    let mut osm = Vec::new();
    let mut gers = Vec::new();
    for _ in 0..count {
        let value = get_u64(fields)?;
        let object_type = match value & ((1 << ALIAS_KIND_BITS) - 1) {
            0 => ObjectType::Node,
            1 => ObjectType::Way,
            2 => ObjectType::Relation,
            GERS_ALIAS if value == GERS_ALIAS => {
                let (bytes, rest) = fields
                    .split_first_chunk::<16>()
                    .ok_or(Error::Decode("a GERS alias is truncated"))?;
                gers.push(uuid::Uuid::from_bytes(*bytes));
                *fields = rest;
                continue;
            }
            _ => return Err(Error::Decode("an alias names no kind of object")),
        };
        let number = i64::try_from(value >> ALIAS_KIND_BITS)
            .map_err(|_| Error::Decode("alias is out of range"))?;
        osm.push((object_type, number));
    }
    Ok((osm, gers))
}

pub(crate) fn put_other_ways(out: &mut Vec<u8>, own: i64, ways: &[i64]) -> Result<()> {
    put_u64(out, ways.len() as u64);
    let mut before = own;
    for way in ways {
        let delta = way
            .checked_sub(before)
            .and_then(|delta| u64::try_from(delta).ok())
            .filter(|delta| *delta > 0)
            .ok_or_else(|| {
                Error::Inconsistent(format!(
                    "a street's way {way} is not above the way before it, {before}"
                ))
            })?;
        put_u64(out, delta);
        before = *way;
    }
    Ok(())
}

pub(crate) fn other_ways_field(fields: &mut &[u8], own: i64) -> Result<Vec<i64>> {
    let count = get_u64(fields)?;
    if count > fields.len() as u64 {
        return Err(Error::Decode("a street's way list is truncated"));
    }
    let mut before = own;
    (0..count)
        .map(|_| {
            before = i64::try_from(get_u64(fields)?)
                .ok()
                .and_then(|delta| before.checked_add(delta))
                .ok_or(Error::Decode("a street's way is out of range"))?;
            Ok(before)
        })
        .collect()
}

fn item_field(fields: &mut &[u8]) -> Result<Option<u32>> {
    match get_u64(fields)? {
        0 => Ok(None),
        item => u32::try_from(item)
            .map(Some)
            .map_err(|_| Error::Decode("Wikidata item is out of range")),
    }
}

fn road_class_field(fields: &mut &[u8]) -> Result<RoadClass> {
    RoadClass::from_byte(get_u8(fields)?).ok_or(Error::Decode("street has an unknown road class"))
}

fn country_field(fields: &mut &[u8]) -> Result<Option<CountryCode>> {
    match get_u64(fields)? {
        0 => Ok(None),
        code => u16::try_from(code)
            .ok()
            .and_then(CountryCode::from_u16)
            .map(Some)
            .ok_or(Error::Decode("postcode country is not a country code")),
    }
}

fn layer_of(tag: u8) -> Result<Layer> {
    Layer::ALL
        .get(usize::from(tag & TAG_LAYER_MASK))
        .copied()
        .ok_or(Error::Decode("record has an unknown layer code"))
}

fn source_kind_of(tag: u8) -> SourceKind {
    match tag >> TAG_SOURCE_SHIFT {
        0 => SourceKind::Node,
        1 => SourceKind::Way,
        2 => SourceKind::Relation,
        _ => SourceKind::Other,
    }
}

fn osm_source(source: &SourceProvenance) -> (SourceKind, u64) {
    let kind = match source.object_type {
        ObjectType::Node => SourceKind::Node,
        ObjectType::Way => SourceKind::Way,
        ObjectType::Relation => SourceKind::Relation,
        ObjectType::Row => SourceKind::Other,
    };
    (kind, zigzag(source.object_id))
}

fn layer_code(layer: Layer) -> u8 {
    Layer::ALL
        .iter()
        .position(|candidate| *candidate == layer)
        .expect("every layer has a code") as u8
}

type LineVertices = Vec<Vec<(i32, i32)>>;

fn line_coordinates(geometry: &Geometry) -> Result<Option<LineVertices>> {
    if let GeometryValue::Point { .. } = &geometry.value {
        return Ok(None);
    }
    let Some(parts) = line_parts(geometry) else {
        return Err(Error::BadGeometry(format!(
            "unsupported stored record geometry: {}",
            geometry.value.type_name()
        )));
    };
    if parts.is_empty() {
        return Err(Error::BadGeometry("line geometry has no parts".into()));
    }
    parts
        .into_iter()
        .map(|part| {
            if part.len() < 2 {
                return Err(Error::BadGeometry(
                    "line geometry needs at least two positions".into(),
                ));
            }
            part.iter()
                .map(|position| {
                    let [lon, lat, ..] = position.as_slice() else {
                        return Err(Error::BadGeometry(
                            "line position is missing lon/lat".into(),
                        ));
                    };
                    Ok((quantize(*lon)?, quantize(*lat)?))
                })
                .collect::<Result<Vec<_>>>()
        })
        .collect::<Result<Vec<_>>>()
        .map(Some)
}

pub(crate) fn quantize(value: f64) -> Result<i32> {
    if !value.is_finite() {
        return Err(Error::CoordinateNotFinite);
    }
    let scaled = (value * COORDINATE_SCALE).round();
    if scaled < i32::MIN as f64 || scaled > i32::MAX as f64 {
        return Err(Error::CoordinateOutOfRange { value });
    }
    Ok(scaled as i32)
}

pub(crate) fn dequantize(value: i32) -> f64 {
    value as f64 / COORDINATE_SCALE
}

pub(crate) fn bbox(extent: Extent) -> [f64; 4] {
    extent.map(dequantize)
}

fn add_delta(base: i32, delta: i64) -> Result<i32> {
    i32::try_from(i64::from(base) + delta)
        .map_err(|_| Error::Decode("coordinate delta is out of range"))
}

fn agreed_postcode(postcodes: &[String]) -> Option<String> {
    let first = postcodes.first()?;
    let key = crate::text_index::compact_postcode(first)?;
    postcodes
        .iter()
        .all(|postcode| crate::text_index::compact_postcode(postcode).as_ref() == Some(&key))
        .then(|| first.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{record::PlaceLayer, test_support::TempDir};

    fn line(points: &[[f64; 2]]) -> Geometry {
        Geometry::new(GeometryValue::LineString {
            coordinates: points.iter().map(|point| point.to_vec().into()).collect(),
        })
    }

    fn sample_records() -> Vec<Record> {
        let mut records = vec![
            Record::Address(AddressRecord {
                building: None,
                access: Vec::new(),
                disputed: false,
                street_postcodes: Vec::new(),
                address: AddressComponents {
                    block_number_len: None,
                    areas: vec!["Old Toronto".into(), "Liberty Village".into()],
                    number: "10".into(),
                    street: None,
                    place: Some("Market Square".into()),
                    unit: Some("2".into()),
                    locality: Some("Toronto".into()),
                    region: Some("ON".into()),
                    postcode: Some("M5V 1A1".into()),
                    country: Some("CA".into()),
                },
                geometry: point_geometry(-79.0, 43.0),
                location_precision: LocationPrecision::Centroid,
                source: SourceProvenance::osm(ObjectType::Node, 1),
            }),
            Record::Street(StreetRecord {
                other_ways: vec![5, 1_400_000_000],
                road_class: RoadClass::Residential,
                alt_names: vec!["Rue King".into(), "キングストリート".into()],
                locality: None,
                name: "King Street".into(),
                geometry: line(&[[-79.0, 43.0], [-79.001, 43.001], [-79.0015, 43.0]]),
                representative_point: [-79.0, 43.0],
                source: SourceProvenance::osm(ObjectType::Way, 2),
            }),
            Record::Postcode(PostcodeRecord {
                postcode: "M5V 1A1".into(),
                country: None,
                geometry: point_geometry(-79.0, 43.0),
                source: DerivedSourceProvenance::osm_address_records(12),
            }),
            Record::Interpolation(InterpolationRecord {
                address: InterpolationAddressComponents {
                    street: Some("King Street".into()),
                    place: None,
                    locality: Some("Toronto".into()),
                    region: None,
                    postcode: Some("M5V".into()),
                    country: Some("CA".into()),
                },
                interpolation: InterpolationRange {
                    kind: "even".into(),
                    start: 10,
                    end: 20,
                    step: 2,
                },
                anchor_node_ids: [10, 20],
                geometry: line(&[[-79.0, 43.0], [-79.001, 43.001]]),
                representative_point: [-79.0, 43.0],
                source: SourceProvenance::osm(ObjectType::Way, 5),
            }),
            Record::Poi(PoiRecord {
                alt_names: vec!["Tim's".into()],
                name: "Tim Hortons".into(),
                category: "amenity:cafe".into(),
                address: Some(AddressComponents {
                    block_number_len: None,
                    areas: Vec::new(),
                    number: "123".into(),
                    street: Some("King Street West".into()),
                    place: None,
                    unit: None,
                    locality: None,
                    region: None,
                    postcode: Some("M5V 1A1".into()),
                    country: None,
                }),
                geometry: point_geometry(-79.0, 43.0),
                location_precision: LocationPrecision::Centroid,
                source: SourceProvenance::osm(ObjectType::Way, 6),
                prominence: Prominence {
                    linked: true,
                    languages: 12,
                    importance: 0,
                },
                wikidata: None,
                brand: None,
                details: None,
                gers_aliases: Vec::new(),
                aliases: Vec::new(),
            }),
            Record::Poi(PoiRecord {
                alt_names: Vec::new(),
                name: "Riverdale Farm".into(),
                category: "tourism:attraction".into(),
                address: None,
                geometry: point_geometry(-79.0, 43.0),
                location_precision: LocationPrecision::Point,
                source: SourceProvenance::osm(ObjectType::Node, 7),
                prominence: Default::default(),
                wikidata: None,
                brand: None,
                details: None,
                gers_aliases: Vec::new(),
                aliases: Vec::new(),
            }),
        ];
        for layer in [
            PlaceLayer::Country,
            PlaceLayer::Region,
            PlaceLayer::District,
            PlaceLayer::Place,
            PlaceLayer::Locality,
            PlaceLayer::Neighbourhood,
        ] {
            records.push(Record::Place(
                layer,
                PlaceRecord {
                    alt_names: vec!["Lieu exemple".into()],
                    name: "Example place".into(),
                    place_type: "city".into(),
                    geometry: point_geometry(-79.0, 43.0),
                    source: SourceProvenance::osm(ObjectType::Relation, 3),
                    prominence: Default::default(),
                    wikidata: None,
                },
            ));
        }
        records.push(Record::Place(
            PlaceLayer::Country,
            PlaceRecord {
                alt_names: Vec::new(),
                name: "Canada".into(),
                place_type: "derived_country:CA".into(),
                geometry: point_geometry(-79.0, 43.0),
                source: SourceProvenance::osm(ObjectType::Relation, 4),
                prominence: Prominence {
                    importance: 180,
                    linked: true,
                    languages: 120,
                },
                wikidata: Some(16),
            },
        ));
        records
    }

    fn write_store(records: &[Record], contexts: &[Option<ContextRef>]) -> Reader {
        let root = TempDir::new("records");
        let scratch = Scratch::create(root.join("scratch")).expect("scratch");
        let mut writer = Writer::create(&scratch, &Budget::unlimited()).expect("writer");
        for (index, record) in records.iter().enumerate() {
            let id = writer
                .write(record, contexts.get(index).copied().flatten())
                .expect("write");
            assert_eq!(id, index as u64);
        }
        let path = root.join("pack.ogp");
        let mut pack = container::Writer::create(&path).expect("pack");
        writer.finish(&mut pack).expect("finish");
        pack.finish().expect("pack finish");
        Reader::open(&Container::open(&path).expect("open")).expect("reader")
    }

    fn detailed_poi(id: i64, details: Option<Box<PoiDetails>>) -> Record {
        Record::Poi(PoiRecord {
            alt_names: Vec::new(),
            name: "Queen Bakery".into(),
            category: "shop:bakery".into(),
            address: None,
            geometry: point_geometry(-79.0, 43.0),
            location_precision: LocationPrecision::Point,
            source: SourceProvenance::osm(ObjectType::Node, id),
            prominence: Default::default(),
            wikidata: None,
            brand: None,
            details,
            gers_aliases: Vec::new(),
            aliases: Vec::new(),
        })
    }

    #[test]
    fn a_poi_and_a_street_answer_with_the_box_around_them() {
        let text = |value: &str| Some(value.to_string());
        let hall = [-790_002_000, 429_999_000, -789_998_500, 430_001_250];
        let street = |id: i64, parts: Vec<Vec<[f64; 2]>>| {
            Record::Street(StreetRecord {
                name: "Quay Street".into(),
                road_class: RoadClass::Residential,
                alt_names: Vec::new(),
                locality: None,
                representative_point: parts[0][0],
                geometry: line_geometry(
                    parts
                        .into_iter()
                        .map(|part| {
                            part.into_iter()
                                .map(|[lon, lat]| vec![lon, lat].into())
                                .collect()
                        })
                        .collect(),
                ),
                source: SourceProvenance::osm(ObjectType::Way, id),
                other_ways: Vec::new(),
            })
        };
        let records = [
            detailed_poi(
                0,
                PoiDetails {
                    extent: Some(hall),
                    ..PoiDetails::default()
                }
                .kept(),
            ),
            detailed_poi(
                1,
                PoiDetails {
                    access: Vec::new(),
                    contact: None,
                    opening_hours: text("24/7"),
                    extent: Some(hall),
                    cuisine: Vec::new(),
                }
                .kept(),
            ),
            detailed_poi(2, PoiDetails::stated(None, text("24/7"))),
            detailed_poi(3, None),
            street(
                4,
                vec![vec![[-79.2, 43.1], [-79.19, 43.12], [-79.21, 43.11]]],
            ),
            street(
                5,
                vec![
                    vec![[179.9, -16.5], [180.0, -16.4]],
                    vec![[-180.0, -16.4], [-179.95, -16.3]],
                ],
            ),
        ];
        let reader = write_store(&records, &[]);
        for (id, record) in records.iter().enumerate() {
            assert_eq!(&reader.record(id as u64).expect("record"), record, "{id}");
        }
        let boxes = (0..records.len() as u64)
            .map(|id| reader.summary(id).expect("summary").bbox)
            .collect::<Vec<_>>();
        assert_eq!(
            boxes,
            [
                Some([-79.0002, 42.9999, -78.99985, 43.000125]),
                Some([-79.0002, 42.9999, -78.99985, 43.000125]),
                None,
                None,
                Some([-79.21, 43.1, -79.19, 43.12]),
                Some([179.9, -16.5, -179.95, -16.3]),
            ]
        );
        assert_eq!(
            reader.summary(1).expect("summary").opening_hours,
            text("24/7")
        );
        let bare = serde_json::to_value(reader.summary(3).expect("summary")).expect("value");
        assert_eq!(bare.get("bbox"), None);
    }

    #[test]
    fn an_address_without_a_postcode_has_the_one_its_street_agrees_on() {
        let house = |id: i64, postcodes: &[&str], access: Vec<Entrance>| {
            Record::Address(AddressRecord {
                building: None,
                access,
                disputed: false,
                street_postcodes: postcodes.iter().map(|code| code.to_string()).collect(),
                address: AddressComponents {
                    block_number_len: None,
                    areas: Vec::new(),
                    number: (id * 2).to_string(),
                    street: Some(format!("Street {}", postcodes.len())),
                    place: None,
                    unit: None,
                    locality: Some("Toronto".into()),
                    region: None,
                    postcode: None,
                    country: None,
                },
                geometry: point_geometry(-79.0 + id as f64 * 1e-4, 43.0),
                location_precision: LocationPrecision::Point,
                source: SourceProvenance::osm(ObjectType::Way, id),
            })
        };
        let door = vec![Entrance {
            at: [-790_000_500, 430_000_000],
            kind: "main".to_string(),
        }];
        let records = [
            house(1, &["M5V 1A1", "m5v1a1"], Vec::new()),
            house(2, &["M5V 1A1", "m5v1a1"], door),
            house(3, &["M5V 1A1", "M5V 2B2", "M5V 3C3"], Vec::new()),
            house(4, &[], Vec::new()),
        ];
        let reader = write_store(&records, &[]);
        let agreed = |id: u64| reader.summary(id).expect("summary").street_postcode;
        assert_eq!(agreed(0).as_deref(), Some("M5V 1A1"));
        assert_eq!(agreed(1).as_deref(), Some("M5V 1A1"));
        assert_eq!(agreed(2), None, "the street's addresses disagree");
        assert_eq!(agreed(3), None, "the street's addresses state none");
    }

    #[test]
    fn an_address_round_trips_the_building_it_is_drawn_as() {
        let house = |id: i64, number: &str, building: Option<Building>, access: Vec<Entrance>| {
            Record::Address(AddressRecord {
                access,
                building,
                disputed: false,
                street_postcodes: Vec::new(),
                address: AddressComponents {
                    block_number_len: None,
                    areas: Vec::new(),
                    number: number.into(),
                    street: Some("King Street".into()),
                    place: None,
                    unit: None,
                    locality: Some("Toronto".into()),
                    region: None,
                    postcode: None,
                    country: None,
                },
                geometry: point_geometry(-79.0 + id as f64 * 1e-4, 43.0),
                location_precision: LocationPrecision::Centroid,
                source: SourceProvenance::osm(ObjectType::Way, id),
            })
        };
        let unnamed = || Some(Building::default());
        let named = |name: &str| {
            Some(Building {
                name: Some(name.into()),
            })
        };
        let door = vec![Entrance {
            at: [-789_996_000, 430_000_000],
            kind: "main".to_string(),
        }];
        let records = [
            house(1, "2", None, Vec::new()),
            house(2, "4", unnamed(), Vec::new()),
            house(3, "6", unnamed(), Vec::new()),
            house(4, "8", named("Building 41"), Vec::new()),
            house(5, "10", None, Vec::new()),
            house(6, "12", named("Hall"), door),
            house(7, "14", named("Hall"), Vec::new()),
        ];
        let reader = write_store(&records, &[]);
        for (id, record) in records.iter().enumerate() {
            assert_eq!(&reader.record(id as u64).expect("record"), record, "{id}");
            let Record::Address(address) = record else {
                unreachable!("an address");
            };
            assert_eq!(
                reader.summary(id as u64).expect("summary").building,
                address.building,
                "{id}"
            );
        }
    }

    #[test]
    fn a_poi_and_an_address_round_trip_their_entrances() {
        let entrance = |lon: i32, lat: i32, kind: &str| Entrance {
            at: [lon, lat],
            kind: kind.to_string(),
        };
        let doors = vec![
            entrance(-790_000_500, 430_000_000, "main"),
            entrance(-789_999_000, 430_001_250, "service"),
        ];
        let house = |id: i64, number: &str, access: Vec<Entrance>| {
            Record::Address(AddressRecord {
                building: None,
                access,
                disputed: false,
                street_postcodes: vec!["M5V 1A1".into()],
                address: AddressComponents {
                    block_number_len: None,
                    areas: Vec::new(),
                    number: number.into(),
                    street: Some("King Street".into()),
                    place: None,
                    unit: None,
                    locality: Some("Toronto".into()),
                    region: None,
                    postcode: None,
                    country: None,
                },
                geometry: point_geometry(-79.0 + id as f64 * 1e-4, 43.0),
                location_precision: LocationPrecision::Point,
                source: SourceProvenance::osm(ObjectType::Way, id),
            })
        };
        let records = [
            house(1, "4", Vec::new()),
            house(2, "6", doors.clone()),
            house(3, "8", Vec::new()),
            house(4, "10", Vec::new()),
            house(5, "12", vec![entrance(-789_995_000, 430_000_000, "yes")]),
            detailed_poi(
                6,
                PoiDetails {
                    access: doors,
                    ..PoiDetails::default()
                }
                .kept(),
            ),
            detailed_poi(
                7,
                PoiDetails {
                    contact: None,
                    opening_hours: Some("24/7".into()),
                    extent: Some([-790_002_000, 429_999_000, -789_998_500, 430_001_250]),
                    access: vec![entrance(-790_002_000, 430_000_000, "staircase")],
                    cuisine: vec!["pizza".into(), "italian".into()],
                }
                .kept(),
            ),
            detailed_poi(8, None),
        ];
        let reader = write_store(&records, &[]);
        for (id, record) in records.iter().enumerate() {
            assert_eq!(&reader.record(id as u64).expect("record"), record, "{id}");
        }
        let point = |lon: f64, lat: f64, kind: &str| AccessPoint {
            lon,
            lat,
            kind: kind.to_string(),
        };
        let both = vec![
            point(-79.00005, 43.0, "main"),
            point(-78.9999, 43.000125, "service"),
        ];
        let access = (0..records.len() as u64)
            .map(|id| reader.summary(id).expect("summary").access)
            .collect::<Vec<_>>();
        assert_eq!(
            access,
            [
                Vec::new(),
                both.clone(),
                Vec::new(),
                Vec::new(),
                vec![point(-78.9995, 43.0, "yes")],
                both,
                vec![point(-79.0002, 43.0, "staircase")],
                Vec::new(),
            ]
        );
        assert_eq!(
            (1..5)
                .map(|id| reader.summary(id).expect("summary").name)
                .collect::<Vec<_>>(),
            [
                "6 King Street",
                "8 King Street",
                "10 King Street",
                "12 King Street"
            ]
        );
        assert_eq!(
            reader.record_json(1).expect("json")["access"],
            json!([
                {"lon": -79.00005, "lat": 43.0, "kind": "main"},
                {"lon": -78.9999, "lat": 43.000125, "kind": "service"},
            ])
        );
        assert_eq!(
            reader.record_json(6).expect("json")["access"],
            json!([{"lon": -79.0002, "lat": 43.0, "kind": "staircase"}])
        );
        for bare in [0, 2, 7] {
            assert_eq!(
                reader.record_json(bare).expect("json").get("access"),
                None,
                "{bare}"
            );
            let summary = serde_json::to_value(reader.summary(bare).expect("summary"));
            assert_eq!(summary.expect("value").get("access"), None, "{bare}");
        }
    }

    #[test]
    fn a_poi_round_trips_the_contact_and_hours_it_states() {
        let text = |value: &str| Some(value.to_string());
        let full = Contact {
            fax: None,
            phone: text("+1 416-555-0111"),
            website: text("https://queenbakery.example/"),
            email: text("hello@queenbakery.example"),
        };
        let hours = "Mo-Fr 07:00-18:00; Sa 08:00-14:00";
        let stated = [
            (Some(full.clone()), text(hours)),
            (Some(full), None),
            (None, text(hours)),
            (Contact::stated(text("+1 416-555-0111"), None, None), None),
            (
                Contact::stated(None, text("queenbakery.example"), None),
                None,
            ),
            (
                Contact::stated(None, None, text("hello@queenbakery.example")),
                text("24/7"),
            ),
            (None, None),
        ];
        let records = stated
            .iter()
            .enumerate()
            .map(|(id, (contact, hours))| {
                detailed_poi(
                    id as i64,
                    PoiDetails::stated(contact.clone(), hours.clone()),
                )
            })
            .collect::<Vec<_>>();
        let reader = write_store(&records, &[]);
        for (id, (record, (contact, hours))) in records.iter().zip(&stated).enumerate() {
            let id = id as u64;
            assert_eq!(&reader.record(id).expect("record"), record);
            let summary = reader.summary(id).expect("summary");
            assert_eq!((&summary.contact, &summary.opening_hours), (contact, hours));
        }
        assert_eq!(
            reader.record_json(0).expect("json")["contact"],
            json!({
                "phone": "+1 416-555-0111",
                "website": "https://queenbakery.example/",
                "email": "hello@queenbakery.example",
            })
        );
        assert_eq!(reader.record_json(0).expect("json")["opening_hours"], hours);
        let bare = reader.record_json(6).expect("json");
        assert_eq!(bare.get("contact"), None);
        assert_eq!(bare.get("opening_hours"), None);
        assert_eq!(
            serde_json::to_value(reader.summary(3).expect("summary")).expect("value")["contact"],
            json!({"phone": "+1 416-555-0111"})
        );
        let bare = serde_json::to_value(reader.summary(6).expect("summary")).expect("value");
        assert_eq!(bare.get("contact"), None);
        assert_eq!(bare.get("opening_hours"), None);
    }

    #[test]
    fn round_trips_every_layer_and_matches_summaries() {
        let records = sample_records();
        let reader = write_store(&records, &[]);
        assert_eq!(reader.record_count(), records.len() as u64);
        for (id, record) in records.iter().enumerate() {
            let id = id as u64;
            assert_eq!(&reader.record(id).expect("record"), record);
            let summary = reader.summary(id).expect("summary");
            let full = reader.record_json(id).expect("json");
            assert_eq!(summary.id, full["id"]);
            assert_eq!(summary.label, full["label"]);
            assert_eq!(summary.layer, full["layer"]);
            assert_eq!(
                serde_json::to_value(&summary.source).expect("source"),
                full["source"]
            );
            let point = summary.point.expect("point");
            assert_eq!((point.lon, point.lat), (-79.0, 43.0));
        }
        let canada = records.len() as u64 - 1;
        assert_eq!(
            reader.prominence(canada).expect("prominence"),
            Some(Prominence {
                importance: 180,
                linked: true,
                languages: 120,
            })
        );
        assert_eq!(reader.record_json(canada).expect("json")["wikidata"], "Q16");
        assert_eq!(
            reader.record_json(3).expect("interpolation")["anchor_ids"],
            json!(["osm:node:10", "osm:node:20"])
        );
        let poi = reader.summary(4).expect("POI summary");
        assert_eq!(poi.layer, "poi");
        assert_eq!(poi.category.as_deref(), Some("amenity:cafe"));
        assert_eq!(poi.label, "Tim Hortons, 123 King Street West, M5V 1A1");
        assert_eq!(
            poi.point.expect("point").precision,
            PointPrecision::Centroid
        );
        assert_eq!(
            reader
                .summary(5)
                .expect("POI summary")
                .point
                .expect("point")
                .precision,
            PointPrecision::Point
        );
        assert_eq!(
            reader.postcode(4).expect("postcode").as_deref(),
            Some("M5V 1A1")
        );
        assert_eq!(reader.postcode(5).expect("postcode"), None);
        assert_eq!(
            reader.names(0).expect("address names"),
            Vec::<String>::new()
        );
        assert_eq!(
            reader.names(1).expect("street names"),
            vec!["King Street", "Rue King", "キングストリート"]
        );
        assert_eq!(
            reader.names(4).expect("POI names"),
            vec!["Tim Hortons", "Tim's"]
        );
        for (id, record) in records.iter().enumerate() {
            assert_eq!(
                reader.names(id as u64).expect("names"),
                record.names(),
                "record {id}"
            );
        }
        assert_eq!(reader.line(0).expect("address line"), None);
        assert_eq!(
            reader.line(1).expect("street line"),
            Some(vec![vec![
                [-790_000_000, 430_000_000],
                [-790_010_000, 430_010_000],
                [-790_015_000, 430_000_000]
            ]])
        );
    }

    #[test]
    fn string_dictionary_is_bounded_by_the_segment() {
        let root = TempDir::new("segments");
        let scratch = Scratch::create(root.join("scratch")).expect("scratch");
        let budget = Budget::unlimited();
        let mut writer = Writer::create(&scratch, &budget)
            .expect("writer")
            .with_segment_records(100);
        let base = sample_records().remove(0);
        let mut records = Vec::new();
        let mut most_resident = 0;
        for index in 0..1_050 {
            let mut record = base.clone();
            if let Record::Address(address) = &mut record {
                address.address.street = Some(format!("Street {index}"));
                address.address.number = (index % 7).to_string();
            }
            writer.write(&record, None).expect("write");
            most_resident = most_resident.max(writer.resident_strings());
            assert!(budget.used() >= writer.resident_strings() * DICTIONARY_ENTRY_OVERHEAD);
            records.push(record);
        }
        assert!(
            most_resident <= 100_u64.next_multiple_of(BLOCK_RECORDS) as usize + 14,
            "dictionary held {most_resident} strings"
        );
        assert!(budget.peak() < 200 * (DICTIONARY_ENTRY_OVERHEAD + 16));
        let path = root.join("pack.ogp");
        let mut pack = container::Writer::create(&path).expect("pack");
        writer.finish(&mut pack).expect("finish");
        pack.finish().expect("pack finish");
        let reader = Reader::open(&Container::open(&path).expect("open")).expect("reader");
        for (id, record) in records.iter().enumerate() {
            assert_eq!(&reader.record(id as u64).expect("record"), record);
        }
    }

    #[test]
    fn string_dictionary_stays_within_its_share_of_a_small_budget() {
        let root = TempDir::new("dictionary");
        let scratch = Scratch::create(root.join("scratch")).expect("scratch");
        let budget = Budget::new(1 << 20);
        let mut writer = Writer::create(&scratch, &budget).expect("writer");
        let base = sample_records().remove(0);
        for index in 0..5_000 {
            let mut record = base.clone();
            if let Record::Address(address) = &mut record {
                address.address.street = Some(format!("Unique Street Number {index}"));
            }
            writer.write(&record, None).expect("write");
        }
        let share = budget.limit() / DICTIONARY_BUDGET_FRACTION;
        let slack = BLOCK_RECORDS as usize * (64 + DICTIONARY_ENTRY_OVERHEAD);
        assert!(
            budget.peak() <= share + slack,
            "dictionary peaked at {} of {share}",
            budget.peak()
        );
        assert!(writer.strings.segments.len() > 1);
        let path = root.join("pack.ogp");
        let mut pack = container::Writer::create(&path).expect("pack");
        writer.finish(&mut pack).expect("finish");
        pack.finish().expect("pack finish");
        let reader = Reader::open(&Container::open(&path).expect("open")).expect("reader");
        for id in [0, 2_499, 4_999] {
            let Record::Address(address) = reader.record(id).expect("record") else {
                panic!("address");
            };
            assert_eq!(
                address.address.street.as_deref(),
                Some(format!("Unique Street Number {id}").as_str())
            );
        }
    }

    #[test]
    fn continues_a_street_run_and_reads_every_address_back() {
        let anchor = sample_records().remove(0);
        let street = sample_records().remove(1);
        let mut records = Vec::new();
        let mut contexts = Vec::new();
        let numbers = [
            "1",
            "3",
            "3A",
            "007",
            "0",
            "12;14",
            "4294967295",
            "5",
            "2",
            "100",
            "99",
        ];
        for index in 0..BLOCK_RECORDS * 2 + 9 {
            let mut record = anchor.clone();
            if let Record::Address(address) = &mut record {
                let index_i64 = index as i64;
                address.address.number = numbers[index as usize % numbers.len()].to_string();
                address.address.unit = (index % 5 == 0).then(|| format!("Unit {index}"));
                address.geometry =
                    point_geometry(-79.0 + index as f64 * 0.0001, 43.0 - index as f64 * 0.00007);
                address.location_precision = if index % 3 == 0 {
                    LocationPrecision::Centroid
                } else {
                    LocationPrecision::Point
                };
                address.source = SourceProvenance::osm(
                    if index % 4 == 0 {
                        ObjectType::Way
                    } else {
                        ObjectType::Node
                    },
                    1_000_000 - index_i64 * 37,
                );
                address.disputed = index % 7 == 3;
                if index == 70 {
                    address.address.postcode = Some("M5V 9Z9".into());
                }
            }
            if index == 20 {
                records.push(street.clone());
                contexts.push(None);
            }
            let context = (index != 30).then_some(ContextRef {
                tuple_id: 4,
                ambiguous: false,
            });
            records.push(record);
            contexts.push(context);
        }
        let reader = write_store(&records, &contexts);
        let mut scanned = Vec::new();
        for block in 0..reader.block_count() {
            reader
                .block_points(block, |id, layer, lon, lat, line| {
                    scanned.push((id, layer, lon, lat, line));
                    Ok(())
                })
                .expect("block points");
        }
        assert_eq!(scanned.len(), records.len());
        for (index, record) in records.iter().enumerate() {
            let id = index as u64;
            assert_eq!(&reader.record(id).expect("record"), record, "record {id}");
            assert_eq!(
                reader.header(id).expect("header").context,
                contexts[index],
                "record {id}"
            );
            let [lon, lat] = record.display_point().expect("point");
            let (layer, point_lon, point_lat) = reader.point(id).expect("point");
            assert_eq!(
                (
                    layer,
                    quantize(point_lon).unwrap(),
                    quantize(point_lat).unwrap()
                ),
                (
                    record.layer(),
                    quantize(lon).unwrap(),
                    quantize(lat).unwrap()
                )
            );
            assert_eq!(
                (
                    scanned[index].0,
                    scanned[index].1,
                    scanned[index].2,
                    scanned[index].3
                ),
                (
                    id,
                    record.layer(),
                    quantize(lon).unwrap(),
                    quantize(lat).unwrap()
                )
            );
            let summary = reader.summary(id).expect("summary");
            assert_eq!(summary.id, reader.record_json(id).expect("json")["id"]);
        }
        assert!(reader.record(records.len() as u64).is_err());
    }

    #[test]
    fn keeps_imported_rows_apart_from_osm_runs() {
        let osm = sample_records().remove(0);
        let mut records = Vec::new();
        for (index, dataset) in [
            None,
            Some("openaddresses:nz/countrywide"),
            Some("openaddresses:nz/countrywide"),
            Some("openaddresses:au/countrywide"),
            None,
            Some("openaddresses:au/countrywide"),
        ]
        .into_iter()
        .enumerate()
        {
            let mut record = osm.clone();
            if let Record::Address(address) = &mut record {
                address.address.number = (index * 2).to_string();
                address.location_precision = LocationPrecision::Point;
                if let Some(dataset) = dataset {
                    address.source = SourceProvenance::imported(dataset, 1_000 + index as i64);
                }
            }
            records.push(record);
        }
        let reader = write_store(&records, &[]);
        for (index, record) in records.iter().enumerate() {
            let id = index as u64;
            assert_eq!(&reader.record(id).expect("record"), record, "record {id}");
            let summary = reader.summary(id).expect("summary");
            assert_eq!(summary.id, reader.record_json(id).expect("json")["id"]);
        }
        assert_eq!(
            reader.summary(2).expect("summary").id,
            "openaddresses:nz/countrywide:row:1002"
        );
        assert_eq!(
            reader.summary(2).expect("summary").source.dataset,
            "openaddresses:nz/countrywide"
        );
    }

    fn store_with_budget(records: &[Record], budget: &Arc<Budget>) -> Reader {
        let root = TempDir::new("records-budget");
        let scratch = Scratch::create(root.join("scratch")).expect("scratch");
        let mut writer = Writer::create(&scratch, budget).expect("writer");
        for record in records {
            writer.write(record, None).expect("write");
        }
        let path = root.join("pack.ogp");
        let mut pack = container::Writer::create(&path).expect("pack");
        writer.finish(&mut pack).expect("finish");
        pack.finish().expect("pack finish");
        Reader::open(&Container::open(&path).expect("open")).expect("reader")
    }

    fn postcode(code: &str, count: u64) -> Record {
        Record::Postcode(PostcodeRecord {
            postcode: code.into(),
            country: None,
            geometry: point_geometry(-79.0, 43.0),
            source: DerivedSourceProvenance::osm_address_records(count),
        })
    }

    #[test]
    fn palettes_of_no_one_and_many_strings_read_back() {
        let one = vec![postcode("M5V 1A1", 1)];
        let same: Vec<Record> = (0..BLOCK_RECORDS + 3)
            .map(|count| postcode("M5V 1A1", count))
            .collect();
        let two: Vec<Record> = (0..BLOCK_RECORDS + 3)
            .map(|count| postcode(if count % 2 == 0 { "" } else { "東京駅" }, count))
            .collect();
        let many: Vec<Record> = (0..BLOCK_RECORDS * 3)
            .map(|count| postcode(&format!("Ålborg {count} 東京"), count))
            .collect();
        for records in [one, same, two, many, sample_records()] {
            let reader = write_store(&records, &[]);
            for (id, record) in records.iter().enumerate() {
                assert_eq!(&reader.record(id as u64).expect("record"), record, "{id}");
            }
        }
    }

    #[test]
    fn a_street_run_with_far_jumps_reads_back() {
        let base = sample_records().remove(0);
        let records: Vec<Record> = (0..BLOCK_RECORDS * 2)
            .map(|index| {
                let mut record = base.clone();
                if let Record::Address(address) = &mut record {
                    let far = index % 9 == 4;
                    address.address.number = if index % 11 == 7 {
                        format!("{index}B")
                    } else if far {
                        "4000000000".into()
                    } else {
                        index.to_string()
                    };
                    address.address.unit = (index % 3 == 0).then(|| format!("Unit {index}"));
                    let lon = dequantize(if far {
                        1_799_990_000
                    } else {
                        -1_799_990_000 + index as i32 * 10
                    });
                    address.geometry = point_geometry(lon, -16.5);
                    address.source = SourceProvenance::osm(
                        ObjectType::Node,
                        if far {
                            i64::MAX - index as i64
                        } else {
                            1 + index as i64
                        },
                    );
                }
                record
            })
            .collect();
        let reader = write_store(&records, &[]);
        let mut numbers = Vec::new();
        reader
            .address_numbers(0, records.len() as u64, |id, number, unit| {
                numbers.push((id, number.to_string(), unit.map(str::to_string)));
                Ok(())
            })
            .expect("numbers");
        for (id, record) in records.iter().enumerate() {
            assert_eq!(&reader.record(id as u64).expect("record"), record, "{id}");
            let Record::Address(address) = record else {
                panic!("address");
            };
            assert_eq!(
                numbers[id],
                (
                    id as u64,
                    address.address.number.clone(),
                    address.address.unit.clone()
                )
            );
        }
    }

    #[test]
    fn lines_of_one_and_many_parts_read_back() {
        let street = |id: i64, parts: Vec<Vec<[f64; 2]>>| {
            Record::Street(StreetRecord {
                name: String::new(),
                road_class: RoadClass::Residential,
                alt_names: Vec::new(),
                locality: Some("東京".into()),
                representative_point: parts[0][0],
                geometry: line_geometry(
                    parts
                        .into_iter()
                        .map(|part| {
                            part.into_iter()
                                .map(|[lon, lat]| vec![lon, lat].into())
                                .collect()
                        })
                        .collect(),
                ),
                source: SourceProvenance::osm(ObjectType::Way, id),
                other_ways: Vec::new(),
            })
        };
        let long: Vec<[f64; 2]> = (0..500)
            .map(|index| {
                [
                    dequantize(index * 7_000 - 1_799_000_000),
                    dequantize(index % 7),
                ]
            })
            .collect();
        let records = vec![
            street(1, vec![vec![[0.0, 0.0], [0.0, 0.0]]]),
            street(
                2,
                vec![long.clone(), vec![[180.0, 90.0], [-180.0, -90.0]], long],
            ),
            street(3, vec![vec![[-180.0, 0.0], [180.0, 0.0], [-180.0, 0.0]]]),
        ];
        let reader = write_store(&records, &[]);
        for (id, record) in records.iter().enumerate() {
            assert_eq!(&reader.record(id as u64).expect("record"), record, "{id}");
            assert!(reader.line(id as u64).expect("line").is_some());
        }
    }

    #[test]
    fn a_small_budget_spills_the_string_sort_and_reads_back() {
        let budget = Budget::new(1 << 20);
        let records: Vec<Record> = (0..20_000)
            .map(|count| {
                postcode(
                    &format!("{:08} {}", (count * 7919) % 20_000, "x".repeat(40)),
                    count,
                )
            })
            .collect();
        let reader = store_with_budget(&records, &budget);
        for id in [0, 1, 63, 64, 9_999, 19_999] {
            assert_eq!(&reader.record(id).expect("record"), &records[id as usize]);
        }
    }

    #[test]
    fn a_corrupt_block_is_an_error_not_a_panic() {
        let records = sample_records();
        let root = TempDir::new("records-corrupt");
        let scratch = Scratch::create(root.join("scratch")).expect("scratch");
        let mut writer = Writer::create(&scratch, &Budget::unlimited()).expect("writer");
        for record in &records {
            writer.write(record, None).expect("write");
        }
        let path = root.join("pack.ogp");
        let mut pack = container::Writer::create(&path).expect("pack");
        writer.finish(&mut pack).expect("finish");
        pack.finish().expect("pack finish");
        let reader = Reader::open(&Container::open(&path).expect("open")).expect("reader");
        let blocks = reader.blocks.as_slice().to_vec();
        for at in 0..blocks.len() {
            for flip in [0x01, 0x80, 0xff] {
                let mut bytes = blocks.clone();
                bytes[at] ^= flip;
                read_everything(&reader, &bytes);
            }
        }
    }

    fn read_everything(reader: &Reader, blocks: &[u8]) {
        let mut corrupt = reader.clone();
        let root = TempDir::new("records-corrupt-probe");
        let container_path = root.join("pack.ogp");
        let mut pack = container::Writer::create(&container_path).expect("pack");
        pack.add("blocks", 1, blocks).expect("section");
        pack.finish().expect("pack finish");
        corrupt.blocks = Container::open(&container_path)
            .expect("open")
            .section("blocks", 1)
            .expect("section");
        for id in 0..corrupt.record_count() {
            let _ = corrupt.record(id);
            let _ = corrupt.summary(id);
            let _ = corrupt.line(id);
            let _ = corrupt.point(id);
        }
        let _ = corrupt.block_ids(0);
        let _ = corrupt.block_points(0, |_, _, _, _, _| Ok(()));
        let _ = corrupt.address_numbers(0, corrupt.record_count(), |_, _, _| Ok(()));
    }
}
