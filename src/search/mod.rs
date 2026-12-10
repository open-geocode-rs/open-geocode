use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    fmt, io,
    ops::{Bound, Range},
    path::Path,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use crate::error::{Error, Result};
use levenshtein_automata::{DFA, Distance, SINK_STATE};
use serde::Serialize;
use structured::{Place, StructuredIndex};
use tantivy::{
    DocAddress, DocId, DocSet, IndexReader, Score, Searcher, SegmentReader, Term,
    collector::TopDocs,
    columnar::{Column, StrColumn},
    index::SegmentId,
    query::{
        BooleanQuery, BoostQuery, ConstScoreQuery, Occur, PhrasePrefixQuery, PhraseQuery, Query,
        RangeQuery, TermQuery,
    },
    schema::{Field, IndexRecordOption},
};

use crate::country::CountryCode;
use crate::feature_properties::Accuracy;
use crate::feature_properties::Highlight;
use crate::feature_properties::PartMatch;
use crate::feature_properties::QueryMatch;
use crate::geo::dequantize;
use crate::geo::quantize;
use crate::util::street_words::STREET_TYPE_ABBREVIATIONS;
use crate::util::street_words::direction_word;
use crate::util::street_words::expand_address_abbreviations;
use crate::util::street_words::expand_final_direction;
use crate::util::street_words::is_numeric_token;
use crate::util::street_words::is_street_type;
use crate::{
    confidence::{Agreement, Features},
    context_postings::ContextPostings,
    pack::{self, Point, PointPrecision, RowIndex, Summary},
    parse::{
        lattice::{
            self, Explanation, LabelSet, LatticeTagger, Tokens, automaton_builder,
            dictionary::{Dictionaries, Field as NameField, designates_unit},
            dictionary_key, glued_stem,
        },
        types::{Label, Tagged},
    },
    rank::{Ranker, Signals},
    record::labels,
    record::{AddressComponents, AddressRecord, Layer, ObjectType, PlaceLayer, PoiRecord, Record},
    spatial_index,
    text_index::{
        AREA_POSTCODE_FIELD, COUNTRY_CODE_FIELD, Fields, HOUSE_NUMBER_FIELD,
        INTERPOLATION_END_FIELD, INTERPOLATION_START_FIELD, MAX_LAT_FIELD, MAX_LON_FIELD,
        MIN_LAT_FIELD, MIN_LON_FIELD, NAME_WORDS_FIELD, PARCEL_LAYER, PLACE_RANK_FIELD,
        POSTCODE_AREA_RADIUS_M, PROMINENCE_FIELD, RANK_POSTCODE_FIELD, RECORD_COUNT_FIELD,
        address_number_terms, base_house_number, compact_postcode, open_text_index,
        street_search_text,
    },
    util::fold::{exact_key, replaced_characters, search_key},
    util::geo::haversine_m,
};

pub mod confidence;
pub mod rank;
pub(crate) mod road;
mod sidecar;
pub mod structured;

#[derive(Clone)]
pub struct TextSearcher {
    pack: Arc<pack::Reader>,
    spatial: spatial_index::Reader,
    reader: IndexReader,
    fields: Fields,
    context: Arc<ContextPostings>,
    tagger: Arc<LatticeTagger>,
    columns: Arc<HashMap<SegmentId, SegmentColumns>>,
    parcel_statistics: Arc<ParcelStatistics>,
    confidence: Option<confidence::Model>,
    ranker: Option<Ranker>,
    places: bool,
    budget: Duration,
    structured: Option<Arc<StructuredIndex>>,
    prefix_lists: Option<Arc<prefix_lists::PrefixLists>>,
    famed: Option<Arc<famed::Famed>>,
    segments: Arc<[(SegmentId, DocId, DocId)]>,
    token_totals: Arc<HashMap<Field, u64>>,
    blocks: Arc<near::Blocks>,
    near_words: Arc<Memo<NearWords, Arc<[String]>>>,
    area_words: Arc<Memo<RowIndex, Arc<[String]>>>,
}

const MEMO_ENTRIES: usize = 1 << 16;

struct Memo<K, V>(std::sync::Mutex<HashMap<K, V>>);

impl<K, V> Default for Memo<K, V> {
    fn default() -> Self {
        Self(std::sync::Mutex::default())
    }
}

impl<K: Eq + std::hash::Hash, V: Clone> Memo<K, V> {
    fn get_or(&self, key: K, make: impl FnOnce() -> Result<V>) -> Result<V> {
        if let Some(held) = self.held().get(&key) {
            return Ok(held.clone());
        }
        let made = make()?;
        let mut held = self.held();
        if held.len() >= MEMO_ENTRIES {
            held.clear();
        }
        held.insert(key, made.clone());
        Ok(made)
    }

    fn held(&self) -> std::sync::MutexGuard<'_, HashMap<K, V>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

type NearWords = (Field, Box<str>, Option<Box<str>>, Edits);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Edits {
    Whole(u8),
    Prefix(u8),
}

impl fmt::Debug for TextSearcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TextSearcher")
            .field("segments", &self.columns.len())
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
struct SegmentColumns {
    record_id: Column<u64>,
    record_count: Column<u64>,
    house_number: Column<u64>,
    interpolation_start: Column<u64>,
    interpolation_end: Column<u64>,
    rank_postcode: Option<StrColumn>,
    area_postcode: Option<StrColumn>,
    country_code: Option<StrColumn>,
    extent: ExtentColumns,
    name_words: Column<u64>,
    place_rank: Column<u64>,
    prominence: Column<u64>,
}

impl SegmentColumns {
    fn read(segment: &SegmentReader) -> tantivy::Result<Self> {
        let fast_fields = segment.fast_fields();
        Ok(Self {
            record_id: fast_fields.u64("record_id")?,
            record_count: fast_fields.u64(RECORD_COUNT_FIELD)?,
            house_number: fast_fields.u64(HOUSE_NUMBER_FIELD)?,
            interpolation_start: fast_fields.u64(INTERPOLATION_START_FIELD)?,
            interpolation_end: fast_fields.u64(INTERPOLATION_END_FIELD)?,
            rank_postcode: fast_fields.str(RANK_POSTCODE_FIELD)?,
            area_postcode: fast_fields.str(AREA_POSTCODE_FIELD)?,
            country_code: fast_fields.str(COUNTRY_CODE_FIELD)?,
            extent: ExtentColumns {
                min_lon: fast_fields.i64(MIN_LON_FIELD)?,
                min_lat: fast_fields.i64(MIN_LAT_FIELD)?,
                max_lon: fast_fields.i64(MAX_LON_FIELD)?,
                max_lat: fast_fields.i64(MAX_LAT_FIELD)?,
            },
            name_words: fast_fields.u64(NAME_WORDS_FIELD)?,
            place_rank: fast_fields.u64(PLACE_RANK_FIELD)?,
            prominence: fast_fields.u64(PROMINENCE_FIELD)?,
        })
    }
}

#[derive(Clone)]
struct ExtentColumns {
    min_lon: Column<i64>,
    min_lat: Column<i64>,
    max_lon: Column<i64>,
    max_lat: Column<i64>,
}

impl ExtentColumns {
    fn extent(&self, doc: DocId) -> Option<[i32; 4]> {
        let bound = |column: &Column<i64>| column.first(doc).map(|value| value as i32);
        Some([
            bound(&self.min_lon)?,
            bound(&self.min_lat)?,
            bound(&self.max_lon)?,
            bound(&self.max_lat)?,
        ])
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TextSearchOptions {
    pub query: String,
    pub limit: usize,
    pub layer: Option<String>,
    pub countries: Vec<String>,
    pub focus: Option<[f64; 2]>,
    pub bbox: Option<BoundingBox>,
}

impl TextSearchOptions {
    pub(crate) fn new(query: impl Into<String>, limit: usize) -> Self {
        Self {
            query: query.into(),
            limit,
            layer: None,
            countries: Vec::new(),
            focus: None,
            bbox: None,
        }
    }

    fn retry_as(&self, query: String, layer: Layer) -> Self {
        Self {
            query,
            layer: Some(layer.as_str().to_owned()),
            limit: DEFAULT_SEARCH_LIMIT,
            ..self.clone()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BoundingBox {
    pub min_lon: f64,
    pub min_lat: f64,
    pub max_lon: f64,
    pub max_lat: f64,
}

impl BoundingBox {
    pub fn contains(&self, lon: f64, lat: f64) -> bool {
        (self.min_lon..=self.max_lon).contains(&lon) && (self.min_lat..=self.max_lat).contains(&lat)
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Filters<'a> {
    pub layer: Option<&'a str>,
    pub countries: &'a [String],
    pub bbox: Option<BoundingBox>,
}

impl<'a> Filters<'a> {
    fn new(layer: Option<&'a str>, countries: &'a [String], bbox: Option<BoundingBox>) -> Self {
        Self {
            layer,
            countries,
            bbox,
        }
    }

    fn of(options: &'a TextSearchOptions) -> Self {
        Self::new(options.layer.as_deref(), &options.countries, options.bbox)
    }

    fn named_layer(&self) -> Option<&'a str> {
        self.layer.map(str::trim).filter(|layer| !layer.is_empty())
    }

    fn admit(&self, hit: &TextSearchHit) -> bool {
        self.named_layer()
            .is_none_or(|layer| layer == hit.record.layer)
            && self.bbox.is_none_or(|bbox| {
                hit.record
                    .point
                    .is_some_and(|point| bbox.contains(point.lon, point.lat))
            })
    }
}

pub type TextAutocompleteOptions = TextSearchOptions;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct TextSearchHit {
    pub record_id: RowIndex,
    pub score: Score,
    pub record: Summary,
    #[serde(skip)]
    pub features: Features,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f32>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub fallback: bool,
    #[serde(skip)]
    pub signals: Signals,
    #[serde(skip)]
    pub named_place: bool,
    #[serde(skip)]
    pub matched: QueryMatch,
    #[serde(skip)]
    pub highlights: Vec<Highlight>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddressGeocodeOptions {
    pub countries: Vec<String>,
    pub address: String,
    pub locality: Option<String>,
    pub region: Option<String>,
    pub postcode: Option<String>,
    pub limit: usize,
    pub layer: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct AddressGeocodeHit {
    pub query: String,
    pub hit: TextSearchHit,
}

pub const DEFAULT_SEARCH_LIMIT: usize = 10;
#[cfg(not(test))]
pub const SEARCH_BUDGET: Duration = Duration::from_millis(300);
#[cfg(test)]
pub const SEARCH_BUDGET: Duration = Duration::from_secs(3_600);
pub const MAX_AUTOCOMPLETE_LIMIT: usize = 20;
const POSTCODE_RECORDS_READ: usize = 16;

const MIN_AUTOCOMPLETE_QUERY_CHARS: usize = 3;
const FAME_WINDOW: usize = 64;
const SHORT_NAME_REACH_M: f64 = 1_000_000.0;

const PLACE_SHORT_FORMS: [(&str, &str); 5] = [
    ("ft", "fort"),
    ("mt", "mount"),
    ("st", "saint"),
    ("ste", "sainte"),
    ("pt", "port"),
];
const AUTOCOMPLETE_PREFIX_MAX_EXPANSIONS: u32 = 1_024;
const TOWN_PREFIX_MAX_EXPANSIONS: u32 = 16_384;
const SAME_STREET_M: f64 = 2_000.0;
const TOWN_PREFIX_WINDOW: usize = 256;
const POSTCODE_AREA_TERMS: usize = 256;
const POSTCODE_AREA_RECORDS: usize = 64;
const POSTCODE_AREA_REACH_FLOOR_M: f64 = 500.0;
const POSTCODE_AREA_REACH_LIMIT_M: f64 = 200_000.0;
const POSTCODE_NEIGHBOURS: usize = 16;
const POSTCODE_AREA_MIN_NEIGHBOURS: usize = 3;
const POSTCODE_CONTRADICTING_REACHES: f64 = 3.0;
const POSTCODE_NEARNESS_BANDS_M: [f64; 8] = [
    1_000.0, 2_000.0, 5_000.0, 10_000.0, 20_000.0, 50_000.0, 100_000.0, 200_000.0,
];
const POSTCODE_RECORD_LIMIT: usize = 16;
const STREET_DOCUMENTS: usize = 64;
const STREET_HOUSES: usize = 512;
pub(super) const NEAR_NUMBERS: u64 = 5;
const SHORT_LAST_WORD: usize = 2;
const STREET_EXACT: usize = 8;
const MAX_RETRIES: usize = 4;
const MAX_AREAS: usize = 4;
const MAX_TOWN_TEXTS: usize = 8;
const AREA_REACH_M: f64 = 20_000.0;
const RANGE_SCORE: Score = 1e-3;
const NAME_BOOST: Score = 5.5;
const NUMBER_BOOST: Score = 2.0;
const MATCH_AGREEMENT: f64 = 0.95;
const AREA_STANDS_IN_BOOST: Score = 0.5;
const CORRECTED_BOOST: Score = 0.5;
use crate::util::text::MIN_TYPO_CHARS;
const LONG_TYPO_CHARS: usize = 7;
const TYPO_PREFIX_CHARS: usize = 1;
const MAX_TYPO_TERMS: usize = 32;
const NAMED_PLACES_WINDOW: usize = 200;
const FAME_TIER: u8 = 15;
const NEIGHBOUR_DOCUMENTS: usize = 256;
const ROAD_SETBACK_M: f64 = 200.0;
const NEAR_SETTLEMENTS: usize = 5;
const NEAR_SETTLEMENT_RADIUS_M: f64 = 15_000.0;

impl TextSearchHit {
    pub fn of_record(record_id: RowIndex, record: Summary) -> Self {
        Self {
            named_place: false,
            record_id,
            score: 0.0,
            record,
            features: Features::default(),
            confidence: None,
            fallback: false,
            signals: Signals::default(),
            matched: QueryMatch::default(),
            highlights: Vec::new(),
        }
    }
}

impl TextSearcher {
    pub fn open(pack_path: impl AsRef<Path>) -> Result<Self> {
        Self::from_pack(Arc::new(pack::Reader::open(pack_path)?))
    }

    pub fn from_pack(pack: Arc<pack::Reader>) -> Result<Self> {
        let index = open_text_index(pack.container())?;
        let schema = index.schema();
        let fields = Fields::from_schema(&schema)?;
        let reader = index.reader()?;
        let context = Arc::new(ContextPostings::open(pack.container())?);
        context.check(&reader.searcher())?;
        let spatial = spatial_index::Reader::open(pack.container(), pack.records().clone())?;
        let tagger = Arc::new(LatticeTagger::from_container(pack.container())?);
        pack.container().prefault_sections(
            "parse/",
            crate::resources::Resources::probe().available_memory_bytes,
        );
        let token_totals = token_totals(&reader.searcher(), &schema)?;
        let mut columns = HashMap::new();
        let mut blocks = near::Blocks::default();
        let mut segments = Vec::new();
        let mut parcel_statistics = ParcelStatistics::default();
        for segment in reader.searcher().segment_readers() {
            let base = segments.last().map_or(0, |(_, _, end)| *end);
            segments.push((segment.segment_id(), base, base + segment.max_doc()));
            let held = SegmentColumns::read(segment)?;
            parcel_statistics.read(segment, fields.layer, held.country_code.as_ref())?;
            let extent = &held.extent;
            blocks.add(
                segment.segment_id(),
                segment.max_doc(),
                [
                    &extent.min_lon,
                    &extent.min_lat,
                    &extent.max_lon,
                    &extent.max_lat,
                ],
            );
            columns.insert(segment.segment_id(), held);
        }
        let confidence = confidence::Model::load(&pack)?;
        let ranker = Ranker::load(&pack)?;
        let structured = StructuredIndex::open(pack.container())?.map(Arc::new);
        let prefix_lists =
            prefix_lists::PrefixLists::open(pack.container(), pack.records().record_count())?
                .map(Arc::new);
        let famed =
            famed::Famed::open(pack.container(), pack.records().record_count())?.map(Arc::new);
        Ok(Self {
            spatial,
            pack,
            reader,
            fields,
            context,
            tagger,
            columns: Arc::new(columns),
            parcel_statistics: Arc::new(parcel_statistics),
            confidence,
            ranker,
            places: false,
            budget: SEARCH_BUDGET,
            structured,
            prefix_lists,
            famed,
            segments: Arc::from(segments),
            blocks: Arc::new(blocks),
            near_words: Arc::default(),
            area_words: Arc::default(),
            token_totals: Arc::new(token_totals),
        })
    }

    pub fn places(&self) -> Self {
        Self {
            fields: self.fields.for_places(),
            confidence: None,
            ranker: None,
            structured: None,
            places: true,
            ..self.clone()
        }
    }

    #[cfg(test)]
    fn without_structured(mut self) -> Self {
        self.structured = None;
        self
    }

    pub fn with_budget(mut self, budget: Duration) -> Self {
        self.budget = budget;
        self
    }

    pub fn set_ranker(&mut self, ranker: Option<Ranker>) {
        self.ranker = ranker;
    }

    pub fn describes_street(&self, word: &str) -> bool {
        self.tagger.dictionaries().describes_street(word)
    }

    pub(crate) fn best_parse(&self, query: &str) -> Option<lattice::ParsedQuery> {
        self.tagger.parse(query).into_iter().next()
    }

    pub(crate) fn country_named(&self, name: &str) -> Option<CountryCode> {
        let key = lattice::dictionary_key(name)?;
        self.tagger
            .dictionaries()
            .get(NameField::Country, &key)?
            .country
    }

    pub fn confidence_model(&self) -> Option<&confidence::Model> {
        self.confidence.as_ref()
    }

    pub fn search(&self, options: &TextSearchOptions) -> Result<Vec<TextSearchHit>> {
        let hits = self.search_at(options, Depth::Query)?;
        let layer = options.layer.as_deref();
        if effective_limit(options.limit) == 0
            || self.places
            || layer.is_some_and(|layer| layer != Layer::Address.as_str())
        {
            return Ok(hits);
        }
        if let Some(mut reading) =
            number_reading::french_variant(&options.query, layer, hits.first())
        {
            let retry = self.retry_number(options, &mut reading)?;
            return Ok(lead_with(
                hits,
                reading.unique_confirmed(retry),
                options.limit,
            ));
        }
        let settled = !number_reading::allows_retry(layer, hits.iter());
        if !japanese_address(options, &hits) {
            if !settled && let Some(mut reading) = number_reading::address_variant(&options.query) {
                let retry = self.retry_number(options, &mut reading)?;
                return Ok(lead_with(
                    hits,
                    reading.unique_confirmed(retry),
                    options.limit,
                ));
            }
            return Ok(hits);
        }
        let filters = Filters::new(layer, &options.countries, options.bbox);
        let allowed = |hit: &TextSearchHit| {
            filters.admit(hit)
                && (layer.is_none() || hit.record.layer == Layer::Address.as_str())
                && (options.countries.is_empty()
                    || hit.features.country == CountryCode::parse("JP"))
        };
        let placed = |hit: &TextSearchHit| {
            hit.record.layer == Layer::Address.as_str()
                && ![hit.matched.locality, hit.matched.region].contains(&Some(PartMatch::Unmatched))
        };
        let numbered = hits.first().is_some_and(|hit| {
            placed(hit)
                && hit.matched.housenumber == Some(PartMatch::Matched)
                && hit.matched.unit != Some(PartMatch::Unmatched)
        });
        let mut street = None;
        let mut listed_stand_in = None;
        let mut confirmed = None;
        let mut held = false;
        let mut readings = if settled {
            Vec::new()
        } else {
            self.listing().readings_as_stored(&options.query)
        };
        let mut listings = HashSet::<(Vec<String>, String)>::new();
        let mut searched_unlisted = false;
        for reading in readings.iter_mut().take(MAX_RETRIES) {
            if reading.partial && (numbered || held) {
                break;
            }
            let listing = (reading.streets.clone(), reading.number().to_owned());
            if listings.contains(&listing) {
                continue;
            }
            if let Some(listed) = self.listing().list_street(reading, false, &filters)? {
                listings.insert(listing);
                held |= reading.holds_written(&listed.exact);
                confirmed = reading.unique_confirmed(listed.exact);
                if confirmed.is_some() {
                    break;
                }
                if listed_stand_in.is_none() {
                    listed_stand_in = listed.stand_in;
                }
                continue;
            }
            if !reading.streets.is_empty() {
                if searched_unlisted {
                    continue;
                }
                searched_unlisted = true;
            }
            let retry = self.retry_number(options, reading)?;
            held |= reading.holds_written(&retry);
            if street.is_none() {
                street = reading.on_street(&retry);
            }
            confirmed = reading.unique_confirmed(retry);
            if confirmed.is_some() {
                break;
            }
        }
        let on_street = hits
            .first()
            .is_some_and(|hit| placed(hit) && hit.matched.street == Some(PartMatch::Matched));
        let stand_in = !on_street && !numbered && !held;
        if listed_stand_in.is_some() {
            street = listed_stand_in;
        }
        let variants = number_reading::address_variants(&options.query);
        let written =
            |hit: &TextSearchHit| number_reading::written_match(&options.query, &variants, hit);
        let first = hits.first().cloned();
        let gated = street.filter(|_| stand_in);
        let mut candidates = [confirmed, gated, first.clone()]
            .into_iter()
            .flatten()
            .chain(hits.iter().skip(1).cloned())
            .collect::<Vec<_>>();
        let whole = candidates
            .iter()
            .map(written)
            .any(|key| key.on_street() && key.number == NumberMatch::Whole);
        if !number_reading::written_as_house(&options.query) {
            candidates.extend(self.listing().parcel_answer(
                &options.query,
                held || whole,
                &filters,
            )?);
        }
        candidates.retain(&allowed);
        let mut best = written_best(&options.query, &variants, candidates);
        let settled_on_street = best
            .as_ref()
            .is_some_and(|(key, _)| key.on_street() && !key.below_area());
        let area_text = match variants.iter().find(|reading| !reading.partial) {
            Some(reading) => Some(reading.area_text().to_owned()),
            None => Some(options.query.trim().to_owned())
                .filter(|query| query.chars().any(lattice::is_unspaced))
                .filter(|_| {
                    first
                        .as_ref()
                        .is_none_or(|hit| coarse(hit) || fragment(hit))
                }),
        };
        if layer.is_none()
            && !settled_on_street
            && let Some(text) = area_text
        {
            let town = self.stated_town(options, &text)?;
            let answered = town
                .as_ref()
                .or_else(|| first.as_ref().filter(|hit| coarse(hit)));
            let area = match (answered, variants.is_empty()) {
                (None, _) => None,
                (Some(_), true) => self.area_named_last(options, &text, answered)?,
                (Some(_), false) => self.named_area(options, answered)?,
            };
            let outside = |hit: &TextSearchHit| {
                town.as_ref().is_some_and(|town| {
                    town.record_id != hit.record_id
                        && (!within(hit, town) || (coarse(hit) && within(town, hit)))
                })
            };
            let leave = best
                .as_ref()
                .is_none_or(|(_, hit)| outside(hit) || fragment(hit));
            let area = area.filter(|area| match &best {
                Some((key, hit)) if key.on_street() => !within(hit, area),
                _ => true,
            });
            if let Some(stated) = area.or_else(|| town.filter(|_| leave)) {
                best = Some((WrittenMatch::AREA, stated));
            }
        }
        let chosen = best.map(|(_, hit)| hit).filter(allowed);
        Ok(lead_with(hits, chosen, options.limit))
    }

    fn named_area(
        &self,
        options: &TextSearchOptions,
        answered: Option<&TextSearchHit>,
    ) -> Result<Option<TextSearchHit>> {
        let mut tried = Vec::<String>::new();
        for reading in number_reading::address_variants(&options.query) {
            let text = reading.area_text();
            if reading.partial || tried.iter().any(|seen| seen == text) || tried.len() >= MAX_AREAS
            {
                continue;
            }
            tried.push(text.to_owned());
            let area = options.retry_as(text.to_owned(), Layer::Neighbourhood);
            let found = self
                .search_at(&area, Depth::Retry)?
                .into_iter()
                .find(|hit| {
                    !hit.fallback
                        && hit.record.layer == Layer::Neighbourhood.as_str()
                        && reading.names_last(hit)
                        && answered.is_none_or(|answered| within(hit, answered))
                });
            if let Some(mut hit) = found {
                hit.confidence = None;
                hit.matched.housenumber = Some(PartMatch::Unmatched);
                return Ok(Some(hit));
            }
        }
        Ok(None)
    }

    fn stated_town(
        &self,
        options: &TextSearchOptions,
        text: &str,
    ) -> Result<Option<TextSearchHit>> {
        for prefix in number_reading::place_texts(text)
            .into_iter()
            .take(MAX_TOWN_TEXTS)
        {
            let towns = options.retry_as(prefix.to_owned(), Layer::Locality);
            let found = self
                .search_at(&towns, Depth::Retry)?
                .into_iter()
                .find(|hit| {
                    !hit.fallback
                        && hit.record.layer == Layer::Locality.as_str()
                        && number_reading::ends_in_town(prefix, &hit.record.name)
                });
            if let Some(mut hit) = found {
                hit.matched.locality.get_or_insert(PartMatch::Matched);
                return Ok(Some(hit));
            }
        }
        Ok(None)
    }

    fn area_named_last(
        &self,
        options: &TextSearchOptions,
        text: &str,
        answered: Option<&TextSearchHit>,
    ) -> Result<Option<TextSearchHit>> {
        let area = options.retry_as(text.to_owned(), Layer::Neighbourhood);
        Ok(self
            .search_at(&area, Depth::Retry)?
            .into_iter()
            .find(|hit| {
                !hit.fallback
                    && hit.record.layer == Layer::Neighbourhood.as_str()
                    && !fragment(hit)
                    && number_reading::written_street(text, &hit.record.name)
                    && answered.is_none_or(|answered| within(hit, answered))
            }))
    }

    fn search_at(&self, options: &TextSearchOptions, depth: Depth) -> Result<Vec<TextSearchHit>> {
        self.search_at_with(options, depth, |_, _, _, _| Ok(true))
    }

    fn search_at_with(
        &self,
        options: &TextSearchOptions,
        depth: Depth,
        accept: impl FnMut(&Session, &QueryPlan, &QueryPostcode, &TextSearchHit) -> Result<bool>,
    ) -> Result<Vec<TextSearchHit>> {
        let limit = effective_limit(options.limit);
        if limit == 0 {
            return Ok(Vec::new());
        }

        let written = options.query.trim();
        if written.is_empty() {
            return Err(Error::EmptyQuery);
        }
        let cleaned = clean_query(written);
        let query_text = cleaned.as_str();

        let filters = Filters::of(options);
        let mut named =
            self.place_search()
                .places_by_name(query_text, &filters, options.focus, limit)?;
        if named.len() >= limit {
            rate(self.confidence.as_ref(), &mut named, Numbered::No);
            if !self.places {
                stated_country(&options.countries, &mut named);
            }
            return Ok(named);
        }
        let variants = self.search_variants(
            query_text,
            &[],
            &filters,
            options.focus,
            (limit + 1).max(CHOOSER_HITS),
            Parses::All,
            None,
            Some(limit),
            accept,
        )?;
        let mut hits = variants.hits;
        if depth == Depth::Query && !self.places && variants.numbered == Numbered::Yes {
            let recovered = if let Some(hit) = self.address_with_numeric_street(options, &hits)? {
                Some(hit)
            } else {
                self.address_with_abbreviated_street(options, &hits)?
            };
            if let Some(hit) = recovered {
                hits.insert(0, hit);
            } else if let Some(hit) = self.address_with_unconfirmed_neighbourhood(options, &hits)? {
                promote_neighbourhood(&mut hits, hit, &variants.countries);
            } else if options.layer.is_none() {
                self.prefer_exact_street(options, &mut hits)?;
            }
        }
        if hits.is_empty() && filters.layer.is_none() {
            hits = self.fallback(query_text, &[], &filters, options.focus, limit + 1)?;
        }
        variants.named.choose(&mut hits);
        if self.places {
            hits.sort_by_key(|hit| (hit.features.pass, hit.features.dropped_words));
        }
        if !named.is_empty() {
            let mut seen = named
                .iter()
                .map(|hit| hit.record_id)
                .collect::<HashSet<_>>();
            hits.retain(|hit| seen.insert(hit.record_id));
            hits.splice(0..0, named);
        }
        if let Some(order) = &variants.order {
            self.order_by_names(order, options, depth, &mut hits)?;
        }
        if !self.places && variants.numbered == Numbered::Yes {
            hits.retain(|hit| respects_stated_places(hit, &variants.countries));
            if hits.is_empty() && filters.layer.is_none() {
                hits = self.fallback(query_text, &[], &filters, options.focus, limit + 1)?;
            }
        }
        if hits
            .first()
            .is_some_and(|hit| hit.record.layer == Layer::Postcode.as_str())
            && let Some(index) = hits.iter().position(|hit| {
                hit.matched.housenumber == Some(PartMatch::Matched)
                    && hit.matched.street == Some(PartMatch::Matched)
                    && hit.matched.postcode == Some(PartMatch::Matched)
            })
        {
            hits[..=index].rotate_right(1);
        }
        one_per_item(&self.pack, &mut hits, limit)?;
        rate(self.confidence.as_ref(), &mut hits, variants.numbered);
        if !self.places {
            stated_country(&options.countries, &mut hits);
        }
        Ok(hits)
    }

    fn retry_number(
        &self,
        options: &TextSearchOptions,
        reading: &mut number_reading::AddressVariant,
    ) -> Result<Vec<TextSearchHit>> {
        let alternative = options.retry_as(reading.query.clone(), Layer::Address);
        self.search_at_with(
            &alternative,
            Depth::Retry,
            |session, plan, postcode, hit| {
                self.witness_number_reading(reading, session, plan, postcode, hit)?;
                Ok(true)
            },
        )
    }

    fn witness_number_reading(
        &self,
        reading: &mut number_reading::AddressVariant,
        session: &Session,
        plan: &QueryPlan,
        postcode: &QueryPostcode,
        hit: &TextSearchHit,
    ) -> Result<()> {
        if !reading.could_add_witness(hit) {
            return Ok(());
        }
        let given = (!postcode.forms.is_empty()).then_some(postcode.exact.as_str());
        let (_, localities) = self.judging().localities_stated(plan, given)?;
        let ranking = plan_ranking(plan, &QueryWords::default(), None, postcode.clone());
        let Judged { hits, .. } = self.judging().judged(
            plan,
            Attempt::Scoped,
            &ranking,
            &localities,
            &self.judging().stated_places(&plan.context),
            vec![hit.clone()],
            session,
            1,
        )?;
        if let Some(hit) = hits.first() {
            reading.add_witness(hit);
        }
        Ok(())
    }

    fn address_with_numeric_street(
        &self,
        options: &TextSearchOptions,
        hits: &[TextSearchHit],
    ) -> Result<Option<TextSearchHit>> {
        if hits.first().is_some_and(|hit| {
            hit.matched.housenumber == Some(PartMatch::Matched)
                && hit.matched.street == Some(PartMatch::Matched)
                && !places_contradicted(hit.matched)
        }) {
            return Ok(None);
        }
        let Some(key) = search_key(&options.query) else {
            return Ok(None);
        };
        let expanded = expand_address_abbreviations(&key);
        let mut words = expanded.split_whitespace().collect::<Vec<_>>();
        let Some((index, number)) =
            words
                .windows(2)
                .enumerate()
                .skip(1)
                .find_map(|(index, pair)| {
                    if !is_street_type(pair[1]) {
                        return None;
                    }
                    street_ordinal_number(pair[0]).map(|number| (index, number))
                })
        else {
            return Ok(None);
        };
        words[index] = number;
        let focus = if let Some(focus) = options.focus {
            Some(focus)
        } else if hits
            .iter()
            .any(|hit| hit.matched.postcode == Some(PartMatch::Unmatched))
        {
            self.fallback(
                &options.query,
                &[],
                &Filters::new(None, &options.countries, options.bbox),
                None,
                1,
            )?
            .into_iter()
            .find_map(|hit| {
                (hit.record.layer == Layer::Postcode.as_str()
                    && hit.matched.postcode == Some(PartMatch::Matched))
                .then_some(hit.record.point)
                .flatten()
                .map(|point| [point.lon, point.lat])
            })
        } else {
            None
        };
        let street_type = words[index + 1];
        let abbreviated = STREET_TYPE_ABBREVIATIONS
            .iter()
            .find_map(|(short, full)| (*full == street_type).then_some(*short));
        for road_type in std::iter::once(street_type).chain(abbreviated) {
            words[index + 1] = road_type;
            let retry = TextSearchOptions {
                query: words.join(" "),
                focus,
                ..options.clone()
            };
            if let Some(hit) = self
                .search_at(&retry, Depth::Retry)?
                .into_iter()
                .find(|hit| {
                    hit.matched.housenumber == Some(PartMatch::Matched)
                        && hit.matched.street == Some(PartMatch::Matched)
                        && [hit.matched.locality, hit.matched.postcode]
                            .contains(&Some(PartMatch::Matched))
                        && !places_contradicted(hit.matched)
                })
            {
                return Ok(Some(hit));
            }
        }
        Ok(None)
    }

    fn address_with_abbreviated_street(
        &self,
        options: &TextSearchOptions,
        hits: &[TextSearchHit],
    ) -> Result<Option<TextSearchHit>> {
        let Some(anchor) = hits.first().filter(|hit| {
            hit.matched.housenumber != Some(PartMatch::Matched)
                && hit.matched.locality == Some(PartMatch::Matched)
                && hit.matched.street == Some(PartMatch::Partial)
        }) else {
            return Ok(None);
        };
        let Some(point) = anchor.record.point else {
            return Ok(None);
        };
        let Some(query) = search_key(&options.query) else {
            return Ok(None);
        };
        let expanded = expand_address_abbreviations(&query);
        let words = expanded.split_whitespace().collect::<Vec<_>>();
        let Some((number, _)) = words
            .split_first()
            .filter(|(number, _)| is_numeric_token(number))
        else {
            return Ok(None);
        };
        let Some(kind) = words
            .iter()
            .enumerate()
            .skip(2)
            .find_map(|(index, word)| is_street_type(word).then_some(index))
        else {
            return Ok(None);
        };
        let end = kind
            + 1
            + usize::from(words.get(kind + 1).is_some_and(|word| {
                matches!(
                    *word,
                    "north"
                        | "south"
                        | "west"
                        | "east"
                        | "northwest"
                        | "northeast"
                        | "southwest"
                        | "southeast"
                )
            }));
        let Some(town) = words.get(end..).filter(|town| !town.is_empty()) else {
            return Ok(None);
        };
        let focus = [point.lon, point.lat];
        let complete = TextAutocompleteOptions {
            layer: Some("address".into()),
            countries: options.countries.clone(),
            focus: Some(focus),
            bbox: options.bbox.or_else(|| Some(bias_bounds(focus))),
            ..TextAutocompleteOptions::new(words[..end].join(" "), 3)
        };
        for candidate in self
            .completion()
            .autocomplete_as(&complete, Completion::AddressPrefix)?
        {
            let Some(street) = candidate.record.address.street.as_deref() else {
                continue;
            };
            let retry = TextSearchOptions {
                query: format!("{number} {street}, {}", town.join(" ")),
                ..options.clone()
            };
            if let Some(hit) = self
                .search_at(&retry, Depth::Retry)?
                .into_iter()
                .find(|hit| {
                    hit.record_id == candidate.record_id
                        && hit.matched.housenumber == Some(PartMatch::Matched)
                        && hit.matched.street == Some(PartMatch::Matched)
                        && hit.matched.locality == Some(PartMatch::Matched)
                        && !places_contradicted(hit.matched)
                })
            {
                return Ok(Some(hit));
            }
        }
        Ok(None)
    }

    fn prefer_exact_street(
        &self,
        options: &TextSearchOptions,
        hits: &mut Vec<TextSearchHit>,
    ) -> Result<()> {
        let Some(first) = hits.first().filter(|hit| {
            hit.matched.housenumber == Some(PartMatch::Matched)
                && hit.matched.street == Some(PartMatch::Partial)
                && hit.matched.locality == Some(PartMatch::Matched)
        }) else {
            return Ok(());
        };
        let Some(street) = first
            .record
            .address
            .street
            .as_deref()
            .and_then(street_search_text)
        else {
            return Ok(());
        };
        let numbered = self.judging().descriptors(street.split_whitespace());
        if numbered.directions.is_empty() {
            return Ok(());
        }
        let answers_named_street = |hit: &TextSearchHit| {
            if hit.matched.street != Some(PartMatch::Matched)
                || hit.matched.locality != Some(PartMatch::Matched)
                || places_contradicted(hit.matched)
            {
                return false;
            }
            if hit.matched.housenumber == Some(PartMatch::Matched) {
                return true;
            }
            if hit.record.layer != Layer::Street.as_str() {
                return false;
            }
            street_search_text(&hit.record.name).is_some_and(|name| {
                let exact = self.judging().descriptors(name.split_whitespace());
                exact.names == numbered.names
                    && exact.types == numbered.types
                    && exact.directions.is_empty()
            })
        };
        if let Some(index) = hits.iter().position(answers_named_street) {
            hits[..=index].rotate_right(1);
            return Ok(());
        }
        let retry = TextSearchOptions {
            limit: CHOOSER_HITS,
            ..options.clone()
        };
        if let Some(chosen) = self
            .search_at(&retry, Depth::Retry)?
            .into_iter()
            .find(answers_named_street)
        {
            hits.retain(|hit| hit.record_id != chosen.record_id);
            hits.insert(0, chosen);
        }
        Ok(())
    }

    fn address_with_unconfirmed_neighbourhood(
        &self,
        options: &TextSearchOptions,
        hits: &[TextSearchHit],
    ) -> Result<Option<TextSearchHit>> {
        let exact = |hit: &TextSearchHit| {
            hit.record.layer == Layer::Address.as_str()
                && [
                    hit.matched.housenumber,
                    hit.matched.street,
                    hit.matched.locality,
                ]
                .iter()
                .all(|part| *part == Some(PartMatch::Matched))
                && [
                    hit.matched.unit,
                    hit.matched.region,
                    hit.matched.country,
                    hit.matched.postcode,
                ]
                .iter()
                .all(|part| part.is_none_or(|part| part == PartMatch::Matched))
        };
        if hits.iter().any(exact)
            || options
                .layer
                .as_deref()
                .is_some_and(|layer| layer != "address")
        {
            return Ok(None);
        }
        let fields = options.query.split(',').map(str::trim).collect::<Vec<_>>();
        let dictionaries = self.tagger.dictionaries();
        let locality = |field: &str| {
            dictionary_key(field).is_some_and(|key| {
                dictionaries.contains(NameField::Locality, &key)
                    && !dictionaries.contains(NameField::Country, &key)
            })
        };
        let mut area_pairs = fields
            .windows(2)
            .enumerate()
            .skip(1)
            .filter(|(index, pair)| {
                locality(pair[0])
                    && locality(pair[1])
                    && fields[..*index]
                        .iter()
                        .any(|field| field.split_whitespace().any(is_numeric_token))
            });
        let Some((index, pair)) = area_pairs.next() else {
            return Ok(None);
        };
        if area_pairs.next().is_some() {
            return Ok(None);
        }
        let Some(neighbourhood) = search_key(pair[0]) else {
            return Ok(None);
        };
        let Some(municipality) = search_key(pair[1]) else {
            return Ok(None);
        };
        let retry = TextSearchOptions {
            query: fields[..index]
                .iter()
                .chain(&fields[index + 1..])
                .copied()
                .collect::<Vec<_>>()
                .join(", "),
            limit: CHOOSER_HITS,
            layer: Some(Layer::Address.as_str().to_string()),
            ..options.clone()
        };
        let hits = self.search_at(&retry, Depth::Retry)?;
        let mut exact = hits.into_iter().filter(exact);
        let Some(mut hit) = exact.next() else {
            return Ok(None);
        };
        if exact.any(|other| other.record.point != hit.record.point)
            || hit
                .record
                .address
                .locality
                .as_deref()
                .and_then(search_key)
                .as_deref()
                != Some(municipality.as_str())
        {
            return Ok(None);
        }
        let named = |name: &str| search_key(name).as_deref() == Some(neighbourhood.as_str());
        if !hit.record.address.areas.is_empty()
            && !hit.record.address.areas.iter().any(|name| named(name))
        {
            return Ok(None);
        }
        if let Some(area) = self
            .pack
            .boundary_context(hit.record_id)?
            .and_then(|context| context.admin_context.get(PlaceLayer::Neighbourhood))
            && !self
                .pack
                .records()
                .names(area)?
                .iter()
                .any(|name| named(name))
        {
            return Ok(None);
        }
        hit.matched.locality = Some(PartMatch::Partial);
        hit.features.area = Agreement::Unknown;
        Ok(Some(hit))
    }

    pub fn search_pool(
        &self,
        options: &TextSearchOptions,
    ) -> Result<(Vec<TextSearchHit>, Vec<TextSearchHit>)> {
        let limit = effective_limit(options.limit);
        let query_text = options.query.trim();
        if limit == 0 || query_text.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        let filters = Filters::of(options);
        let mut pooled = Vec::new();
        let mut hits = self
            .search_variants(
                query_text,
                &[],
                &filters,
                options.focus,
                limit + 1,
                Parses::All,
                Some(&mut pooled),
                None,
                |_, _, _, _| Ok(true),
            )?
            .hits;
        hits.truncate(limit);
        Ok((hits, pooled))
    }

    pub fn geocode_address(
        &self,
        options: &AddressGeocodeOptions,
    ) -> Result<Option<AddressGeocodeHit>> {
        self.geocode_address_scoped(options, None, None)
    }

    pub(crate) fn geocode_address_scoped(
        &self,
        options: &AddressGeocodeOptions,
        focus: Option<[f64; 2]>,
        bbox: Option<BoundingBox>,
    ) -> Result<Option<AddressGeocodeHit>> {
        let (query, hits) = self.geocode_address_candidates(options, focus, bbox, None)?;
        if number_reading::allows_retry(options.layer.as_deref(), hits.iter()) {
            for mut reading in self.listing().readings_as_stored(&options.address) {
                let alternative = AddressGeocodeOptions {
                    address: reading.query.clone(),
                    layer: Some(Layer::Address.as_str().to_owned()),
                    limit: DEFAULT_SEARCH_LIMIT,
                    ..options.clone()
                };
                let (_, retry) =
                    self.geocode_address_candidates(&alternative, focus, bbox, Some(&mut reading))?;
                if let Some(hit) = reading.unique_confirmed(retry) {
                    return Ok(Some(AddressGeocodeHit { query, hit }));
                }
            }
        }
        Ok(hits
            .into_iter()
            .next()
            .map(|hit| AddressGeocodeHit { query, hit }))
    }

    fn geocode_address_candidates(
        &self,
        options: &AddressGeocodeOptions,
        focus: Option<[f64; 2]>,
        bbox: Option<BoundingBox>,
        mut reading: Option<&mut number_reading::AddressVariant>,
    ) -> Result<(String, Vec<TextSearchHit>)> {
        let limit = effective_limit(options.limit);
        if limit == 0 {
            return Ok((options.address.clone(), Vec::new()));
        }

        let address = options.address.trim();
        if address.is_empty() {
            return Ok((options.address.clone(), Vec::new()));
        }

        let context = [
            ContextPart::of(Label::Locality, options.locality.as_deref()),
            ContextPart::of(Label::Region, options.region.as_deref()),
            ContextPart::of(Label::Postcode, options.postcode.as_deref()),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
        let areas = context
            .iter()
            .filter(|part| matches!(part.label, Label::Locality | Label::Region))
            .collect::<Vec<_>>();
        let known = self
            .queries()
            .known_area_words(areas.iter().flat_map(|part| &part.words))?;
        let postcode_text = context
            .iter()
            .find(|part| part.is_postcode())
            .map(|part| part.words.join(" "));
        let mut stated = Vec::new();
        for part in &areas {
            if let Some(area) =
                self.queries()
                    .stated_area(part, &known, postcode_text.as_deref())?
            {
                stated.push(area);
            }
        }
        let stated_localities = stated
            .iter()
            .filter(|area| area.label == Label::Locality)
            .cloned()
            .collect::<Vec<_>>();
        let places = self.judging().stated_places(&context);
        let Variants {
            query,
            mut hits,
            numbered,
            ..
        } = self.search_variants(
            address,
            &context,
            &Filters::new(options.layer.as_deref(), &options.countries, bbox),
            focus,
            limit.max(2),
            Parses::AddressLine,
            None,
            None,
            |session, plan, postcode, hit| {
                let stands_in =
                    plan.house_number.is_some() && hit.record.layer == Layer::Street.as_str();
                let in_postcode = match self.postcodes().postcode_agreement(hit, postcode)? {
                    Some(agrees) => agrees,
                    None => !stands_in || postcode.forms.is_empty(),
                };
                let unnumbered_address =
                    plan.house_number.is_none() && hit.record.layer == Layer::Address.as_str();
                let in_areas = match self.judging().region_agreement(hit, &places, session)? {
                    Some(false) => false,
                    Some(true) => self
                        .judging()
                        .area_agreement(hit, &stated_localities, postcode, session)?
                        .unwrap_or(stated_localities.is_empty()),
                    None => self
                        .judging()
                        .area_agreement(hit, &stated, postcode, session)?
                        .unwrap_or(stated.is_empty()),
                };
                let accepted =
                    hit.record.point.is_some() && !unnumbered_address && in_postcode && in_areas;
                if accepted && let Some(reading) = reading.as_deref_mut() {
                    self.witness_number_reading(reading, session, plan, postcode, hit)?;
                }
                Ok(accepted)
            },
        )?;
        if hits.is_empty() && options.layer.is_none() {
            let filters = Filters::new(None, &options.countries, bbox);
            hits = self.fallback(address, &context, &filters, focus, 2)?;
        }
        rate(self.confidence.as_ref(), &mut hits, numbered);
        stated_country(&options.countries, &mut hits);
        Ok((query, hits))
    }

    pub fn category_count(&self, categories: &[&str]) -> Result<u64> {
        let searcher = self.reader.searcher();
        let mut count = 0;
        for category in categories {
            let mut fewest = None::<u64>;
            for word in search_key(category)
                .iter()
                .flat_map(|key| key.split_whitespace())
            {
                let docs =
                    searcher.doc_freq(&Term::from_field_text(self.fields.content_text, word))?;
                fewest = Some(fewest.map_or(docs, |fewest| fewest.min(docs)));
            }
            count += fewest.unwrap_or_default();
        }
        Ok(count)
    }

    pub fn of_categories(
        &self,
        categories: &[&str],
        focus: Option<([f64; 2], f64)>,
        limit: usize,
        countries: &[String],
        bbox: Option<BoundingBox>,
    ) -> Result<Vec<TextSearchHit>> {
        let field = self.fields.content_text;
        let clauses = categories
            .iter()
            .filter_map(|category| -> Option<(Occur, Box<dyn Query>)> {
                let words = search_key(category)?
                    .split_whitespace()
                    .map(|word| exact_term(field, word))
                    .collect::<Vec<_>>();
                Some((Occur::Should, Box::new(BooleanQuery::intersection(words))))
            })
            .collect::<Vec<_>>();
        if clauses.is_empty() {
            return Ok(Vec::new());
        }
        let mut query = vec![(
            Occur::Must,
            Box::new(BooleanQuery::new(clauses)) as Box<dyn Query>,
        )];
        let filters = Filters::new(None, countries, bbox);
        query.extend(self.queries().scope_clauses(&filters));
        let ranking = Ranking {
            focus: focus.map(|(point, _)| point),
            near_first: focus.is_some(),
            ..Ranking::default()
        };
        let records = self.pack.records();
        self.documents()
            .ranked_hits(&BooleanQuery::new(query), &ranking, limit, &mut |hit| {
                Ok(hit.record.layer == Layer::Poi.as_str()
                    && filters.admit(hit)
                    && hit.record.point.is_some_and(|point| {
                        focus.is_none_or(|([lon, lat], radius_m)| {
                            haversine_m(lon, lat, point.lon, point.lat) <= radius_m
                        })
                    })
                    && records.poi_category_is(hit.record_id, |category| {
                        crate::categories::holds(categories, category)
                    })?)
            })
    }

    pub fn autocomplete(&self, options: &TextAutocompleteOptions) -> Result<Vec<TextSearchHit>> {
        let directional = self
            .completion()
            .qualified_directional_completion(options)?;
        if !directional.is_empty() {
            return Ok(directional);
        }
        let scoped = self.completion().numbered_completion_focus(options);
        let street = scoped
            .and_then(|_| search_key(&options.query))
            .map(|query| expand_address_abbreviations(&query));
        let ordinal = street.as_deref().and_then(|street| {
            let mut words = street.split_whitespace().skip(1).peekable();
            while let Some(word) = words.next() {
                if words.peek().is_some_and(|next| is_street_type(next))
                    && let Some(number) = street_ordinal_number(word)
                {
                    return Some(number);
                }
            }
            None
        });
        let same_ordinal = |hit: &TextSearchHit| {
            ordinal.is_none_or(|number| {
                hit.record
                    .address
                    .street
                    .as_deref()
                    .and_then(search_key)
                    .is_some_and(|street| {
                        street.split_whitespace().any(|word| {
                            word == number || street_ordinal_number(word) == Some(number)
                        })
                    })
            })
        };
        let matching = |hit: &TextSearchHit, point| within_bias(hit, point) && same_ordinal(hit);
        let mut far = Vec::new();
        for completion in Completion::ALL {
            if completion == Completion::AllWords
                && let Some(point) = scoped
                && matches!(options.layer.as_deref(), None | Some("address"))
            {
                let local = TextAutocompleteOptions {
                    bbox: options.bbox.or_else(|| Some(bias_bounds(point))),
                    layer: Some("address".to_string()),
                    ..options.clone()
                };
                let mut hits = self
                    .completion()
                    .autocomplete_as(&local, Completion::AddressPrefix)?;
                hits.retain(|hit| matching(hit, point));
                if !hits.is_empty() {
                    return Ok(hits);
                }
            }
            let mut hits = self.completion().autocomplete_as(options, completion)?;
            if let Some(point) = scoped {
                if options.focus.is_some() {
                    let (near, other): (Vec<_>, Vec<_>) =
                        hits.into_iter().partition(|hit| matching(hit, point));
                    if far.is_empty() {
                        far = other.into_iter().filter(same_ordinal).collect();
                    }
                    hits = near;
                } else {
                    hits.retain(|hit| matching(hit, point));
                }
            }
            if !hits.is_empty() {
                return Ok(hits);
            }
        }
        if let Some(normalized) = autocomplete_country_alias(options) {
            return self.autocomplete(&normalized);
        }
        let completed = self.complete_address(options)?;
        Ok(if completed.is_empty() { far } else { completed })
    }

    fn complete_address(&self, options: &TextAutocompleteOptions) -> Result<Vec<TextSearchHit>> {
        let hits = self.autocomplete_address(options, false)?;
        if !hits.is_empty()
            || self.places
            || !matches!(
                options.layer.as_deref(),
                None | Some("address" | "interpolation")
            )
        {
            return Ok(hits);
        }
        let Some((subject, qualifiers)) = options.query.split_once(',') else {
            return Ok(hits);
        };
        let subject = subject.trim();
        let qualifiers = qualifiers.trim();
        let Some(at) = subject.find(char::is_whitespace) else {
            return Ok(hits);
        };
        let last = subject.rfind(char::is_whitespace).unwrap_or(at);
        let digits =
            |word: &str| !word.is_empty() && word.bytes().all(|byte| byte.is_ascii_digit());
        let (number, street) = if digits(&subject[..at]) {
            (&subject[..at], subject[at..].trim())
        } else {
            (subject[last..].trim(), subject[..last].trim())
        };
        if !digits(number) || !street.chars().any(char::is_alphabetic) || qualifiers.is_empty() {
            return Ok(hits);
        }

        let query = format!("{number} {street}, {qualifiers}");
        let (readings, _) = self.tagger.parse_explained_n(&query, 1);
        let Some(reading) = readings
            .first()
            .filter(|read| read.words(Label::Unit).next().is_none())
        else {
            return Ok(hits);
        };
        let postcode =
            compact_postcode(&reading.words(Label::Postcode).collect::<Vec<_>>().join(" "));
        let region = dictionary_key(&reading.words(Label::Region).collect::<Vec<_>>().join(" "));
        let found = self.search(&TextSearchOptions {
            countries: options.countries.clone(),
            focus: options.focus,
            bbox: options.bbox,
            ..TextSearchOptions::new(query, 5)
        })?;
        let session = Session::new(self.budget);
        for mut hit in found {
            let matched = &hit.matched;
            let address = &hit.record.address;
            if hit.fallback
                || !matches!(hit.record.layer.as_str(), "address" | "interpolation")
                || options
                    .layer
                    .as_ref()
                    .is_some_and(|layer| layer != &hit.record.layer)
                || address.housenumber.as_deref() != Some(number)
                || matched.street != Some(PartMatch::Matched)
                || matched.locality != Some(PartMatch::Matched)
                || matched.country == Some(PartMatch::Unmatched)
                || postcode.as_ref().is_some_and(|asked| {
                    address
                        .postcode
                        .as_deref()
                        .and_then(compact_postcode)
                        .as_ref()
                        != Some(asked)
                })
            {
                continue;
            }
            if let Some(region) = &region {
                let chain = self.judging().regions_of(hit.record_id, &session)?;
                let written = address.region.as_deref().and_then(dictionary_key);
                let named = self.tagger.dictionaries().regions(region);
                if written.as_ref() != Some(region)
                    && !chain.iter().any(|id| {
                        if region.len() == 2 {
                            self.pack
                                .subdivision_code(*id)
                                .and_then(|iso| iso.split_once('-'))
                                .is_some_and(|(_, code)| code.eq_ignore_ascii_case(region))
                        } else {
                            named.iter().any(|named| RowIndex::from(*named) == *id)
                        }
                    })
                {
                    continue;
                }
            }
            hit.highlights = typed_highlights(&options.query, &hit.record.label);
            return Ok(vec![hit]);
        }
        Ok(hits)
    }

    fn autocomplete_address(
        &self,
        options: &TextAutocompleteOptions,
        focus_only: bool,
    ) -> Result<Vec<TextSearchHit>> {
        let layers = match options.layer.as_deref() {
            None => &[Layer::Address, Layer::Interpolation][..],
            Some("address") => &[Layer::Address],
            Some("interpolation") => &[Layer::Interpolation],
            Some(_) => return Ok(Vec::new()),
        };
        let mut words = options.query.split_whitespace();
        if self.places
            || words.clone().take(3).count() < 3
            || !words.any(|word| is_numeric_token(word.trim_matches(',')))
        {
            return Ok(Vec::new());
        }

        crate::stop::check()?;
        let query = clean_query(options.query.trim());
        let Readings { plans, .. } = readings(&self.queries(), &query, &[], Parses::Numbered)?;
        let Some(plan) = plans.first() else {
            return Ok(Vec::new());
        };
        let Some(number) = plan
            .house_number
            .as_ref()
            .filter(|number| number.plain().is_some())
        else {
            return Ok(Vec::new());
        };
        if plan.unit.is_some() || plan.subject_part.0 != Some(Label::Street) {
            return Ok(Vec::new());
        }
        let placed = self.queries().known_area_words(plan.locality_words())?;
        let nearby = if placed.is_empty() {
            if !plan.context.is_empty()
                || !plan.unplaced.is_empty()
                || !plan
                    .subject
                    .iter()
                    .any(|word| self.describes_street(&word.text))
            {
                return Ok(Vec::new());
            }
            let Some(focus) = options.focus else {
                return Ok(Vec::new());
            };
            Some(focus)
        } else if focus_only {
            return Ok(Vec::new());
        } else {
            None
        };
        let bbox = options.bbox.or_else(|| nearby.map(bias_bounds));

        let query_words = QueryWords::new(&query);
        let session = Session::new(self.budget);
        for layer in layers {
            if nearby.is_some() && *layer != Layer::Interpolation {
                continue;
            }
            crate::stop::check()?;
            let search = Search {
                placed: &placed,
                query_words: &query_words,
                filters: Filters::new(Some(layer.as_str()), &options.countries, bbox),
                focus: options.focus,
                limit: 1,
            };
            let Judged { mut hits, .. } = self.search_plan(
                plan,
                Attempt::Scoped,
                &search,
                &session,
                &mut |_, _, _, hit| {
                    Ok(
                        hit.record.address.housenumber.as_deref() == Some(number.text.as_str())
                            && nearby.is_none_or(|focus| within_bias(hit, focus)),
                    )
                },
            )?;
            hits.retain(|hit| {
                hit.matched.street == Some(PartMatch::Matched)
                    && (nearby.is_some()
                        || hit.matched.locality == Some(PartMatch::Matched)
                        || (*layer == Layer::Interpolation
                            && hit.matched.locality == Some(PartMatch::Partial)))
            });
            if !hits.is_empty() {
                rate(self.confidence.as_ref(), &mut hits, Numbered::Yes);
                for hit in &mut hits {
                    hit.highlights = typed_highlights(&query, &hit.record.label);
                }
                return Ok(hits);
            }
        }
        Ok(Vec::new())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the arguments are separate parts of one query"
    )]
    fn search_variants(
        &self,
        query_text: &str,
        context: &[ContextPart],
        filters: &Filters<'_>,
        focus: Option<[f64; 2]>,
        limit: usize,
        parses: Parses,
        pooled: Option<&mut Vec<TextSearchHit>>,
        structured_limit: Option<usize>,
        mut accept: impl FnMut(&Session, &QueryPlan, &QueryPostcode, &TextSearchHit) -> Result<bool>,
    ) -> Result<Variants> {
        let session = Session::new(self.budget);
        let Readings {
            plans,
            scores,
            pieces,
            explanation,
            text_count,
        } = readings(&self.queries(), query_text, context, parses)?;
        let Some(first_plan) = plans.first() else {
            return Err(Error::UnparsableQuery {
                query: query_text.to_string(),
            });
        };
        crate::stop::check()?;
        let unanswered = Answer {
            text: first_plan.text(),
            plan: first_plan.clone(),
            hits: Vec::new(),
        };
        let numbered = Numbered::of(first_plan);
        let named = choose::Named::of(first_plan);
        let order = match (numbered, pieces.first()) {
            (Numbered::No, Some(best)) if !self.places => {
                self.name_order(query_text, best, filters, focus)?
            }
            _ => None,
        };
        let finish = |Answer {
                          text,
                          plan,
                          mut hits,
                      }: Answer,
                      order: Option<names::NameOrder>| {
            let stated = plan
                .context
                .iter()
                .map(|part| part.label)
                .collect::<Vec<_>>();
            for hit in &mut hits {
                unjudged_unmatched(&stated, &mut hit.matched);
            }
            Variants {
                query: text,
                hits,
                numbered,
                order,
                named,
                countries: self.judging().stated_places(&plan.context).countries,
            }
        };
        let placed = self
            .queries()
            .known_area_words(first_plan.locality_words())?;
        let mut query_words = QueryWords::new(query_text);
        query_words
            .search
            .extend(context.iter().flat_map(|part| part.words.iter().cloned()));
        let search = Search {
            placed: &placed,
            query_words: &query_words,
            filters: *filters,
            focus,
            limit,
        };
        let mut readings = plans
            .into_iter()
            .zip(scores)
            .zip(pieces)
            .map(|((plan, score), pieces)| Reading {
                text: plan.text(),
                plan,
                score,
                pieces,
            })
            .collect::<Vec<_>>();
        let extra = readings.split_off(text_count.min(readings.len()));
        let parsed = readings.len();
        for index in 0..parsed {
            if let Some(plan) = trim_plan(&self.tagger, &readings[index].plan)
                && !readings.iter().any(|held| held.plan == plan)
            {
                readings.push(Reading {
                    text: plan.text(),
                    plan,
                    score: readings[index].score,
                    pieces: readings[index].pieces.clone(),
                });
            }
        }
        let mut first = None;
        let mut declined = None;
        if let Some(wanted) = structured_limit
            && let Some(structured) = &self.structured
        {
            let structured_readings = readings[..parsed]
                .iter()
                .cloned()
                .chain(extra)
                .collect::<Vec<_>>();
            let start = Instant::now();
            let cx = StructuredContext {
                structured,
                readings: &structured_readings,
                parsed: structured_readings.len(),
                search: &search,
                session: &session,
                explanation: explanation.as_ref(),
                probabilities: explanation
                    .as_ref()
                    .map(|explanation| self.tagger.place_probabilities(explanation))
                    .unwrap_or_default(),
            };
            let answer =
                self.structured_search()
                    .structured_stage(&cx, &mut accept, &mut declined)?;
            let spent = start.elapsed();
            let settles = match (&answer, &order) {
                (Some(answer), Some(order)) => self.answers_first(order, &answer.hits)?,
                _ => true,
            };
            match answer {
                Some(answer) if answer.hits.len() >= wanted && settles => {
                    return Ok(finish(answer, order));
                }
                Some(answer) => first = Some(answer),
                None => {}
            }
            session.extend(spent);
        }
        crate::stop::check()?;
        let spellings = self
            .queries()
            .spellings(readings.iter().map(|reading| &reading.plan))?;
        for reading in &mut readings {
            reading.plan = spelt(&self.queries(), &reading.plan, &spellings)?;
        }
        let mut pool = Pool::default();
        self.gather(
            &readings,
            0..parsed,
            &search,
            &session,
            &mut accept,
            &mut pool,
        )?;
        if !pool.answers() {
            self.gather(
                &readings,
                parsed..readings.len(),
                &search,
                &session,
                &mut accept,
                &mut pool,
            )?;
        }
        if let Some(explanation) = &explanation {
            self.explain(explanation, &session, &mut pool)?;
        }
        pool.weigh(&readings);
        if let Some(structured) = &self.structured {
            named::pool_named(&self.tagger, structured, &readings, &mut pool);
        }
        if let Some(pooled) = pooled {
            pooled.clear();
            for candidate in &pool.candidates {
                if !pooled
                    .iter()
                    .any(|held| held.record_id == candidate.hit.record_id)
                {
                    pooled.push(candidate.hit.clone());
                }
            }
        }
        let pooled = match self.ranker.as_ref().filter(|_| numbered == Numbered::Yes) {
            Some(ranker) => pool.ranked(ranker, &readings, limit),
            None => pool.chosen(&readings, limit),
        }
        .unwrap_or(unanswered);
        if pooled.hits.is_empty()
            && first.is_none()
            && let Some(declined) = declined
        {
            let (hits, _) = self.structured_search().structured_judged(
                &declined.plan,
                declined.hits,
                &search,
                &session,
            )?;
            return Ok(finish(Answer { hits, ..declined }, order));
        }
        Ok(finish(
            match first {
                Some(mut first) => {
                    for hit in pooled.hits {
                        push_new_record(&mut first.hits, hit);
                    }
                    first.hits.truncate(limit);
                    first
                }
                None => pooled,
            },
            order,
        ))
    }

    pub(crate) fn street_keys(&self, words: &[String]) -> Vec<String> {
        street_keys_of_context(&self.tagger, words)
    }

    pub(crate) fn structured_keys(&self, doc: DocId) -> Result<structured::Keyed> {
        let mut keyed = structured::Keyed::default();
        let Some((columns, doc)) = self.documents().doc_columns(doc) else {
            return Ok(keyed);
        };
        let Some(record_id) = columns.record_id.first(doc) else {
            return Ok(keyed);
        };
        let records = self.pack.records();
        let header_layer = records.header(record_id)?.layer;
        if header_layer == Layer::Country || records.is_parcel(record_id)? {
            return Ok(keyed);
        }
        let layer = structured_layer(header_layer);
        let first = |column: &Option<StrColumn>| -> Result<String> {
            let mut text = String::new();
            if let Some(column) = column
                && let Some(ord) = column.term_ords(doc).next()
            {
                column.ord_to_str(ord, &mut text)?;
            }
            Ok(text)
        };
        keyed.country = first(&columns.country_code)?;
        let extent = columns.extent.extent(doc);
        let record = records.record(record_id)?;
        if matches!(&record, Record::Poi(poi) if poi.source.gers().is_some()) {
            return Ok(structured::Keyed::default());
        }
        let postcode_keys = |postcode: &str, names: &mut Vec<String>| {
            let Some(key) = search_key(postcode) else {
                return;
            };
            names.push(key.split_whitespace().collect());
            if key.contains(' ') {
                names.extend(key.split_whitespace().next().map(str::to_string));
            }
        };
        if layer == 0 {
            let Some([west, south, east, north]) = extent else {
                return Ok(keyed);
            };
            keyed.cells = structured::box_cells([west, south, east, north], structured::AREA_CELLS)
                .unwrap_or_else(|| {
                    let mut corners = vec![
                        structured::cell(west, south),
                        structured::cell(east, south),
                        structured::cell(west, north),
                        structured::cell(east, north),
                    ];
                    corners.sort_unstable();
                    corners.dedup();
                    corners
                });
            match &record {
                Record::Postcode(postcode) => postcode_keys(&postcode.postcode, &mut keyed.names),
                _ => keyed
                    .names
                    .extend(record.names().into_iter().filter_map(search_key)),
            }
            keyed.areas.extend(u32::try_from(record_id).ok());
            keyed.names.sort_unstable();
            keyed.names.dedup();
            return Ok(keyed);
        }
        let (names, postcode): (Vec<&str>, Option<&str>) = match &record {
            Record::Address(address) => (
                address.address.subject().into_iter().collect(),
                address.address.postcode.as_deref(),
            ),
            Record::Poi(poi) => (
                poi.address
                    .as_ref()
                    .and_then(AddressComponents::subject)
                    .into_iter()
                    .collect(),
                poi.address
                    .as_ref()
                    .and_then(|address| address.postcode.as_deref()),
            ),
            Record::Interpolation(interpolation) => (
                interpolation
                    .address
                    .street
                    .as_deref()
                    .or(interpolation.address.place.as_deref())
                    .into_iter()
                    .collect(),
                interpolation.address.postcode.as_deref(),
            ),
            Record::Street(street) => (
                std::iter::once(&street.name)
                    .chain(&street.alt_names)
                    .map(String::as_str)
                    .collect(),
                None,
            ),
            _ => (Vec::new(), None),
        };
        for name in names {
            let mut words = expand_street_words(&Tokens::new(name).words);
            expand_final_direction(&mut words);
            let keys = self.street_keys(&words);
            keyed.second_keys += u64::from(keys.len() > 1);
            if let Some(canonical) = keys.last()
                && !keyed.canonical.contains(canonical)
            {
                keyed.canonical.push(canonical.clone());
            }
            for key in keys {
                if !keyed.streets.contains(&key) {
                    keyed.streets.push(key);
                }
            }
        }
        if keyed.streets.is_empty() {
            return Ok(keyed);
        }
        let [lon, lat] = extent.map_or([0, 0], extent_middle);
        keyed.cell = structured::cell(lon, lat);
        if (lon, lat) == (0, 0) {
            return Ok(keyed);
        }
        keyed.cells = match (header_layer, extent) {
            (Layer::Street, Some(extent)) => structured::box_cells(extent, STREET_CELLS)
                .unwrap_or_else(|| vec![structured::cell(lon, lat)]),
            _ => vec![structured::cell(lon, lat)],
        };
        let areas = self.judging().record_areas(record_id, &record)?;
        keyed.names.extend(areas.localities);
        keyed.names.extend(areas.regions);
        if let Some(postcode) = postcode {
            postcode_keys(postcode, &mut keyed.names);
        }
        keyed.names.sort_unstable();
        keyed.names.dedup();
        keyed.names.retain(|name| !name.is_empty());
        keyed.areas = areas
            .chain
            .iter()
            .filter_map(|id| u32::try_from(*id).ok())
            .collect();
        Ok(keyed)
    }

    pub(crate) fn area_names(&self) -> Vec<(String, Vec<u32>)> {
        self.tagger.dictionaries().area_lists()
    }

    fn gather(
        &self,
        readings: &[Reading],
        range: Range<usize>,
        search: &Search<'_>,
        session: &Session,
        accept: &mut impl FnMut(&Session, &QueryPlan, &QueryPostcode, &TextSearchHit) -> Result<bool>,
        pool: &mut Pool,
    ) -> Result<()> {
        let mut best = None::<Evidence>;
        for index in range {
            let reading = &readings[index];
            if best.is_some_and(|held| !held.open()) {
                break;
            }
            for attempt in Attempt::ALL {
                if !attempt.searches(&reading.plan) {
                    continue;
                }
                let variants = std::iter::successors(Some(reading.plan.clone()), |plan| {
                    plan.with_base_house_number()
                });
                for (variant, plan) in variants.enumerate() {
                    if best.is_some_and(|held| !held.beaten_by(attempt.best_pass())) {
                        break;
                    }
                    crate::stop::check()?;
                    if !session.allows_search() {
                        return Ok(());
                    }
                    let Judged {
                        mut hits,
                        mut contradicted,
                    } = self.search_plan(&plan, attempt, search, session, &mut *accept)?;
                    if variant > 0 {
                        for hit in hits.iter_mut().chain(&mut contradicted) {
                            let number = &mut hit.matched.housenumber;
                            *number = number.map(|part| part.max(PartMatch::Partial));
                        }
                    }
                    let found = hits.iter().any(|hit| hit.signals.house_level);
                    for hit in hits {
                        let confirmed = !plan.postcode_may_be_house_number()
                            || hit.features.postcode != Agreement::Unknown;
                        let evidence = Evidence {
                            edits: hit.features.edits,
                            pass: hit.features.pass,
                            confirmed,
                            score: reading.score,
                        };
                        if best.is_none_or(|held| evidence.outweighs(held)) {
                            best = Some(evidence);
                        }
                        pool.push(index, hit, confirmed, false);
                    }
                    for hit in contradicted {
                        pool.push(index, hit, false, true);
                    }
                    if found {
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    fn explain(&self, explanation: &Explanation, session: &Session, pool: &mut Pool) -> Result<()> {
        let mut explained = HashMap::<RowIndex, Option<f32>>::new();
        for candidate in &mut pool.candidates {
            crate::stop::check()?;
            let record_id = candidate.hit.record_id;
            let joint = if let Some(joint) = explained.get(&record_id) {
                *joint
            } else {
                if explained.len() >= MAX_EXPLAINED {
                    continue;
                }
                let parts = self.judging().parts(&candidate.hit, session)?;
                let joint = joint_score(&self.tagger, explanation, &parts);
                explained.insert(record_id, joint);
                joint
            };
            candidate.hit.signals.explained = joint.map(|joint| joint - explanation.best);
        }
        Ok(())
    }

    fn fallback(
        &self,
        query_text: &str,
        context: &[ContextPart],
        filters: &Filters<'_>,
        focus: Option<[f64; 2]>,
        limit: usize,
    ) -> Result<Vec<TextSearchHit>> {
        let session = Session::new(self.budget);
        let Readings {
            mut plans,
            text_count,
            ..
        } = readings(&self.queries(), query_text, context, Parses::All)?;
        plans.truncate(text_count);
        let query_words = QueryWords::new(query_text);
        let no_places = HashSet::new();
        for plan in &plans {
            let known = self.queries().known_area_words(plan.locality_words())?;
            let areas = plan.area_plans(|part| self.queries().stated_names(part, &known));
            let spellings = self
                .queries()
                .spellings(areas.iter().map(|(area, _)| area))?;
            for (area, layers) in areas {
                let area = spelt(&self.queries(), &area, &spellings)?;
                for layer in layers {
                    crate::stop::check()?;
                    if !session.allows_search() {
                        return Ok(Vec::new());
                    }
                    let search = Search {
                        placed: &no_places,
                        query_words: &query_words,
                        filters: Filters {
                            layer: Some(layer.as_str()),
                            ..*filters
                        },
                        focus,
                        limit,
                    };
                    let Judged {
                        mut hits,
                        contradicted,
                    } = self.search_plan(
                        &area,
                        Attempt::Scoped,
                        &search,
                        &session,
                        &mut |_, _, _, _| Ok(true),
                    )?;
                    hits.extend(contradicted);
                    hits.truncate(limit);
                    if !hits.is_empty() {
                        for hit in &mut hits {
                            hit.fallback = true;
                            for part in plan.stated_parts() {
                                if let Some(slot) = part_of(&mut hit.matched, part) {
                                    slot.get_or_insert(PartMatch::Unmatched);
                                }
                            }
                        }
                        return Ok(hits);
                    }
                }
            }
        }
        Ok(Vec::new())
    }

    fn search_plan(
        &self,
        plan: &QueryPlan,
        attempt: Attempt,
        search: &Search<'_>,
        session: &Session,
        accept: &mut impl FnMut(&Session, &QueryPlan, &QueryPostcode, &TextSearchHit) -> Result<bool>,
    ) -> Result<Judged> {
        let Search {
            placed,
            query_words,
            ref filters,
            focus,
            limit,
        } = *search;
        let pass = attempt.pass();
        let ranking = plan_ranking(
            plan,
            query_words,
            focus,
            self.postcodes().query_postcode(plan)?,
        );
        let postcode =
            (!ranking.postcode.forms.is_empty()).then_some(ranking.postcode.exact.as_str());
        let (known, localities_stated) = self.judging().localities_stated(plan, postcode)?;
        let areas = AreaWords {
            known,
            postcodes: self.postcodes().postcode_weights(&plan.area_terms())?,
            stand_ins: self.queries().stand_in_weights(plan)?,
        };
        let stated = if pass.requires_locality() {
            Vec::new()
        } else {
            localities_stated.iter().flatten().cloned().collect()
        };
        let checks = self.judging().plan_checks(plan, placed, stated)?;
        let filters = checks.filters(filters);
        let checked = |hit: &TextSearchHit| {
            self.judging()
                .kept(&checks, &filters, hit, &ranking.postcode, session)
        };
        let query = self.queries().build_query(plan, pass, &filters, &areas)?;
        let mut range_seeds = Vec::new();
        let can_estimate = attempt == Attempt::Scoped
            && plan.house_number.is_some()
            && plan.unit.is_none()
            && !self.pack.tiger_ranges.is_empty();
        let mut candidates = self
            .documents()
            .ranked_hits(&query, &ranking, limit, &mut |hit| {
                if !checked(hit)? {
                    return Ok(false);
                }
                if accept(session, plan, &ranking.postcode, hit)? {
                    return Ok(true);
                }
                if can_estimate
                    && hit.record.layer == Layer::Street.as_str()
                    && range_seeds.len() < limit
                {
                    range_seeds.push(hit.clone());
                }
                Ok(false)
            })?;
        let mut keep = |hit: &TextSearchHit| -> Result<bool> {
            Ok(checked(hit)? && accept(session, plan, &ranking.postcode, hit)?)
        };
        let estimated = attempt == Attempt::Scoped
            && plan.house_number.is_some()
            && !candidates.iter().any(|hit| hit.signals.house_level)
            && filters
                .named_layer()
                .is_none_or(|layer| layer == Layer::Address.as_str());
        if estimated {
            let neighbouring = self
                .place_between_neighbours(plan, pass, &ranking, &areas, &filters)?
                .map_or(Ok(None), |hit| {
                    keep(&hit).map(|allowed| allowed.then_some(hit))
                })?;
            if let Some(hit) = neighbouring {
                candidates.insert(0, hit);
            } else if !self.pack.tiger_ranges.is_empty() && plan.unit.is_none() {
                let mut unique = None;
                for street in candidates.iter().chain(&range_seeds) {
                    if let Some(hit) = self
                        .documents()
                        .estimator()
                        .tiger_estimate(street, &ranking)?
                        && keep(&hit)?
                    {
                        if unique.is_some() {
                            unique = None;
                            break;
                        }
                        unique = Some(hit);
                    }
                }
                if let Some(hit) = unique {
                    candidates.insert(0, hit);
                }
            }
        }
        self.judging().judged(
            plan,
            attempt,
            &ranking,
            &localities_stated,
            &checks.places,
            candidates,
            session,
            limit,
        )
    }
}

fn quantized_bounds(bbox: BoundingBox) -> [i64; 4] {
    let degrees = |value: f64| i64::from(quantize(value).unwrap_or(0));
    [
        degrees(bbox.min_lon),
        degrees(bbox.min_lat),
        degrees(bbox.max_lon),
        degrees(bbox.max_lat),
    ]
}

const BIAS_BANDS: usize = 6;
const NEAR_MARGIN_DEGREES: f64 = 0.001;
pub(crate) const BIAS_RADIUS_M: f64 = FOCUS_BANDS_M[BIAS_BANDS - 1];

fn bias_bounds([lon, lat]: [f64; 2]) -> BoundingBox {
    const METRES_PER_DEGREE: f64 = 110_000.0;
    let lat_span = BIAS_RADIUS_M / METRES_PER_DEGREE;
    let min_lat = (lat - lat_span).max(-90.0);
    let max_lat = (lat + lat_span).min(90.0);
    let cos = min_lat.abs().max(max_lat.abs()).to_radians().cos();
    let lon_span = lat_span / cos;
    let (min_lon, max_lon) = if lon - lon_span >= -180.0 && lon + lon_span <= 180.0 {
        (lon - lon_span, lon + lon_span)
    } else {
        (-180.0, 180.0)
    };
    BoundingBox {
        min_lon,
        min_lat,
        max_lon,
        max_lat,
    }
}

fn within_bias(hit: &TextSearchHit, [lon, lat]: [f64; 2]) -> bool {
    hit.record
        .point
        .is_some_and(|point| haversine_m(lon, lat, point.lon, point.lat) <= BIAS_RADIUS_M)
}

fn known_abroad(prominence: u64) -> bool {
    prominence >> 8 > 0 || (prominence & 0x80 != 0 && prominence & 0x7f > 0)
}

fn memo<T: ?Sized>(
    cache: &RefCell<HashMap<RowIndex, Rc<T>>>,
    record_id: RowIndex,
    read: impl FnOnce() -> Result<Rc<T>>,
) -> Result<Rc<T>> {
    if let Some(held) = cache.borrow().get(&record_id) {
        return Ok(Rc::clone(held));
    }
    let value = read()?;
    cache.borrow_mut().insert(record_id, Rc::clone(&value));
    Ok(value)
}

fn places_contradicted(matched: QueryMatch) -> bool {
    [
        matched.locality,
        matched.region,
        matched.postcode,
        matched.country,
    ]
    .contains(&Some(PartMatch::Unmatched))
}

fn exact_term(field: Field, text: &str) -> Box<dyn Query> {
    Box::new(TermQuery::new(
        Term::from_field_text(field, text),
        IndexRecordOption::Basic,
    ))
}

fn keep_fewest_edits(terms: &mut Vec<String>, dfa: &DFA) {
    let edits = |term: &String| match dfa.eval(term) {
        Distance::Exact(edits) | Distance::AtLeast(edits) => edits,
    };
    if let Some(fewest) = terms.iter().map(edits).min() {
        terms.retain(|term| edits(term) == fewest);
    }
}

fn whole_phrase(terms: Vec<Term>) -> Box<dyn Query> {
    match <[Term; 1]>::try_from(terms) {
        Ok([term]) => Box::new(TermQuery::new(term, IndexRecordOption::WithFreqs)),
        Err(terms) => Box::new(PhraseQuery::new(terms)),
    }
}

fn push_new_record(hits: &mut Vec<TextSearchHit>, hit: TextSearchHit) {
    if !hits.iter().any(|held| held.record_id == hit.record_id) {
        hits.push(hit);
    }
}

fn street_or_place(record: &Summary) -> Option<&str> {
    if record.layer == Layer::Street.as_str() {
        Some(record.name.as_str())
    } else {
        record
            .address
            .street
            .as_deref()
            .or(record.address.place.as_deref())
    }
}

fn unit_rank(record: &Summary, ranking: &Ranking) -> u8 {
    let as_written = ranking.flat_text.is_some()
        && record.address.housenumber.as_deref().and_then(search_key) == ranking.flat_text;
    let stated = record.address.unit.as_deref().and_then(search_key);
    match (ranking.unit.as_deref(), stated.as_deref()) {
        _ if as_written => 0,
        (Some(sought), Some(stated)) if names_unit(stated, sought) => 0,
        (_, None) => 1,
        (_, Some(_)) => 2,
    }
}

fn names_unit(stated: &str, sought: &str) -> bool {
    stated == sought
        || stated
            .split_once(' ')
            .is_some_and(|(designator, unit)| designates_unit(designator) && unit == sought)
}

fn unit_match(record: &Summary, ranking: &Ranking) -> Option<PartMatch> {
    let sought = ranking.unit.as_deref()?;
    let key = |value: &Option<String>| value.as_deref().and_then(search_key);
    let states = key(&record.address.unit).is_some_and(|stated| names_unit(&stated, sought))
        || (ranking.flat_text.is_some() && key(&record.address.housenumber) == ranking.flat_text);
    Some(if states {
        PartMatch::Matched
    } else {
        PartMatch::Unmatched
    })
}

fn states_number(record: &Summary, ranking: &Ranking) -> bool {
    record
        .address
        .housenumber
        .as_deref()
        .and_then(search_key)
        .is_some_and(|stated| ranking.states_number(&stated))
}

fn number_match(record: &Summary, number: &HouseNumber, ranking: &Ranking) -> PartMatch {
    let estimated = record
        .point
        .is_some_and(|point| point.precision == PointPrecision::Estimated);
    if states_number(record, ranking) {
        return if estimated {
            PartMatch::Partial
        } else {
            PartMatch::Matched
        };
    }
    let base = record
        .address
        .housenumber
        .as_deref()
        .and_then(search_key)
        .and_then(|stated| base_house_number(&stated));
    if base == Some(number.base) {
        PartMatch::Partial
    } else {
        PartMatch::Unmatched
    }
}

fn subject_match(
    part: Label,
    plan: &QueryPlan,
    record: &Summary,
    dictionaries: &Dictionaries,
) -> Option<PartMatch> {
    let named = if part != Label::Street {
        area_layers(part)
            .iter()
            .any(|layer| layer.as_str() == record.layer)
            .then_some(record.name.as_str())?
    } else if record.layer == Layer::Street.as_str() {
        record.name.as_str()
    } else {
        record.address.street.as_deref().unwrap_or_default()
    };
    let key = search_key(named).unwrap_or_default();
    let label = key.split_whitespace().collect::<Vec<_>>();
    let mut covered = vec![false; label.len()];
    let (mut written, mut near) = (0, 0);
    for word in &plan.subject {
        let forms = lattice::forms_both_ways(&word.text);
        let as_written = |label: &str| label == word.text || forms.iter().any(|form| form == label);
        let close = |label: &str| {
            word.corrected.as_deref() == Some(label) || typo_distance(&word.text, label).is_some()
        };
        if let Some(at) = label.iter().position(|label| as_written(label)) {
            written += 1;
            covered[at] = true;
        } else if let Some(at) = label.iter().position(|label| close(label)) {
            near += 1;
            covered[at] = true;
        }
    }
    let whole = label.iter().zip(&covered).all(|(word, covered)| {
        *covered
            || (part == Label::Street
                && dictionaries.is_street_type(word)
                && !dictionaries.is_direction(word))
    });
    let as_written = !plan.subject_part.1.0;
    Some(match (written, near) {
        (0, 0) => PartMatch::Unmatched,
        (written, _) if written == plan.subject.len() && whole && as_written => PartMatch::Matched,
        _ => PartMatch::Partial,
    })
}

fn contradicts_country(
    matched: Option<PartMatch>,
    stated: &[CountryCode],
    actual: Option<CountryCode>,
) -> bool {
    matched == Some(PartMatch::Unmatched)
        && !stated.is_empty()
        && actual.is_some_and(|country| !stated.contains(&country))
}

fn respects_stated_places(hit: &TextSearchHit, countries: &[CountryCode]) -> bool {
    let parts = &hit.matched;
    let unplaced =
        parts.region == Some(PartMatch::Unmatched) && parts.postcode == Some(PartMatch::Unmatched);
    !(unplaced || contradicts_country(parts.country, countries, hit.features.country))
}

fn stated_country(countries: &[String], hits: &mut [TextSearchHit]) {
    if countries.is_empty() {
        return;
    }
    for hit in hits {
        hit.matched.country.get_or_insert(PartMatch::Matched);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Numbered {
    Yes,
    No,
}

impl Numbered {
    fn of(plan: &QueryPlan) -> Self {
        if plan.house_number.is_some() {
            Self::Yes
        } else {
            Self::No
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Depth {
    Query,
    Bare,
    Retry,
}

struct Variants {
    query: String,
    hits: Vec<TextSearchHit>,
    numbered: Numbered,
    order: Option<names::NameOrder>,
    named: choose::Named,
    countries: Vec<CountryCode>,
}

#[derive(Debug, Clone, Copy)]
struct ByName {
    exact: bool,
    known: bool,
    grouped: u64,
}

fn named_part(layer: &str) -> Option<Label> {
    if layer == Layer::Street.as_str() {
        return Some(Label::Street);
    }
    [
        Label::Locality,
        Label::Region,
        Label::Postcode,
        Label::Country,
    ]
    .into_iter()
    .find(|label| {
        area_layers(*label)
            .iter()
            .any(|area| area.as_str() == layer)
    })
}

fn area_layers(label: Label) -> &'static [Layer] {
    match label {
        Label::Postcode => &[Layer::Postcode],
        Label::Locality => &[
            Layer::Locality,
            Layer::Neighbourhood,
            Layer::District,
            Layer::Place,
        ],
        Label::Region => &[Layer::Region, Layer::District],
        Label::Country => &[Layer::Country],
        Label::HouseNumber | Label::Unit | Label::Street | Label::Other => &[],
    }
}

fn unjudged_unmatched(stated: &[Label], matched: &mut QueryMatch) {
    if matched.is_empty() {
        return;
    }
    for label in stated {
        if let Some(slot) = part_of(matched, *label) {
            slot.get_or_insert(PartMatch::Unmatched);
        }
    }
}

fn part_of(matched: &mut QueryMatch, label: Label) -> Option<&mut Option<PartMatch>> {
    match label {
        Label::HouseNumber => Some(&mut matched.housenumber),
        Label::Unit => Some(&mut matched.unit),
        Label::Street => Some(&mut matched.street),
        Label::Locality => Some(&mut matched.locality),
        Label::Region => Some(&mut matched.region),
        Label::Postcode => Some(&mut matched.postcode),
        Label::Country => Some(&mut matched.country),
        Label::Other => None,
    }
}

fn label_words(record: &Summary) -> Vec<String> {
    search_key(&record.label)
        .iter()
        .flat_map(|label| label.split_whitespace())
        .map(str::to_string)
        .collect()
}

fn count<T>(items: impl Iterator<Item = T>) -> u8 {
    items.count().min(usize::from(u8::MAX)) as u8
}

struct Listed {
    exact: Vec<TextSearchHit>,
    stand_in: Option<TextSearchHit>,
}

fn fragment(hit: &TextSearchHit) -> bool {
    hit.record.name.chars().count() < 2
}

fn japanese_address(options: &TextSearchOptions, hits: &[TextSearchHit]) -> bool {
    if !options
        .query
        .chars()
        .any(|c| matches!(c, '\u{3041}'..='\u{30ff}' | '\u{3400}'..='\u{9fff}'))
    {
        return false;
    }
    let japan = |country: &str| {
        country.eq_ignore_ascii_case("JP")
            || country.eq_ignore_ascii_case("JPN")
            || country.eq_ignore_ascii_case("Japan")
    };
    if !options.countries.is_empty() {
        return options.countries.iter().any(|country| japan(country));
    }
    let code = CountryCode::parse("JP");
    hits.iter().any(|hit| hit.features.country == code)
        || options
            .query
            .chars()
            .any(|c| matches!(c, '\u{3041}'..='\u{30ff}'))
        || ["丁目", "番地", "大字", "地番", "東京都", "県", "ヶ"]
            .iter()
            .any(|marker| options.query.contains(marker))
}

fn written_best(
    query: &str,
    variants: &[number_reading::AddressVariant],
    candidates: Vec<TextSearchHit>,
) -> Option<(WrittenMatch, TextSearchHit)> {
    let mut best = None::<(WrittenMatch, TextSearchHit)>;
    for hit in candidates {
        let key = number_reading::written_match(query, variants, &hit);
        if best.as_ref().is_none_or(|(held, _)| key > *held) {
            best = Some((key, hit));
        }
    }
    best
}

fn lead_with(
    mut hits: Vec<TextSearchHit>,
    chosen: Option<TextSearchHit>,
    limit: usize,
) -> Vec<TextSearchHit> {
    let Some(hit) = chosen else {
        return hits;
    };
    hits.retain(|existing| existing.record_id != hit.record_id);
    hits.insert(0, hit);
    hits.truncate(effective_limit(limit));
    hits
}

fn promote_neighbourhood(
    hits: &mut Vec<TextSearchHit>,
    recovered: TextSearchHit,
    countries: &[CountryCode],
) {
    if let Some(index) = hits.iter().position(|held| {
        held.record_id == recovered.record_id
            && held.record.id == recovered.record.id
            && held.record.layer == recovered.record.layer
    }) {
        hits[..=index].rotate_right(1);
        if !respects_stated_places(&hits[0], countries) {
            hits[0] = recovered;
        }
    } else {
        hits.insert(0, recovered);
    }
}

fn coarse(hit: &TextSearchHit) -> bool {
    ![
        Layer::Address,
        Layer::Street,
        Layer::Neighbourhood,
        Layer::Poi,
        Layer::Interpolation,
    ]
    .iter()
    .any(|layer| hit.record.layer == layer.as_str())
}

fn within(inner: &TextSearchHit, outer: &TextSearchHit) -> bool {
    let Some(point) = inner.record.point else {
        return false;
    };
    match (outer.record.bbox, outer.record.point) {
        (Some([west, south, east, north]), _) => {
            (west..=east).contains(&point.lon) && (south..=north).contains(&point.lat)
        }
        (None, Some(at)) => {
            crate::util::geo::haversine_m(point.lon, point.lat, at.lon, at.lat) <= AREA_REACH_M
        }
        (None, None) => true,
    }
}

fn agreement(agrees: Option<bool>) -> Agreement {
    match agrees {
        Some(true) => Agreement::Agrees,
        Some(false) => Agreement::Contradicts,
        None => Agreement::Unknown,
    }
}

#[derive(Clone, Copy)]
enum Typed {
    Whole,
    Prefix,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Completion {
    InOrder,
    AllWords,
    AddressPrefix,
    Typos,
}

impl Completion {
    const ALL: [Self; 3] = [Self::InOrder, Self::AllWords, Self::Typos];
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Pass {
    #[default]
    Strict,
    Street,
    Lenient,
}

impl Pass {
    fn requires_locality(self) -> bool {
        self != Self::Lenient
    }

    fn street_stands_in(self) -> bool {
        self != Self::Strict
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Attempt {
    Scoped,
    Open,
}

impl Attempt {
    const ALL: [Self; 2] = [Self::Scoped, Self::Open];

    fn pass(self) -> Pass {
        match self {
            Self::Scoped => Pass::Street,
            Self::Open => Pass::Lenient,
        }
    }

    fn best_pass(self) -> Pass {
        match self {
            Self::Scoped => Pass::Strict,
            Self::Open => Pass::Lenient,
        }
    }

    fn searches(self, plan: &QueryPlan) -> bool {
        match self {
            Self::Scoped => true,
            Self::Open => plan.context.iter().any(|part| !part.is_postcode()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Evidence {
    edits: u8,
    pass: Pass,
    confirmed: bool,
    score: f32,
}

impl Evidence {
    fn key(self) -> (u8, Pass, bool) {
        (self.edits, self.pass, !self.confirmed)
    }

    fn outweighs(self, other: Self) -> bool {
        self.key() < other.key() || (self.key() == other.key() && self.score > other.score)
    }

    fn open(self) -> bool {
        self.edits > 0 || self.pass == Pass::Lenient || !self.confirmed
    }

    fn beaten_by(self, pass: Pass) -> bool {
        self.edits > 0 || pass < self.pass || (pass == self.pass && !self.confirmed)
    }
}

#[derive(Debug, Clone)]
struct Reading {
    text: String,
    plan: QueryPlan,
    score: f32,
    pieces: Vec<Tagged>,
}

fn filter_by<T>(items: Vec<T>, keep: impl Fn(usize) -> bool) -> Vec<T> {
    items
        .into_iter()
        .enumerate()
        .filter(|(index, _)| keep(*index))
        .map(|(_, item)| item)
        .collect()
}

const MAX_SEARCHES: usize = 16;

#[cfg(test)]
thread_local! {
    static LAST_STRUCTURED: Cell<bool> = const { Cell::new(false) };
}

const STRUCTURED_CANDIDATES: usize = 4_000;

fn segment_docs(docs: &[DocId], base: DocId, end: DocId) -> Vec<DocId> {
    let from = docs.partition_point(|doc| *doc < base);
    let to = docs.partition_point(|doc| *doc < end);
    docs[from..to].iter().map(|doc| doc - base).collect()
}

const PLACE_FLOOR: f32 = 0.1;
const AREA_ANSWERS: usize = 8;
const STRUCTURED_READINGS: usize = 5;
const STRUCTURED_SPOTS: usize = 8;
const CHOOSER_HITS: usize = 10;
const SPOT_POINTS: usize = 256;
const STREET_DISK_M: f64 = 100.0;
const STRUCTURED_W: f32 = 8.00;
const STRUCTURED_MIN_FORM: u8 = 4;
const STRUCTURED_DELTA: f32 = -0.02;
const FEATURES: usize = 19;
const MARGIN_CAP: f32 = 30.0;
const P_STRUCTURED: [f32; FEATURES + 1] = [
    -1.09688,
    1.46787,
    0.667334,
    -0.0810829,
    0.370718,
    0.256462,
    -0.274775,
    -3.07266,
    -3.1685,
    -6.63367,
    0.00502387,
    -1.11694,
    -0.103215,
    0.0490169,
    0.0940121,
    -1.193,
    0.0575686,
    -0.0909365,
    -0.110694,
    -0.000170834,
];
const P_TEXT: [f32; FEATURES + 1] = [
    -0.171209, 0.889543, 0.330719, -0.515181, 0.00348658, -0.398113, -0.715066, -1.04156, -1.86512,
    -1.13006, -0.412767, -1.01375, -0.260571, 0.0460241, 0.0421718, -0.324983, -0.0255055,
    -0.0191589, -0.0539111, 0.0151013,
];
const EXTENT_READ: usize = 4_000;
const MATCH_CELLS: usize = 1_024;
const MATCHED_STREETS: usize = 16;
const SPOT_M: f64 = 200.0;
const FUZZY_PLACE_CHARS: usize = 4;
const STREET_CELLS: usize = 64;

struct StructuredContext<'a, 'b> {
    structured: &'a StructuredIndex,
    readings: &'a [Reading],
    parsed: usize,
    search: &'a Search<'b>,
    session: &'a Session,
    explanation: Option<&'a Explanation>,
    probabilities: Vec<f32>,
}

struct Answer {
    text: String,
    plan: QueryPlan,
    hits: Vec<TextSearchHit>,
}

impl Answer {
    fn of(reading: &Reading, hits: Vec<TextSearchHit>) -> Self {
        Self {
            text: reading.text.clone(),
            plan: reading.plan.clone(),
            hits,
        }
    }
}

struct StructuredFound {
    hit: TextSearchHit,
    point: [f64; 2],
    support: usize,
    form: u8,
    reading: usize,
    entry: &'static str,
    lever: u8,
}

struct Keyed {
    order: (usize, u8, bool, u8),
    doc: DocId,
    base: bool,
    address: bool,
    point: [f64; 2],
}

struct Spot {
    head: Keyed,
    docs: Vec<DocId>,
    tied: Vec<DocId>,
    points: Vec<[f64; 2]>,
}

struct Scored {
    unit_matches: bool,
    gap: f32,
    score: f32,
    found: StructuredFound,
}

struct StructuredExplained {
    scored: Vec<Scored>,
    second: f32,
    spots: usize,
}

fn structured_layer(layer: Layer) -> u8 {
    match layer {
        Layer::Address => structured::LAYER_ADDRESS,
        Layer::Interpolation => structured::LAYER_INTERPOLATION,
        Layer::Street => structured::LAYER_STREET,
        Layer::Poi => structured::LAYER_POI,
        Layer::Country
        | Layer::Region
        | Layer::District
        | Layer::Locality
        | Layer::Neighbourhood
        | Layer::Place
        | Layer::Postcode => 0,
    }
}

fn extent_middle([west, south, east, north]: [i32; 4]) -> [i32; 2] {
    [
        ((i64::from(west) + i64::from(east)) / 2) as i32,
        ((i64::from(south) + i64::from(north)) / 2) as i32,
    ]
}

const FORM_EXACT: u8 = 8;
const FORM_RANGE_START: u8 = 7;
const FORM_RANGE: u8 = 6;
const FORM_INTERPOLATION: u8 = 5;
const FORM_NEIGHBOUR: u8 = 4;
const FORM_STREET: u8 = 3;
const FORM_POSTCODE: u8 = 2;
const FORM_TOWN: u8 = 1;
const FORM_REGION: u8 = 0;

const LEVER_A: u8 = 1;
const LEVER_C: u8 = 4;
const LEVER_D: u8 = 8;
const LEVER_F: u8 = 16;
const LEVER_G: u8 = 32;
const LEVER_T: u8 = 64;

#[expect(
    clippy::too_many_arguments,
    reason = "each argument is one input feature of the model"
)]
fn structured_features(
    form: u8,
    lever: u8,
    gap: f32,
    margin: f32,
    support: usize,
    reading: usize,
    spots: usize,
    candidates: usize,
) -> [f32; FEATURES] {
    let flag = |on: bool| f32::from(u8::from(on));
    [
        flag(form == FORM_EXACT),
        flag(form == FORM_RANGE_START),
        flag(form == FORM_RANGE),
        flag(form == FORM_INTERPOLATION),
        flag(form == FORM_NEIGHBOUR),
        flag(form == FORM_STREET),
        flag(form == FORM_POSTCODE),
        flag(form == FORM_TOWN),
        flag(form == FORM_REGION),
        flag(lever & LEVER_A != 0),
        flag(lever & LEVER_C != 0),
        flag(lever & LEVER_D != 0),
        gap.clamp(-50.0, 10.0),
        margin.min(MARGIN_CAP),
        flag(margin.is_infinite()),
        (support as f32 / 1000.0).min(8.0),
        spots.min(8) as f32,
        reading as f32,
        (1.0 + candidates as f32).ln(),
    ]
}

fn logistic(weights: &[f32; FEATURES + 1], features: &[f32; FEATURES]) -> f32 {
    let z = weights[0]
        + weights[1..]
            .iter()
            .zip(features)
            .map(|(weight, feature)| weight * feature)
            .sum::<f32>();
    1.0 / (1.0 + (-z).exp())
}

fn street_at(record: &mut Summary, [lon, lat]: [f64; 2]) {
    record.point = Some(Point {
        lon,
        lat,
        precision: PointPrecision::Estimated,
    });
}

fn held_to_places(plan: &QueryPlan, lower: &mut Vec<Neighbour>, higher: &mut Vec<Neighbour>) {
    let named = choose::Named::of(plan);
    for side in [lower, higher] {
        side.retain(|neighbour| {
            named.holds(
                neighbour.address.postcode.as_deref(),
                neighbour.address.locality.as_deref(),
            )
        });
    }
}

fn postcode_letters(postcode: &str) -> String {
    postcode
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|character| character.to_ascii_uppercase())
        .collect()
}

fn densest(points: &[[f64; 2]]) -> Option<[f64; 2]> {
    let near = |at: &[f64; 2]| {
        points
            .iter()
            .filter(|other| haversine_m(at[0], at[1], other[0], other[1]) <= STREET_DISK_M)
            .collect::<Vec<_>>()
    };
    let centre = points.iter().max_by_key(|at| near(at).len())?;
    let near = near(centre);
    let count = near.len() as f64;
    Some([
        near.iter().map(|point| point[0]).sum::<f64>() / count,
        near.iter().map(|point| point[1]).sum::<f64>() / count,
    ])
}

fn street_words_match(
    query: &[&str],
    name: &str,
    describes_street: impl Fn(&str) -> bool,
) -> Option<usize> {
    let words = name.split_whitespace().collect::<Vec<_>>();
    let mut used = vec![false; words.len()];
    let mut letters = 0;
    for word in query {
        if describes_street(word) {
            continue;
        }
        let chars = word.chars().count();
        let digit = word.chars().any(|character| character.is_ascii_digit());
        let names = |other: &str| {
            other == *word
                || (chars >= 4 && typo_distance(word, other).is_some())
                || ((2..=4).contains(&chars) && !digit && abbreviates(word, other))
        };
        match (0..words.len()).find(|&at| !used[at] && names(words[at])) {
            Some(at) => {
                used[at] = true;
                letters += chars;
            }
            None if chars <= 3 && !digit => {}
            None => return None,
        }
    }
    (letters >= 4).then_some(letters)
}

fn street_named_in(
    query: &[&str],
    name: &str,
    describes_street: impl Fn(&str) -> bool,
    places: &[String],
) -> Option<usize> {
    let mut used = vec![false; query.len()];
    let mut letters = 0;
    let mut own = false;
    for word in name.split_whitespace() {
        if describes_street(word) {
            continue;
        }
        let chars = word.chars().count();
        let names = |written: &str| {
            written == word
                || (chars >= 4 && typo_distance(written, word).is_some())
                || ((2..=4).contains(&written.chars().count()) && abbreviates(written, word))
        };
        match (0..query.len()).find(|&at| !used[at] && names(query[at])) {
            Some(at) => {
                used[at] = true;
                letters += chars;
                own |= !places.iter().any(|place| place.starts_with(word));
            }
            None if chars <= 3 => {}
            None => return None,
        }
    }
    let first = (0..query.len()).find(|&at| !describes_street(query[at]));
    (own && letters >= 4 && first.is_some_and(|at| used[at])).then_some(letters)
}

fn context_words(plan: &QueryPlan) -> Vec<String> {
    plan.context
        .iter()
        .flat_map(|part| part.words.iter().cloned())
        .collect()
}

fn street_ordinal_number(word: &str) -> Option<&str> {
    ["st", "nd", "rd", "th"].into_iter().find_map(|suffix| {
        let number = word.strip_suffix(suffix)?;
        (!number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())).then_some(number)
    })
}

fn area_initials(key: &str) -> bool {
    (2..=4).contains(&key.len()) && key.bytes().all(|byte| byte.is_ascii_alphabetic())
}

fn types_word(typed: &str, word: &str, last: bool) -> bool {
    typed == word
        || (last && word.starts_with(typed))
        || stands_for(typed, &lattice::forms_both_ways(typed), word)
}

fn stands_for(typed: &str, forms: &[String], word: &str) -> bool {
    (contraction(typed) && abbreviates(typed, word)) || forms.iter().any(|form| form == word)
}

fn contraction(typed: &str) -> bool {
    (2..=4).contains(&typed.chars().count())
        && !typed
            .chars()
            .skip(1)
            .any(|character| character.is_ascii_digit() || "aeiou".contains(character))
}

fn unlisted_contraction(typed: &str) -> bool {
    contraction(typed) && lattice::forms_both_ways(typed).is_empty()
}

fn abbreviates(short: &str, long: &str) -> bool {
    if long.chars().count() <= short.chars().count() || short.chars().next() != long.chars().next()
    {
        return false;
    }
    let mut rest = long.chars();
    short
        .chars()
        .all(|wanted| rest.by_ref().any(|character| character == wanted))
}

#[derive(Debug, Default)]
struct PlaceWords {
    words: Vec<Vec<Place>>,
    digits: Vec<bool>,
    countries: Vec<String>,
    weights: Vec<usize>,
}

struct Checks {
    places: StatedPlaces,
    stated: Vec<StatedArea>,
    loose: Vec<String>,
    countries: Vec<String>,
}

impl Checks {
    fn filters<'a>(&'a self, filters: &Filters<'a>) -> Filters<'a> {
        if filters.countries.is_empty() {
            Filters {
                countries: &self.countries,
                ..*filters
            }
        } else {
            *filters
        }
    }
}

const MAX_EXPLAINED: usize = 64;

struct Session {
    deadline: Cell<Instant>,
    searches: Cell<usize>,
    areas: RefCell<HashMap<RowIndex, Rc<RecordAreas>>>,
    settlements: RefCell<HashMap<RowIndex, Rc<[String]>>>,
    regions: RefCell<HashMap<RowIndex, Rc<[RowIndex]>>>,
}

impl Session {
    fn new(budget: Duration) -> Self {
        Self {
            deadline: Cell::new(Instant::now() + budget),
            searches: Cell::new(0),
            areas: RefCell::default(),
            settlements: RefCell::default(),
            regions: RefCell::default(),
        }
    }

    fn extend(&self, by: Duration) {
        self.deadline.set(self.deadline.get() + by);
    }

    fn allows_search(&self) -> bool {
        let searches = self.searches.get();
        if searches > 0 && (searches >= MAX_SEARCHES || Instant::now() >= self.deadline.get()) {
            return false;
        }
        self.searches.set(searches + 1);
        true
    }
}

#[derive(Debug, Default)]
struct Pool {
    candidates: Vec<Candidate>,
}

#[derive(Debug)]
struct Candidate {
    hit: TextSearchHit,
    reading: usize,
    confirmed: bool,
    contradicted: bool,
}

impl Candidate {
    fn evidence(&self, readings: &[Reading]) -> Evidence {
        Evidence {
            edits: self.hit.features.edits,
            pass: self.hit.features.pass,
            confirmed: self.confirmed,
            score: readings[self.reading].score,
        }
    }
}

impl Pool {
    fn weigh(&mut self, readings: &[Reading]) {
        let best = readings.first().map_or(0.0, |reading| reading.score);
        let top = self
            .candidates
            .iter()
            .map(|candidate| candidate.hit.score)
            .fold(0.0, Score::max);
        for candidate in &mut self.candidates {
            let signals = &mut candidate.hit.signals;
            signals.parse_gap = readings[candidate.reading].score - best;
            signals.text_share = if top > 0.0 {
                candidate.hit.score / top
            } else {
                0.0
            };
        }
    }

    fn push(
        &mut self,
        reading: usize,
        mut hit: TextSearchHit,
        confirmed: bool,
        contradicted: bool,
    ) {
        hit.signals.reading = reading.min(usize::from(u8::MAX)) as u8;
        hit.signals.confirmed = confirmed;
        hit.signals.contradicted = contradicted;
        self.candidates.push(Candidate {
            hit,
            reading,
            confirmed,
            contradicted,
        });
    }

    fn answers(&self) -> bool {
        self.candidates
            .iter()
            .any(|candidate| !candidate.contradicted)
    }

    fn chosen(self, readings: &[Reading], limit: usize) -> Option<Answer> {
        let best = self
            .candidates
            .iter()
            .filter(|candidate| !candidate.contradicted)
            .reduce(|held, candidate| {
                if candidate
                    .evidence(readings)
                    .outweighs(held.evidence(readings))
                {
                    candidate
                } else {
                    held
                }
            });
        let (reading, level) = match best {
            Some(best) => (
                best.reading,
                Some((best.hit.features.edits, best.hit.features.pass)),
            ),
            None => (self.candidates.first()?.reading, None),
        };
        let mut hits = Vec::<TextSearchHit>::new();
        let add = |hit: TextSearchHit, hits: &mut Vec<TextSearchHit>| {
            if hits.len() < limit {
                push_new_record(hits, hit);
            }
        };
        let (answers, contradicting): (Vec<_>, Vec<_>) = self
            .candidates
            .into_iter()
            .partition(|candidate| !candidate.contradicted);
        if let Some((edits, pass)) = level {
            let mut chosen = answers
                .into_iter()
                .filter(|candidate| {
                    candidate.reading == reading && candidate.hit.features.pass == pass
                })
                .collect::<Vec<_>>();
            chosen.sort_by_key(|candidate| candidate.hit.features.edits.max(edits));
            for candidate in chosen {
                add(candidate.hit, &mut hits);
            }
        }
        for candidate in contradicting {
            if level.is_none() || candidate.reading <= reading {
                add(candidate.hit, &mut hits);
            }
        }
        Some(Answer::of(&readings[reading], hits))
    }

    fn ranked(self, ranker: &Ranker, readings: &[Reading], limit: usize) -> Option<Answer> {
        let mut scored = self
            .candidates
            .into_iter()
            .map(|candidate| (ranker.score(&candidate.hit), candidate))
            .collect::<Vec<_>>();
        scored.sort_by(|(left, _), (right, _)| right.total_cmp(left));
        let reading = scored.first()?.1.reading;
        let mut hits = Vec::<TextSearchHit>::new();
        for (score, candidate) in scored {
            if hits.len() >= limit {
                break;
            }
            let mut hit = candidate.hit;
            hit.signals.ranked = score;
            push_new_record(&mut hits, hit);
        }
        Some(Answer::of(&readings[reading], hits))
    }
}

fn allowed_edits(word: &str) -> Option<u8> {
    let chars = word.chars().count();
    if chars < MIN_TYPO_CHARS || word.chars().any(char::is_numeric) {
        return None;
    }
    let base = if chars < LONG_TYPO_CHARS { 1 } else { 2 };
    Some((base + replaced_characters(word)).min(2) as u8)
}

fn typo_distance(word: &str, other: &str) -> Option<u8> {
    if !other.starts_with(first_chars(word)) {
        return None;
    }
    typo_distance_with(typo_automaton(word)?.as_ref(), other)
}

fn typo_distance_with(dfa: &DFA, other: &str) -> Option<u8> {
    match dfa.eval(other) {
        Distance::Exact(distance) => Some(distance),
        Distance::AtLeast(_) => None,
    }
}

fn typo_automaton(word: &str) -> Option<Rc<DFA>> {
    thread_local! {
        static AUTOMATA: RefCell<TypoAutomata> = RefCell::default();
    }
    AUTOMATA.with(|cache| {
        let TypoAutomata { automata, states } = &mut *cache.borrow_mut();
        if let Some(dfa) = automata.get(word) {
            return dfa.clone();
        }
        let dfa = allowed_edits(word).map(|most| Rc::new(automaton_builder(most).build_dfa(word)));
        let added = dfa.as_ref().map_or(0, |dfa| dfa.num_states());
        if automata.len() >= MAX_CACHED_AUTOMATA || *states + added > MAX_CACHED_AUTOMATON_STATES {
            automata.clear();
            *states = 0;
        }
        automata.insert(word.to_string(), dfa.clone());
        *states += added;
        dfa
    })
}

#[derive(Default)]
struct TypoAutomata {
    automata: HashMap<String, Option<Rc<DFA>>>,
    states: usize,
}

const MAX_CACHED_AUTOMATA: usize = 4_096;

const MAX_CACHED_AUTOMATON_STATES: usize = 16 * 1024;

fn first_chars(word: &str) -> &str {
    if word.starts_with(char::REPLACEMENT_CHARACTER) {
        return "";
    }
    let end = word
        .char_indices()
        .nth(TYPO_PREFIX_CHARS)
        .map_or(word.len(), |(at, _)| at);
    &word[..end]
}

#[derive(Debug, Clone, Default, PartialEq)]
struct Spellings {
    words: HashMap<(Field, String), Spelt>,
}

#[derive(Debug, Default)]
struct AreaWords {
    known: HashSet<String>,
    postcodes: PostcodeWeights,
    stand_ins: HashMap<String, Score>,
}

#[derive(Debug, Default)]
struct PostcodeWeights {
    terms: HashMap<String, Vec<(Option<CountryCode>, Score)>>,
}

impl PostcodeWeights {
    fn agreement(covered: u64, addresses: u64) -> Score {
        let covered = covered.max(1) as f64;
        let addresses = (addresses as f64).max(covered);
        (MATCH_AGREEMENT * addresses / covered).ln().max(0.0) as Score
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Spelt {
    corrected: Option<String>,
    near: Vec<String>,
}

struct Levenshtein<'a>(&'a DFA);

impl tantivy_fst::Automaton for Levenshtein<'_> {
    type State = u32;

    fn start(&self) -> u32 {
        self.0.initial_state()
    }

    fn is_match(&self, state: &u32) -> bool {
        matches!(self.0.distance(*state), Distance::Exact(_))
    }

    fn can_match(&self, state: &u32) -> bool {
        *state != SINK_STATE
    }

    fn accept(&self, state: &u32, byte: u8) -> u32 {
        self.0.transition(*state, byte)
    }
}

#[derive(Debug, Clone, Default)]
struct Ranking {
    query_words: QueryWords,
    numbered: bool,
    house_number: Option<u32>,
    number_texts: Vec<String>,
    abbreviated_numbers: Vec<String>,
    flat_text: Option<String>,
    unit: Option<String>,
    postcode: QueryPostcode,
    focus: Option<[f64; 2]>,
    near_first: bool,
    fame_first: bool,
    typed_words: u8,
    whole_last: Option<Term>,
    sought: Vec<Word>,
    enough: Option<usize>,
    regional: bool,
}

impl Ranking {
    fn states_number(&self, stated: &str) -> bool {
        self.number_texts.iter().any(|text| text == stated)
            || self.abbreviated_numbers.iter().any(|text| text == stated)
            || self.flat_text.as_deref() == Some(stated)
    }
}

#[derive(Debug, Clone, Default)]
struct QueryWords {
    search: HashSet<String>,
    written: String,
    exact: HashSet<String>,
}

impl QueryWords {
    fn new(query: &str) -> Self {
        let words = |key: Option<String>| {
            key.iter()
                .flat_map(|text| text.split_whitespace())
                .map(str::to_string)
                .collect()
        };
        let written = search_key(query).unwrap_or_default();
        Self {
            search: written.split_whitespace().map(str::to_string).collect(),
            written,
            exact: words(exact_key(query)),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct QueryPostcode {
    explicit: bool,
    forms: Vec<String>,
    exact: String,
    areas: Vec<PostcodeArea>,
}

#[derive(Debug, Clone)]
struct PostcodeArea {
    points: Vec<[f64; 2]>,
    reach_m: f64,
}

impl PostcodeArea {
    fn new(points: Vec<[f64; 2]>, neighbour_m: f64) -> Self {
        let count = points.len() as f64;
        let lon = points.iter().map(|[lon, _]| lon).sum::<f64>() / count;
        let lat = points.iter().map(|[_, lat]| lat).sum::<f64>() / count;
        let reach_m = points
            .iter()
            .map(|[point_lon, point_lat]| haversine_m(lon, lat, *point_lon, *point_lat))
            .fold(neighbour_m.max(POSTCODE_AREA_REACH_FLOOR_M), f64::max);
        Self { points, reach_m }
    }

    fn distance_m(&self, lon: f64, lat: f64) -> f64 {
        self.points
            .iter()
            .map(|[point_lon, point_lat]| haversine_m(lon, lat, *point_lon, *point_lat))
            .fold(f64::INFINITY, f64::min)
    }
}

const POSTCODE_HELD: u8 = u8::MAX;
const POSTCODE_UNKNOWN: u8 = 128;

impl QueryPostcode {
    fn of(words: &[String]) -> Self {
        let first_digit = words
            .iter()
            .position(|word| word.chars().any(|character| character.is_ascii_digit()))
            .unwrap_or_default();
        Self {
            forms: unique_strings(vec![words.concat(), words[first_digit..].concat()]),
            exact: words.join(" "),
            areas: Vec::new(),
            explicit: false,
        }
    }

    fn holds(&self, postcode: &str) -> bool {
        self.forms
            .iter()
            .any(|form| postcode.starts_with(form.as_str()) || form.starts_with(postcode))
    }

    fn rank(
        own: Option<(bool, u8)>,
        area: Option<(bool, u8)>,
        band: impl FnOnce() -> Option<u8>,
    ) -> u8 {
        let farthest_band = POSTCODE_HELD - 2 - (POSTCODE_NEARNESS_BANDS_M.len() - 1) as u8;
        match (own, area) {
            (Some((true, _)), _) => POSTCODE_HELD,
            (None, Some((true, _))) => POSTCODE_HELD - 1,
            (own, area) => match (band(), own) {
                (Some(band), _) => POSTCODE_HELD - 2 - band,
                (None, Some((_, shared))) => shared.min(POSTCODE_UNKNOWN - 1),
                (None, None) => POSTCODE_UNKNOWN
                    .saturating_add(area.map_or(0, |(_, shared)| shared))
                    .min(farthest_band - 1),
            },
        }
    }

    fn rank_of(&self, own: &[String], area: Option<&str>) -> u8 {
        let read = |postcode: &str| (self.holds(postcode), self.agreement(postcode));
        let own = own.iter().map(|postcode| read(postcode)).reduce(
            |(left_held, left), (right_held, right)| (left_held || right_held, left.max(right)),
        );
        Self::rank(own, area.map(read), || None)
    }

    fn distance_m(&self, lon: f64, lat: f64) -> Option<f64> {
        self.areas
            .iter()
            .map(|area| area.distance_m(lon, lat))
            .min_by(f64::total_cmp)
    }

    fn placement(&self, lon: f64, lat: f64) -> Option<bool> {
        let reaches = self
            .areas
            .iter()
            .map(|area| area.distance_m(lon, lat) / area.reach_m)
            .min_by(f64::total_cmp)?;
        if reaches <= 1.0 {
            Some(true)
        } else if reaches > POSTCODE_CONTRADICTING_REACHES {
            Some(false)
        } else {
            None
        }
    }

    fn agreement(&self, postcode: &str) -> u8 {
        self.forms
            .iter()
            .map(|form| {
                form.chars()
                    .zip(postcode.chars())
                    .take_while(|(left, right)| left == right)
                    .count()
            })
            .max()
            .unwrap_or(0)
            .min(u8::MAX.into()) as u8
    }

    fn ord_ranges(&self, column: &StrColumn) -> io::Result<Vec<Vec<Range<u64>>>> {
        let dictionary = column.dictionary();
        self.forms
            .iter()
            .map(|form| {
                form.char_indices()
                    .map(|(index, character)| {
                        let prefix = &form[..index + character.len_utf8()];
                        let (start, end) = dictionary.term_bounds_to_ord(
                            Bound::Included(prefix.as_bytes().to_vec()),
                            Bound::Excluded(utf8_prefix_end(prefix)),
                        )?;
                        Ok(ord_range(start, end))
                    })
                    .collect()
            })
            .collect()
    }

    fn agreement_of_ord(ranges: &[Vec<Range<u64>>], ord: u64) -> u8 {
        ranges
            .iter()
            .map(|prefixes| {
                prefixes
                    .iter()
                    .take_while(|range| range.contains(&ord))
                    .count()
            })
            .max()
            .unwrap_or(0)
            .min(u8::MAX.into()) as u8
    }
}

trait IdfFloat:
    Copy
    + From<f32>
    + std::ops::Add<Output = Self>
    + std::ops::Sub<Output = Self>
    + std::ops::Div<Output = Self>
{
    fn ln(self) -> Self;
}

impl IdfFloat for f32 {
    #[inline]
    fn ln(self) -> Self {
        f32::ln(self)
    }
}

impl IdfFloat for f64 {
    #[inline]
    fn ln(self) -> Self {
        f64::ln(self)
    }
}

#[inline]
fn tantivy_bm25_idf<F: IdfFloat>(documents: F, found: F) -> F {
    let half = F::from(0.5);
    (F::from(1.0) + (documents - found + half) / (found + half)).ln()
}

fn utf8_prefix_end(prefix: &str) -> Vec<u8> {
    let mut end = prefix.as_bytes().to_vec();
    end.push(u8::MAX);
    end
}

fn ord_range(start: Bound<u64>, end: Bound<u64>) -> Range<u64> {
    let start = match start {
        Bound::Included(ord) => ord,
        Bound::Excluded(ord) => ord.saturating_add(1),
        Bound::Unbounded => 0,
    };
    let end = match end {
        Bound::Included(ord) => ord.saturating_add(1),
        Bound::Excluded(ord) => ord,
        Bound::Unbounded => u64::MAX,
    };
    start..end
}

pub(crate) fn effective_limit(limit: usize) -> usize {
    if limit == 0 {
        DEFAULT_SEARCH_LIMIT
    } else {
        limit
    }
}

#[derive(Debug, Default)]
pub struct Caller {
    pub country: Option<CountryCode>,
    pub areas: Vec<RowIndex>,
}

pub fn rank_places(
    searcher: &TextSearcher,
    options: &TextAutocompleteOptions,
    hits: Vec<TextSearchHit>,
    caller: &Caller,
    read: bool,
) -> Result<Vec<TextSearchHit>> {
    if !reach::ranks(options) {
        return Ok(hits);
    }
    let famous = match searcher.completion().listed_places(options)? {
        Some(listed) => listed,
        None => match &searcher.famed {
            Some(famed) => searcher.famed_places(famed, options, !read)?,
            None => Vec::new(),
        },
    };
    reach::rank(
        searcher,
        options,
        hits,
        famous,
        caller,
        effective_autocomplete_limit(options.limit),
    )
}

pub fn suggest(
    addresses: &TextSearcher,
    places: &TextSearcher,
    options: &TextAutocompleteOptions,
) -> Result<Vec<TextSearchHit>> {
    let hits = suggest_typed(addresses, places, options)?;
    if !hits.is_empty() || options.query.ends_with(char::is_whitespace) {
        return Ok(hits);
    }
    let Some((before, last)) = options.query.trim_end().rsplit_once(char::is_whitespace) else {
        return Ok(hits);
    };
    let Some(typed) = search_key(last).filter(|typed| typed.chars().count() <= SHORT_LAST_WORD)
    else {
        return Ok(hits);
    };
    if before.split_whitespace().count() < 2 {
        return Ok(hits);
    }
    let shorter = TextAutocompleteOptions {
        query: before.trim_end_matches([',', ' ']).to_owned(),
        ..options.clone()
    };
    let mut found = suggest_typed(addresses, places, &shorter)?;
    found.retain(|hit| {
        label_words(&hit.record)
            .iter()
            .any(|word| word.starts_with(typed.as_str()))
    });
    for hit in &mut found {
        hit.highlights = typed_highlights(&options.query, &hit.record.label);
    }
    Ok(found)
}

fn suggest_typed(
    addresses: &TextSearcher,
    places: &TextSearcher,
    options: &TextAutocompleteOptions,
) -> Result<Vec<TextSearchHit>> {
    if options.layer.as_deref() == Some(Layer::Poi.as_str()) {
        return places.autocomplete(options);
    }
    if addresses
        .completion()
        .numbered_completion_focus(options)
        .is_some()
    {
        return addresses.autocomplete(options);
    }
    let directional = addresses
        .completion()
        .qualified_directional_completion(options)?;
    if !directional.is_empty() {
        return Ok(directional);
    }
    let tier = |completion, only_near: bool| -> Result<Vec<TextSearchHit>> {
        let mut addresses = addresses
            .completion()
            .autocomplete_as(options, completion)?;
        let mut places = places.completion().autocomplete_as(options, completion)?;
        if let (true, Some(focus)) = (only_near, options.focus) {
            addresses.retain(|hit| within_bias(hit, focus));
            places.retain(|hit| within_bias(hit, focus));
        }
        Ok(mix(
            &options.query,
            addresses,
            places,
            options.limit,
            options.focus.is_some(),
            completion == Completion::Typos,
        ))
    };
    for completion in Completion::ALL {
        let mixed = tier(completion, false)?;
        if mixed.is_empty() {
            continue;
        }
        if mixed.iter().all(|hit| hit.fallback) {
            let houses = addresses.complete_address(options)?;
            if !houses.is_empty() {
                let mut hits = completion::Autocomplete::with_streets(houses, mixed);
                hits.truncate(effective_autocomplete_limit(options.limit));
                return Ok(hits);
            }
        }
        if let Some(focus) = options.focus
            && !mixed.iter().any(|hit| within_bias(hit, focus))
        {
            if let Some(local) = addresses
                .autocomplete_address(options, true)?
                .into_iter()
                .find(|hit| within_bias(hit, focus))
            {
                let mut hits = vec![local];
                hits.extend(
                    mixed
                        .into_iter()
                        .take(effective_autocomplete_limit(options.limit) - 1),
                );
                return Ok(hits);
            }
            if completion == Completion::Typos || !last_word_may_be_a_typo(&options.query) {
                return Ok(mixed);
            }
            let mut typos = tier(Completion::Typos, true)?;
            if !typos.is_empty() {
                for hit in mixed {
                    push_new_record(&mut typos, hit);
                }
                typos.truncate(effective_autocomplete_limit(options.limit));
                return Ok(typos);
            }
        }
        return Ok(mixed);
    }
    if let Some(normalized) = autocomplete_country_alias(options) {
        return suggest(addresses, places, &normalized);
    }
    addresses.complete_address(options)
}

fn autocomplete_country_alias(
    options: &TextAutocompleteOptions,
) -> Option<TextAutocompleteOptions> {
    let (address, suffix) = options.query.rsplit_once(',')?;
    let country = crate::iso::alpha2_of(suffix.trim())?;
    let number = address.split_whitespace().next()?;
    if !is_numeric_token(number)
        || address.split_whitespace().take(3).count() < 3
        || (!options.countries.is_empty()
            && !options
                .countries
                .iter()
                .any(|asked| asked.eq_ignore_ascii_case(country)))
    {
        return None;
    }
    Some(TextAutocompleteOptions {
        query: format!("{}, {country}", address.trim_end()),
        countries: vec![country.to_string()],
        ..options.clone()
    })
}

pub(crate) fn category_typo(query: &str) -> Option<Vec<&'static str>> {
    let word = search_key(query.trim())?;
    if word.contains(' ') {
        return None;
    }
    allowed_edits(&word)?;
    let first = first_chars(&word);
    let dfa = typo_automaton(&word)?;
    let mut fewest = None;
    let mut found = Vec::new();
    for candidate in crate::categories::strong_words_starting(first) {
        let Some(edits) = typo_distance_with(&dfa, candidate) else {
            continue;
        };
        if fewest.is_none_or(|fewest| edits < fewest) {
            fewest = Some(edits);
            found.clear();
        }
        if fewest == Some(edits) {
            found.push(candidate);
        }
    }
    let categories = found
        .into_iter()
        .filter_map(crate::categories::of_query)
        .flatten()
        .collect::<std::collections::BTreeSet<_>>();
    (!categories.is_empty()).then(|| categories.into_iter().collect())
}

fn last_word_may_be_a_typo(query: &str) -> bool {
    search_key(query.trim()).is_some_and(|key| {
        key.split_whitespace()
            .last()
            .is_some_and(|last| allowed_edits(last).is_some())
    })
}

pub fn mix_suggestions(
    query: &str,
    addresses: Vec<TextSearchHit>,
    places: Vec<TextSearchHit>,
    limit: usize,
) -> Vec<TextSearchHit> {
    mix(query, addresses, places, limit, false, false)
}

fn mix(
    query: &str,
    mut addresses: Vec<TextSearchHit>,
    places: Vec<TextSearchHit>,
    limit: usize,
    near_first: bool,
    typos: bool,
) -> Vec<TextSearchHit> {
    let limit = effective_autocomplete_limit(limit);
    let key = search_key(query.trim()).unwrap_or_default();
    let tokens = autocomplete_query_tokens(&key);
    let numbered = autocomplete_number(&tokens).is_some();
    let mut mixed = Vec::with_capacity(addresses.len() + places.len());
    if numbered {
        mixed.extend(addresses);
        mixed.extend(places);
    } else {
        if near_first {
            let (whole, rest): (Vec<_>, Vec<_>) = addresses.into_iter().partition(|hit| {
                hit.named_place
                    && search_key(&hit.record.name).is_some_and(|name| {
                        if usize::from(hit.signals.focus_band) < BIAS_BANDS {
                            name.split_whitespace().count() == tokens.len()
                                && name_starts_as(&hit.record.name, &tokens, typos)
                        } else {
                            name == tokens.join(" ")
                        }
                    })
            });
            mixed.extend(whole);
            addresses = rest;
        }
        let (named, others): (Vec<_>, Vec<_>) = places
            .into_iter()
            .partition(|hit| name_starts_as(&hit.record.name, &tokens, typos));
        let mut rest = named;
        rest.extend(addresses);
        rest.extend(others);
        if near_first {
            let (near, far): (Vec<_>, Vec<_>) = rest
                .into_iter()
                .partition(|hit| usize::from(hit.signals.focus_band) < BIAS_BANDS);
            rest = near;
            rest.extend(far);
        }
        mixed.extend(rest);
    }
    mixed.truncate(limit);
    mixed
}

fn unit_of_number(stated: &str, number: &str) -> bool {
    stated
        .strip_prefix(number)
        .is_some_and(|rest| rest.starts_with(' '))
}

fn is_unit_of(record: &Summary, number: &str) -> bool {
    record.address.housenumber.as_deref().is_some_and(|stated| {
        address_number_terms(stated).any(|term| unit_of_number(&term, number))
    })
}

pub(crate) fn without_kind_words(tokens: &[String]) -> Option<(Vec<String>, Vec<&'static str>)> {
    let mut rest = Vec::new();
    let mut kinds = Vec::new();
    for token in tokens {
        match crate::categories::of_query(token) {
            Some(named) => kinds.extend(named),
            None => rest.push(token.clone()),
        }
    }
    (!rest.is_empty() && !kinds.is_empty()).then_some((rest, kinds))
}

pub(crate) fn without_words_of_kind(tokens: &[String], hit: &TextSearchHit) -> Option<String> {
    let rest = tokens
        .iter()
        .filter(|token| {
            !crate::categories::of_query(token).is_some_and(|kinds| is_of_kinds(hit, &kinds))
        })
        .map(String::as_str)
        .collect::<Vec<_>>();
    (!rest.is_empty() && rest.len() < tokens.len()).then(|| rest.join(" "))
}

pub(crate) fn is_of_kinds(hit: &TextSearchHit, kinds: &[&str]) -> bool {
    hit.record
        .category
        .as_deref()
        .is_some_and(|category| crate::categories::holds(kinds, category))
}

pub(crate) fn name_words(name: &str) -> Option<String> {
    search_key(name).map(|key| autocomplete_query_tokens(&key).join(" "))
}

pub(crate) fn name_starts_as(name: &str, words: &[String], typos: bool) -> bool {
    let Some(name) = name_words(name) else {
        return false;
    };
    let name = name.split_whitespace().collect::<Vec<_>>();
    !words.is_empty()
        && words.len() <= name.len()
        && words
            .iter()
            .zip(&name)
            .enumerate()
            .all(|(at, (typed, word))| {
                let last = at + 1 == words.len();
                let cut = if last {
                    word.chars().take(typed.chars().count()).collect::<String>()
                } else {
                    word.to_string()
                };
                types_word(typed, word, last)
                    || (typos
                        && (typo_distance(typed, word).is_some()
                            || typo_distance(typed, &cut).is_some()))
            })
}

pub(crate) fn autocomplete_tokens(query: &str) -> Vec<String> {
    search_key(query.trim()).map_or_else(Vec::new, |key| autocomplete_query_tokens(&key))
}

pub(crate) fn typed_highlights(query: &str, label: &str) -> Vec<Highlight> {
    let words = autocomplete_tokens(query);
    highlight::Highlighter::new(Completion::AllWords, None, &words, true).ranges(label)
}

fn typed_width(text: &str) -> usize {
    use unicode_script::{Script, UnicodeScript};
    text.chars()
        .filter(|character| !character.is_whitespace())
        .map(|character| match character.script() {
            Script::Han | Script::Hiragana | Script::Katakana | Script::Hangul => 2,
            _ => 1,
        })
        .sum()
}

pub(crate) fn effective_autocomplete_limit(limit: usize) -> usize {
    let limit = effective_limit(limit);
    limit.min(MAX_AUTOCOMPLETE_LIMIT)
}

struct Search<'a> {
    placed: &'a HashSet<String>,
    query_words: &'a QueryWords,
    filters: Filters<'a>,
    focus: Option<[f64; 2]>,
    limit: usize,
}

fn optional_union(clauses: Vec<(Occur, Box<dyn Query>)>) -> Vec<(Occur, Box<dyn Query>)> {
    let optional = clauses
        .iter()
        .filter(|(occur, _)| *occur == Occur::Should)
        .count();
    if optional < 2 || !clauses.iter().any(|(occur, _)| *occur == Occur::Must) {
        return clauses;
    }
    let (should, mut kept): (Vec<_>, Vec<_>) = clauses
        .into_iter()
        .partition(|(occur, _)| *occur == Occur::Should);
    kept.push((
        Occur::Should,
        Box::new(Union::sum(
            should.into_iter().map(|(_, query)| query).collect(),
        )),
    ));
    kept
}

fn unplaced_floor(count: usize) -> usize {
    match count {
        ..=1 => 1,
        2..=5 => count - 1,
        _ => count - count / 4,
    }
}

fn street_keys_of(words: &[String], describes_street: &dyn Fn(&str) -> bool) -> Vec<String> {
    let full = words
        .iter()
        .map(|word| lattice::full_form(word).unwrap_or(word).to_string())
        .collect::<Vec<_>>();
    let expanded = |at: usize| describes_street(&full[at]);
    let typed = |at: usize| {
        describes_street(&full[at])
            || describes_street(&words[at])
            || lattice::other_forms(&words[at])
                .iter()
                .any(|form| describes_street(form))
    };
    let mut keys = Vec::new();
    for describes in [&expanded as &dyn Fn(usize) -> bool, &typed] {
        let named = (0..full.len()).any(|at| !describes(at));
        let key = (0..full.len())
            .filter(|&at| !named || !describes(at))
            .map(|at| glued_stem(&full[at]).unwrap_or(&full[at]))
            .collect::<Vec<_>>()
            .join(" ");
        if !key.is_empty() && !keys.contains(&key) {
            keys.push(key);
        }
    }
    keys
}

fn expand_street_words(words: &[String]) -> Vec<String> {
    expand_address_abbreviations(&words.join(" "))
        .split_whitespace()
        .map(str::to_string)
        .collect()
}

fn normalized_for_match(value: Option<&str>) -> Option<String> {
    search_key(value?.trim())
}

fn unique_strings(values: Vec<String>) -> Vec<String> {
    let mut unique = Vec::new();
    for value in values {
        if !unique.contains(&value) {
            unique.push(value);
        }
    }
    unique
}

fn autocomplete_query_tokens(query_text: &str) -> Vec<String> {
    query_text
        .split(|character: char| {
            character.is_whitespace()
                || !character.is_ascii()
                    && !character.is_alphanumeric()
                    && !lattice::is_unspaced(character)
        })
        .filter(|token| !token.is_empty())
        .map(str::to_string)
        .collect::<Vec<_>>()
}

fn autocomplete_subject_query(
    field: Field,
    tokens: &[String],
    expanded_in: Option<Field>,
    grams: Option<Field>,
) -> Box<dyn Query> {
    let mut head = tokens
        .iter()
        .map(|token| Term::from_field_text(field, token))
        .collect::<Vec<_>>();
    let prefix = head.pop().expect("an autocomplete query has a word");
    if expanded_in.is_some() || grams.is_some() {
        return Box::new(PhrasePrefix::expanded_in(
            head,
            prefix,
            AUTOCOMPLETE_PREFIX_MAX_EXPANSIONS,
            expanded_in,
            grams,
        ));
    }
    if head.is_empty() {
        let mut query = PhrasePrefixQuery::new(vec![prefix]);
        query.set_max_expansions(AUTOCOMPLETE_PREFIX_MAX_EXPANSIONS);
        return Box::new(query);
    }
    Box::new(PhrasePrefix::new(
        head,
        prefix,
        AUTOCOMPLETE_PREFIX_MAX_EXPANSIONS,
    ))
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlacePoint {
    pub near: Option<[f64; 2]>,
    pub known_abroad: Option<[f64; 2]>,
    pub known: Option<[f64; 2]>,
}

fn unit_reading(query: &str, mut tokens: Vec<String>) -> (Vec<String>, Option<String>) {
    for word in query.split_whitespace() {
        let word = word.trim_end_matches(',');
        let joined = word.starts_with(|first: char| first.is_ascii_digit())
            && word
                .split(['-', '/'])
                .filter(|part| !part.is_empty())
                .count()
                > 1;
        let Some(key) = search_key(word).filter(|_| joined) else {
            continue;
        };
        let parts = key.split(' ').collect::<Vec<_>>();
        if let Some(at) = tokens
            .windows(parts.len())
            .position(|window| window.iter().map(String::as_str).eq(parts.iter().copied()))
        {
            tokens.splice(at..at + parts.len(), [key.clone()]);
        }
    }
    let mut unit = None;
    if let Some(signed) = query
        .split_whitespace()
        .filter_map(|word| word.trim_end_matches(',').strip_prefix('#'))
        .find_map(search_key)
        && let Some(at) = tokens.iter().rposition(|token| *token == signed)
        && at > 1
    {
        unit = Some(tokens.remove(at));
    }
    if unit.is_none()
        && tokens
            .first()
            .is_some_and(|first| is_address_number_token(first))
        && let Some(at) = unit_in(&tokens, 2)
    {
        tokens.remove(at);
        unit = Some(tokens.remove(at));
    }
    (tokens, unit)
}

fn autocomplete_number(tokens: &[String]) -> Option<&str> {
    (tokens.len() > 1 && is_address_number_token(&tokens[0])).then(|| tokens[0].as_str())
}

fn is_address_number_token(token: &str) -> bool {
    token
        .chars()
        .next()
        .is_some_and(|character| character.is_ascii_digit())
}

mod at_least;
mod highlight;

mod named;

mod choose;

mod context;

mod estimate;

mod names;
mod number_reading;
mod numbered_area;

mod bounded;
mod near;
mod phrase_prefix;
mod top;
mod union;

mod rank_window;

pub mod famed;
pub mod prefix_lists;
mod reach;
pub(crate) use reach::FAME_GROUP;

use at_least::AtLeast;
use bounded::{Bounded, Extent};
use estimate::{NEIGHBOUR_STREET_RADIUS_M, Neighbour};
use number_reading::{NumberMatch, WrittenMatch};
use phrase_prefix::PhrasePrefix;
use rank_window::{
    FOCUS_BANDS_M, FameKeys, RankKey, document_country, document_records, focus_band,
    focus_band_of, segment_columns,
};
use union::Union;

fn token_totals(
    searcher: &Searcher,
    schema: &tantivy::schema::Schema,
) -> Result<HashMap<Field, u64>> {
    let mut totals = HashMap::new();
    for (field, entry) in schema.fields() {
        if !entry.is_indexed() || !matches!(entry.field_type(), tantivy::schema::FieldType::Str(_))
        {
            continue;
        }
        totals.insert(
            field,
            tantivy::query::Bm25StatisticsProvider::total_num_tokens(searcher, field)?,
        );
    }
    Ok(totals)
}

struct HouseStatistics<'a> {
    searcher: &'a Searcher,
    token_totals: &'a HashMap<Field, u64>,
    parcels: &'a ParcelStatistics,
    layer: Field,
    country: Field,
    subjects: [Option<Field>; 2],
    subject: Field,
}

impl HouseStatistics<'_> {
    fn scored(&self, field: Field) -> Field {
        if self.subjects.contains(&Some(field)) {
            self.subject
        } else {
            field
        }
    }
}

#[derive(Default)]
struct ParcelStatistics {
    documents: u64,
    by_country: HashMap<String, u64>,
}

impl ParcelStatistics {
    fn read(
        &mut self,
        segment: &SegmentReader,
        layer: Field,
        country: Option<&StrColumn>,
    ) -> Result<()> {
        let term = Term::from_field_text(layer, PARCEL_LAYER);
        let index = segment.inverted_index(layer)?;
        self.documents += u64::from(index.doc_freq(&term)?);
        let Some(country) = country else {
            return Ok(());
        };
        let Some(mut parcels) = index.read_postings(&term, IndexRecordOption::Basic)? else {
            return Ok(());
        };
        let mut counts = vec![0u64; country.num_terms()];
        while parcels.doc() != tantivy::TERMINATED {
            for ordinal in country.term_ords(parcels.doc()) {
                if let Some(count) = counts.get_mut(ordinal as usize) {
                    *count += 1;
                }
            }
            parcels.advance();
        }
        let mut code = String::new();
        for (ordinal, count) in counts
            .into_iter()
            .enumerate()
            .filter(|(_, count)| *count > 0)
        {
            if country.ord_to_str(ordinal as u64, &mut code)? {
                *self.by_country.entry(code.clone()).or_default() += count;
            }
        }
        Ok(())
    }
}

impl tantivy::query::Bm25StatisticsProvider for HouseStatistics<'_> {
    fn total_num_tokens(&self, field: Field) -> tantivy::Result<u64> {
        let field = self.scored(field);
        match self.token_totals.get(&field) {
            Some(total) => Ok(*total),
            None => tantivy::query::Bm25StatisticsProvider::total_num_tokens(self.searcher, field),
        }
    }

    fn total_num_docs(&self) -> tantivy::Result<u64> {
        Ok(
            tantivy::query::Bm25StatisticsProvider::total_num_docs(self.searcher)?
                .saturating_sub(self.parcels.documents),
        )
    }

    fn doc_freq(&self, term: &Term) -> tantivy::Result<u64> {
        if self.subjects.contains(&Some(term.field())) {
            return self.searcher.doc_freq(&Term::from_field_bytes(
                self.subject,
                term.serialized_value_bytes(),
            ));
        }
        let held = self.searcher.doc_freq(term)?;
        let field = term.field();
        let value = term.value();
        let parcels = match value.as_str() {
            Some(layer)
                if field == self.layer
                    && (layer == Layer::Address.as_str() || layer == PARCEL_LAYER) =>
            {
                self.parcels.documents
            }
            Some(country) if field == self.country => {
                self.parcels.by_country.get(country).copied().unwrap_or(0)
            }
            _ => 0,
        };
        Ok(held.saturating_sub(parcels))
    }
}

#[cfg(test)]
mod test_corpus;

#[cfg(test)]
mod tests {
    use super::test_corpus::*;
    use super::*;
    use crate::geo::point_geometry;
    use crate::pack::fixture::PackFixture;
    use crate::record::{Prominence, SourceProvenance};
    use crate::test_support::TempDir;
    use std::sync::LazyLock;

    #[test]
    fn a_house_number_typed_with_its_unit_reads_as_one_number_or_sets_the_unit_apart() {
        let read = |query: &str| {
            unit_reading(
                query,
                autocomplete_query_tokens(&search_key(query).expect("a key")),
            )
        };
        let words = |text: &str| text.split(',').map(str::to_string).collect::<Vec<_>>();
        assert_eq!(
            read("Robert Scottstraat 17-1"),
            (words("robert,scottstraat,17 1"), None)
        );
        assert_eq!(
            read("350 5th ave #2100"),
            (words("350,5th,ave"), Some("2100".to_string()))
        );
        assert_eq!(
            read("2950 central avenue unit 2"),
            (words("2950,central,avenue"), Some("2".to_string()))
        );
        assert_eq!(
            read("unit 2 central avenue"),
            (words("unit,2,central,avenue"), None)
        );
        assert_eq!(read("50 Queen St W Toronto").1, None);
    }

    #[test]
    fn a_number_with_a_unit_is_a_unit_of_the_house_number_before_it() {
        assert!(unit_of_number("17 1", "17"));
        assert!(unit_of_number("17 hs", "17"));
        assert!(!unit_of_number("171", "17"));
        assert!(!unit_of_number("17", "17"));
        assert!(!unit_of_number("7 17", "17"));
    }

    #[test]
    fn a_word_for_a_kind_of_place_is_set_apart_from_the_name_typed_with_it() {
        let words = |text: &str| text.split(' ').map(str::to_string).collect::<Vec<_>>();
        let (rest, kinds) = without_kind_words(&words("jfk airport")).expect("a kind word");
        assert_eq!(rest, words("jfk"));
        assert!(crate::categories::holds(&kinds, "aeroway:aerodrome"));
        assert_eq!(without_kind_words(&words("airport")), None);
        assert_eq!(without_kind_words(&words("jfk")), None);
    }

    static LISTED: LazyLock<TempDir> = LazyLock::new(|| corpus("search-listed", write_listed));

    static UNLISTED: LazyLock<TempDir> = LazyLock::new(|| {
        let dir = TempDir::new("search-unlisted");
        let mut writer = PackFixture::create(&dir).expect("writer");
        write_listed(&mut writer);
        let scratch = Arc::clone(writer.scratch());
        let memory = crate::memory::Budget::unlimited();
        let (mut pack, _) = writer.seal().expect("seal");
        crate::structured::add_to(&mut pack, &scratch, &memory, usize::MAX).expect("structured");
        crate::ids::add_to(&mut pack, &scratch, &memory, usize::MAX).expect("ids");
        pack.publish().expect("publish");
        dir
    });

    const LISTED_CALLER: [f64; 2] = [4.9, 52.37];

    fn write_listed(writer: &mut PackFixture) {
        use crate::record::{PlaceLayer, PlaceRecord, PoiRecord, Record};

        let fame = |importance| Prominence {
            importance,
            linked: true,
            languages: 10,
        };
        let town = |object_id, name: &str, at: [f64; 2], importance| {
            Record::Place(
                PlaceLayer::Locality,
                PlaceRecord {
                    prominence: fame(importance),
                    ..place_record(
                        name,
                        "town",
                        at,
                        SourceProvenance::osm(ObjectType::Node, object_id),
                    )
                },
            )
        };
        let sight = |object_id, name: &str, alt_names: &[&str], at: [f64; 2], importance| {
            Record::Poi(PoiRecord {
                alt_names: alt_names
                    .iter()
                    .map(std::string::ToString::to_string)
                    .collect(),
                prominence: fame(importance),
                ..poi(object_id, name, "tourism:attraction", at)
            })
        };
        for record in [
            town(1, "Schagen", [4.8, 52.79], 70),
            sight(2, "Schiphol", &["AMS"], [4.76, 52.31], 120),
            town(3, "Schoonhoven", [4.85, 51.95], 60),
            town(4, "Scharendijke", [3.84, 51.74], 50),
            town(5, "Sydney", [151.21, -33.87], 160),
            sight(6, "Rijksmuseum", &[], [4.885, 52.36], 130),
            town(7, "Schoonoord", [6.75, 52.85], 0),
            town(8, "Amstelveen", [4.86, 52.3], 90),
            town(9, "Weesp", [5.04, 52.31], 110),
            town(10, "Weesp", [10.0, 52.37], 145),
            town(11, "Los Angeles", [-118.24, 34.05], 168),
            sight(20, "Leiden", &[], [4.91, 52.37], 20),
            town(21, "Leiden", [4.0, 52.0], 130),
            town(17, "Bailleul", [4.93, 52.37], 88),
            town(18, "Bailleval-Oise", [5.4, 52.37], 115),
            Record::Poi(poi(12, "Los Amigos", "amenity:restaurant", [5.1, 52.37])),
        ] {
            writer.add(&record, None).expect("record");
        }
        let madrid = writer
            .add(&town(13, "Madrid", [-3.70, 40.42], 150), None)
            .expect("madrid");
        let in_madrid = Some(crate::record::context::RecordContext {
            admin_context: crate::record::context::AdminContextTuple::from_tiers([(
                PlaceLayer::Locality,
                madrid,
            )]),
            ..Default::default()
        });
        writer
            .add(
                &sight(14, "Museo del Prado", &[], [-3.69, 40.41], 140),
                in_madrid,
            )
            .expect("museum");
        for at in 0..i64::try_from(FAME_WINDOW).expect("window") + 8 {
            let gallery = sight(
                100 + at,
                &format!("Oslo Gallery {at}"),
                &[],
                [10.75, 59.91],
                150,
            );
            writer.add(&gallery, None).expect("gallery");
        }
        writer
            .add(&town(19, "Oslo", [4.95, 52.37], 80), None)
            .expect("namesake");
        for (id, name) in [("osm:way:31", "Schaapweg"), ("osm:way:32", "Schipstraat")] {
            let mut street = street_record(id, name);
            street.geometry = point_geometry(LISTED_CALLER[0], LISTED_CALLER[1]);
            street.representative_point = LISTED_CALLER;
            writer.add(&street.into(), None).expect("street");
        }
    }

    fn listed_ids(
        pack: &TempDir,
        query: &str,
        layer: Option<&str>,
        focus: Option<[f64; 2]>,
    ) -> Vec<String> {
        let searcher = TextSearcher::open(pack).expect("searcher");
        let options = TextAutocompleteOptions {
            query: query.to_string(),
            limit: 10,
            layer: layer.map(str::to_string),
            countries: Vec::new(),
            focus,
            bbox: None,
        };
        rank_places(&searcher, &options, Vec::new(), &Caller::default(), false)
            .expect("ranked")
            .into_iter()
            .map(|hit| hit.record.id)
            .collect()
    }

    #[test]
    fn one_or_two_typed_letters_answer_with_the_best_known_places_in_reach() {
        let near = Some(LISTED_CALLER);
        assert_eq!(
            listed_ids(&LISTED, "s", None, near),
            [
                "osm:node:2",
                "osm:node:5",
                "osm:node:1",
                "osm:node:3",
                "osm:node:4"
            ]
        );
        assert_eq!(
            listed_ids(&LISTED, "sc", None, near),
            ["osm:node:2", "osm:node:1", "osm:node:3", "osm:node:4"]
        );
        assert_eq!(listed_ids(&LISTED, "r", None, near), ["osm:node:6"]);
        assert_eq!(
            listed_ids(&LISTED, "s", None, None)[0],
            "osm:node:5",
            "without a caller, the best known in the world"
        );
        assert!(listed_ids(&LISTED, "x", None, near).is_empty());
        assert!(
            !listed_ids(&LISTED, "sch", None, near).contains(&"osm:node:7".to_string()),
            "a place of no known importance is not listed"
        );
    }

    #[test]
    fn a_whole_other_name_typed_short_finds_its_place_among_names_that_start_so() {
        assert_eq!(
            listed_ids(&LISTED, "ams", None, Some(LISTED_CALLER)),
            ["osm:node:2", "osm:node:8"]
        );
    }

    #[test]
    fn a_short_query_scoped_to_a_layer_lists_only_that_layer() {
        assert_eq!(
            listed_ids(&LISTED, "sc", Some("locality"), Some(LISTED_CALLER)),
            ["osm:node:1", "osm:node:3", "osm:node:4"]
        );
    }

    #[test]
    fn longer_and_mistyped_queries_answer_from_the_famed_index() {
        let near = Some(LISTED_CALLER);
        assert!(
            TextSearcher::open(&*LISTED)
                .expect("searcher")
                .famed
                .is_some()
        );
        assert!(
            TextSearcher::open(&*UNLISTED)
                .expect("searcher")
                .famed
                .is_none()
        );
        for (query, first) in [
            ("schip", "osm:node:2"),
            ("schiphol", "osm:node:2"),
            ("rijksmuseum", "osm:node:6"),
            ("rijksmusuem", "osm:node:6"),
            ("amstelv", "osm:node:8"),
        ] {
            let found = listed_ids(&LISTED, query, None, near);
            assert_eq!(found.first().map(String::as_str), Some(first), "{query}");
        }
        assert_eq!(
            listed_ids(&LISTED, "schoon", None, near),
            ["osm:node:3"],
            "a place of no known importance is not in the index"
        );
        assert!(
            listed_ids(&LISTED, "schip", Some("locality"), near).is_empty(),
            "a POI is out of a locality scope"
        );
    }

    #[test]
    fn a_near_street_goes_before_a_lesser_known_place_and_after_a_well_known_one() {
        let searcher = TextSearcher::open(&*LISTED).expect("searcher");
        let first = |query: &str| {
            let options = TextAutocompleteOptions {
                query: query.to_string(),
                limit: 10,
                layer: None,
                countries: Vec::new(),
                focus: Some(LISTED_CALLER),
                bbox: None,
            };
            let hits = suggest(&searcher, &searcher.places(), &options).expect("suggest");
            rank_places(&searcher, &options, hits, &Caller::default(), false)
                .expect("ranked")
                .first()
                .map(|hit| hit.record.id.clone())
        };
        assert_eq!(first("scha").as_deref(), Some("osm:way:31"));
        assert_eq!(first("schip").as_deref(), Some("osm:node:2"));
    }

    fn first_ranked(query: &str) -> Option<String> {
        let searcher = TextSearcher::open(&*LISTED).expect("searcher");
        let options = TextAutocompleteOptions {
            query: query.to_string(),
            limit: 10,
            layer: None,
            countries: Vec::new(),
            focus: Some(LISTED_CALLER),
            bbox: None,
        };
        let hits = suggest(&searcher, &searcher.places(), &options).expect("suggest");
        rank_places(&searcher, &options, hits, &Caller::default(), false)
            .expect("ranked")
            .first()
            .map(|hit| hit.record.id.clone())
    }

    #[test]
    fn the_town_named_as_typed_near_the_caller_goes_before_a_better_known_namesake() {
        assert_eq!(first_ranked("weesp").as_deref(), Some("osm:node:9"));
    }

    #[test]
    fn a_little_known_place_named_as_typed_near_the_caller_yields_to_a_well_known_namesake() {
        assert_eq!(first_ranked("leiden").as_deref(), Some("osm:node:21"));
    }

    #[test]
    fn a_world_famous_place_typed_in_part_goes_before_a_near_unknown_one() {
        assert_eq!(first_ranked("los a").as_deref(), Some("osm:node:11"));
    }

    #[test]
    fn a_known_village_next_to_the_caller_goes_before_a_town_as_known_farther_away() {
        assert_eq!(first_ranked("bail").as_deref(), Some("osm:node:17"));
    }

    #[test]
    fn a_namesake_near_the_caller_is_found_past_better_known_places_far_away() {
        let searcher = TextSearcher::open(&*LISTED).expect("searcher");
        let famed = searcher.famed.as_ref().expect("famed");
        let options = TextAutocompleteOptions {
            query: "oslo".to_string(),
            limit: 10,
            layer: None,
            countries: Vec::new(),
            focus: Some(LISTED_CALLER),
            bbox: None,
        };
        let found = searcher.famed_places(famed, &options, true).expect("famed");
        assert!(found.iter().any(|hit| hit.record.id == "osm:node:19"));
        assert_eq!(first_ranked("oslo").as_deref(), Some("osm:node:19"));
    }

    #[test]
    fn a_famous_place_typed_with_its_town_is_found() {
        assert_eq!(first_ranked("prado madrid").as_deref(), Some("osm:node:14"));
    }

    #[test]
    fn a_pack_without_the_fame_sections_ranks_no_famous_places() {
        let old = TextSearcher::open(&*UNLISTED).expect("searcher");
        assert!(old.prefix_lists.is_none());
        assert!(old.famed.is_none());
        let near = Some(LISTED_CALLER);
        for query in ["s", "sch", "schiphol"] {
            assert!(
                listed_ids(&UNLISTED, query, None, near).is_empty(),
                "{query}"
            );
            assert!(
                !listed_ids(&LISTED, query, None, near).is_empty(),
                "{query}"
            );
        }
    }

    #[test]
    fn answers_carry_a_confidence_only_from_a_calibrated_pack() {
        use crate::confidence::{FEATURES, Model};

        let temp_dir = TempDir::new("search-confidence");
        let mut writer = PackFixture::create(&temp_dir).expect("writer");
        for record in [
            address_record("osm:node:1", "10", "King Street", None, Some("M5V 1A1")),
            address_record("osm:node:2", "12", "King Street", None, Some("M5V 1A1")),
        ] {
            writer.add(&record.into(), None).expect("write");
        }
        writer
            .add(&street_record("osm:way:9", "King Street").into(), None)
            .expect("street");
        writer.finish().expect("finish");
        let search = |searcher: &TextSearcher, query: &str| {
            searcher
                .search(&TextSearchOptions::new(query, 5))
                .expect("search")
        };

        let searcher = TextSearcher::open(&temp_dir).expect("searcher");
        assert!(searcher.confidence_model().is_none());
        let hits = search(&searcher, "10 King Street");
        assert!(!hits.is_empty());
        assert!(hits.iter().all(|hit| hit.confidence.is_none()));

        let pack = pack::Reader::open(&temp_dir).expect("pack");
        let mut weights = [0.0; FEATURES];
        weights[0] = 1.0;
        Model::new(weights, std::collections::BTreeMap::new())
            .save(&pack)
            .expect("save");
        let searcher = TextSearcher::open(&temp_dir).expect("searcher");
        for query in ["10 King Street", "99 King Street"] {
            let hits = search(&searcher, query);
            assert!(!hits.is_empty(), "{query}");
            for hit in hits {
                let confidence = hit
                    .confidence
                    .expect("a calibrated Pack rates every answer to a numbered address");
                assert!((0.0..=1.0).contains(&confidence), "{query}: {confidence}");
            }
        }
        let hits = search(&searcher, "King");
        assert!(!hits.is_empty());
        assert!(hits.iter().all(|hit| hit.confidence.is_none()));
        let suggestions = searcher
            .autocomplete(&TextAutocompleteOptions::new("10 King St", 5))
            .expect("autocomplete");
        assert!(suggestions.iter().all(|hit| hit.confidence.is_some()));
        assert!(suggestions.iter().all(|hit| hit.features.prefix));

        let other = TempDir::new("search-confidence-other");
        let mut writer = PackFixture::create(&other).expect("writer");
        writer
            .add(&street_record("osm:way:9", "Queen Street").into(), None)
            .expect("street");
        writer.finish().expect("finish");
        let other_pack = pack::Reader::open(&other).expect("pack");
        std::fs::copy(
            confidence::Model::path(pack.path()),
            confidence::Model::path(other_pack.path()),
        )
        .expect("copy");
        assert!(TextSearcher::open(&other).is_err());
    }

    #[test]
    fn a_bounding_box_keeps_only_the_records_inside_it() {
        let searcher = TextSearcher::open(&*RANKING).expect("searcher");
        let bbox = BoundingBox {
            min_lon: -79.0,
            min_lat: 42.9,
            max_lon: -78.9965,
            max_lat: 43.1,
        };

        assert_eq!(
            top_ids(&searcher, "2 Birch Road").len(),
            2,
            "unboxed, both houses 2 answer"
        );
        assert_eq!(
            search_near(&searcher, "2 Birch Road", 5, None, Some(bbox)),
            ["osm:node:32"]
        );
        assert!(
            !search_near(&searcher, "5 Birch Road", 5, None, Some(bbox))
                .contains(&"osm:node:35".to_string()),
            "house 5 lies past the east edge, though its group's extent meets the box"
        );
        let suggestions = searcher
            .autocomplete(&TextAutocompleteOptions {
                bbox: Some(bbox),
                ..TextAutocompleteOptions::new("2 Birch", 5)
            })
            .expect("autocomplete");
        assert_eq!(hit_ids(&suggestions), ["osm:node:32"]);
    }

    #[test]
    fn french_retries_send_the_joined_suffix_to_the_parser() {
        for (suffix, joined) in [("quater", "6quater"), ("quinquies", "6quinquies")] {
            let written = format!("6 {suffix} Rue du Mont, Jouhe");
            let variant = number_reading::french_variant(&written, None, None).expect("retry");
            assert_eq!(
                clean_query(&variant.query),
                format!("{joined} Rue du Mont, Jouhe")
            );
        }
        assert_eq!(clean_query("6Broadway"), "6 Broadway");
    }

    #[test]
    fn a_confirmed_retry_replaces_stale_metadata_on_the_leading_hit() {
        let searcher = TextSearcher::open(&*RANKING).expect("searcher");
        let mut hits = searcher
            .search(&TextSearchOptions::new("77 Dunmore Avenue", 1))
            .expect("address search");
        let mut confirmed = hits[0].clone();
        assert_eq!(confirmed.record.id, "osm:node:17");
        assert_eq!(confirmed.matched.housenumber, Some(PartMatch::Matched));
        confirmed.confidence = None;
        hits[0].matched.housenumber = Some(PartMatch::Partial);
        hits[0].confidence = Some(0.5);

        assert_eq!(lead_with(hits, Some(confirmed.clone()), 1), [confirmed]);
    }

    #[test]
    fn geocode_filters_hits_ranked_beyond_the_requested_limit() {
        let searcher = TextSearcher::open(&*POSTCODES).expect("searcher");

        for limit in [1, 10] {
            let hit = searcher
                .geocode_address(&AddressGeocodeOptions {
                    postcode: Some("N7N 1A1".to_string()),
                    ..address_options("10 King Street", limit)
                })
                .expect("geocode")
                .map(|hit| hit.hit.record.id);
            assert_eq!(hit.as_deref(), Some("osm:node:199"), "limit {limit}");
        }
    }

    #[test]
    fn geocode_tries_expanded_variants_when_earlier_hits_fail_the_context() {
        let searcher = TextSearcher::open(&*AREAS).expect("searcher");

        assert_eq!(
            geocode(&searcher, "10 King St W", Some("Brampton"), None).as_deref(),
            Some("osm:node:1002")
        );
    }

    #[test]
    fn search_reports_queries_that_cannot_be_parsed() {
        let searcher = TextSearcher::open(&*BASICS).expect("searcher");

        let error = searcher
            .search(&TextSearchOptions::new("(", 5))
            .expect_err("unparseable query");
        assert!(matches!(error, Error::UnparsableQuery { .. }));
    }

    #[test]
    fn filters_hits_by_layer() {
        let searcher = TextSearcher::open(&*BASICS).expect("searcher");
        let hits = searcher
            .search(&TextSearchOptions {
                layer: Some("street".to_string()),
                ..TextSearchOptions::new("Dufferin Street", 10)
            })
            .expect("search");

        assert_eq!(hit_ids(&hits), ["osm:way:19"]);
        assert_eq!(hits[0].record.layer, "street");
    }

    #[test]
    fn a_typo_of_a_kind_of_place_names_it() {
        assert!(category_typo("pharmcy").is_some_and(|found| found.contains(&"amenity pharmacy")));
        assert!(category_typo("apoteek").is_some_and(|found| found.contains(&"amenity pharmacy")));
        assert_eq!(category_typo("ph"), None);
        assert_eq!(category_typo("pharmacy near"), None);
    }

    #[test]
    fn a_street_stands_in_only_for_a_house_number_no_record_has() {
        let searcher = TextSearcher::open(&*BASICS).expect("searcher");

        assert_eq!(top_ids(&searcher, "10 Bloor Street"), vec!["osm:node:41"]);
        assert_eq!(top_ids(&searcher, "99 Bloor St"), vec!["osm:way:49"]);
        assert_eq!(
            geocode(&searcher, "99 Bloor Street", None, None).as_deref(),
            Some("osm:way:49")
        );
        assert_eq!(
            geocode(&searcher, "99 Bloor Street", None, Some("M5V 1A1")),
            None
        );
    }

    #[test]
    fn a_street_with_its_ordinal_written_out_is_the_numbered_street() {
        let searcher = TextSearcher::open(&*NUMBERS).expect("searcher");

        assert_eq!(top_ids(&searcher, "350 Fifth Avenue"), ["osm:node:201"]);
        assert_eq!(top_ids(&searcher, "200 5th St"), ["osm:node:202"]);
        assert_eq!(
            geocode(&searcher, "350 Fifth Ave", None, None).as_deref(),
            Some("osm:node:201")
        );
    }

    #[test]
    fn an_abbreviated_street_type_ranks_the_street_of_that_type_first() {
        let searcher = TextSearcher::open(&*NUMBERS).expect("searcher");

        assert_eq!(top_ids(&searcher, "46 Highfield Tce")[0], "osm:node:402");
    }

    #[test]
    fn an_unconfirmed_neighbourhood_cannot_replace_the_stated_municipality() {
        let searcher = TextSearcher::open(&*AREAS).expect("searcher");
        let ask = |query: &str| {
            let options = TextSearchOptions::new(query, 1);
            searcher.search(&options).expect("search")
        };
        let found = ask("182 Pedro Street, Old Market, Maridale");
        assert_eq!(found[0].record.id, "osm:node:2041");
        assert_eq!(found[0].matched.locality, Some(PartMatch::Partial));
        let found = ask("184 Pedro Street, Old Market, Maridale");
        assert!(found.iter().all(|hit| hit.record.id != "osm:node:2042"));
    }

    #[test]
    fn neighbourhood_recovery_promotes_the_scored_address_once() {
        let searcher = TextSearcher::open(&*AREAS).expect("searcher");
        let options = TextSearchOptions::new("182 Pedro Street, Old Market, Maridale", 5);
        let recovered = searcher
            .address_with_unconfirmed_neighbourhood(&options, &[])
            .expect("recover address")
            .expect("address");
        let mut scored = recovered.clone();
        scored.matched.unit = Some(PartMatch::Unmatched);
        let mut other = recovered.clone();
        other.record.id = "osm:node:2042".to_owned();
        let mut hits = vec![other.clone(), scored.clone()];
        promote_neighbourhood(&mut hits, recovered.clone(), &[]);
        assert_eq!(hit_ids(&hits), ["osm:node:2041", "osm:node:2042"]);
        assert_eq!(hits[0].matched.unit, Some(PartMatch::Unmatched));

        scored.matched.region = Some(PartMatch::Unmatched);
        scored.matched.postcode = Some(PartMatch::Unmatched);
        let mut hits = vec![other, scored];
        let verified = recovered.matched;
        promote_neighbourhood(&mut hits, recovered, &[]);
        hits.retain(|hit| respects_stated_places(hit, &[]));
        assert_eq!(hit_ids(&hits), ["osm:node:2041", "osm:node:2042"]);
        assert_eq!(hits[0].matched, verified);
    }

    #[test]
    fn geocoding_no_number_names_no_house() {
        let searcher = TextSearcher::open(&*NUMBERS).expect("searcher");

        assert_eq!(top_ids(&searcher, "Elizabeth Lane")[0], "osm:node:901");
        assert_eq!(geocode(&searcher, "Elizabeth Lane", None, None), None);
    }

    #[test]
    fn a_house_number_needs_its_street_not_a_name() {
        let searcher = TextSearcher::open(&*PLACES).expect("searcher");

        assert_eq!(top_ids(&searcher, "300 Spadina Ave"), vec!["osm:node:1202"]);
        assert_eq!(
            top_ids(&searcher.places(), "Spadina Dental")[0],
            "osm:node:1201"
        );
        assert_eq!(
            top_ids(&searcher, "300 St Clair Ave W"),
            vec!["osm:node:1201"],
            "the dentist's address is its street's"
        );
    }

    #[test]
    fn searches_written_house_numbers_then_the_number_they_start_with() {
        let searcher = TextSearcher::open(&*NUMBERS).expect("searcher");

        assert_eq!(
            top_ids(&searcher, "1384 1/2 Dundas St E")[0],
            "osm:node:1001"
        );
        assert_eq!(
            top_ids(&searcher, "993.5 Bloor St W"),
            vec!["osm:node:1003"]
        );
        assert_eq!(top_ids(&searcher, "100 Highway 7")[0], "osm:node:1004");
        assert_eq!(
            top_ids(&searcher, "8 The Donway E, Unit-B"),
            vec!["osm:node:1006"]
        );
    }

    #[test]
    fn a_house_number_states_the_same_digits_with_its_words_abbreviated() {
        let fit =
            |sought: &str, stated: &str| number_fit(&number_runs(sought), &number_runs(stated));
        for stated in ["81 к1", "81к1", "81 к 1", "81к 1"] {
            assert_eq!(fit("81 к1", stated), Some(NumberFit::Stated), "{stated}");
        }
        for (sought, stated) in [
            ("81 корпус 1", "81 к1"),
            ("81 корп 1", "81 к1"),
            ("12 к2 строение 1", "12 к2 с1"),
            ("5 bldg 2", "5 building 2"),
        ] {
            assert_eq!(
                fit(sought, stated),
                Some(NumberFit::Abbreviated),
                "{sought}"
            );
        }
        for (sought, stated) in [
            ("81 к1", "81 к2"),
            ("81 с1", "13 с1"),
            ("81 xyz 1", "81 к1"),
            ("81 к1", "81 к1 с1"),
            ("12 10", "1210"),
            ("81к1", "81"),
        ] {
            assert_eq!(fit(sought, stated), None, "{sought} {stated}");
        }
    }

    #[test]
    fn finds_a_building_written_after_its_plot_number() {
        let searcher = TextSearcher::open(&*NUMBERS).expect("searcher");

        for reading in [
            "81/house_number к1/house_number улица/street вавилова/street москва/locality",
            "81к1/house_number улица/street вавилова/street москва/locality",
            "81/house_number к/house_number 1/house_number улица/street вавилова/street",
            "81/house_number корпус/house_number 1/house_number улица/street вавилова/street",
            "81/house_number корп/house_number 1/house_number улица/street вавилова/street",
        ] {
            assert_eq!(answer(&searcher, reading)[0], "osm:node:1102", "{reading}");
        }
        assert_eq!(
            answer(
                &searcher,
                "81/house_number корпус/house_number 2/house_number улица/street вавилова/street"
            )[0],
            "osm:node:1103"
        );
        let either = reading_plan(
            &searcher,
            "85/house_number сооружение/house_number 1/house_number улица/street вавилова/street",
        );
        assert!(
            answer_plan(&searcher, &either)
                .iter()
                .all(|hit| !hit.signals.house_level)
        );
        assert_eq!(
            answer(
                &searcher,
                "81/house_number к2/house_number улица/street вавилова/street"
            )[0],
            "osm:node:1103"
        );
        assert_eq!(
            answer(&searcher, "81/house_number улица/street вавилова/street")[0],
            "osm:node:1101"
        );
        let missing = reading_plan(
            &searcher,
            "81/house_number к7/house_number улица/street вавилова/street",
        );
        assert!(
            answer_plan(&searcher, &missing)
                .iter()
                .all(|hit| !hit.signals.house_level)
        );
        let plot = missing.with_base_house_number().expect("plot");
        assert_eq!(answer_plan(&searcher, &plot)[0].record.id, "osm:node:1101");
    }

    #[test]
    fn finds_each_address_of_a_street_group_by_its_number_and_unit() {
        let searcher = TextSearcher::open(&*NUMBERS).expect("searcher");

        assert_eq!(top_ids(&searcher, "7 Spruce Street"), vec!["osm:node:1306"]);
        assert_eq!(
            top_ids(&searcher, "11 Spruce Street"),
            vec!["osm:node:1307"]
        );
        assert_eq!(
            top_ids(&searcher, "5a Spruce Street"),
            vec!["osm:node:1305"]
        );
        assert_eq!(
            top_ids(&searcher, "5 Spruce Street, Oakville"),
            vec!["osm:node:1320"]
        );
        let toronto = top_ids(&searcher, "Unit 2 5 Spruce Street, Toronto");
        assert_eq!(toronto[0], "osm:node:1304", "the stated unit ranks first");
        assert_eq!(toronto.len(), 2);
        let autocomplete = searcher
            .autocomplete(&TextAutocompleteOptions::new("13 spruce", 5))
            .expect("autocomplete");
        assert_eq!(hit_ids(&autocomplete), vec!["osm:node:1308"]);
    }

    #[test]
    fn a_locality_run_is_read_as_the_places_named_in_it() {
        let searcher = TextSearcher::open(&*AREAS).expect("searcher");

        assert_eq!(
            answer(
                &searcher,
                "dorfbahnstrasse/street 15/house_number serfaus/locality serfaus/locality fiss/locality ladis/locality"
            ),
            ["osm:node:10010"]
        );
        assert_eq!(
            answer(
                &searcher,
                "10/house_number eden/street road/street mount/locality eden/locality dunedin/locality"
            ),
            ["osm:node:10013"]
        );
    }

    #[test]
    fn of_streets_a_key_cannot_tell_apart_the_one_the_query_names_answers() {
        let searcher = TextSearcher::open(&*STRUCTURED).expect("searcher");
        assert_eq!(
            structured_answer(&searcher, "Mobilheimplatz B XI 19, Sankt Andrä am Zicksee"),
            (vec!["osm:node:202".to_string()], true)
        );
    }

    #[test]
    fn a_named_place_answers_only_in_the_asked_countries() {
        let searcher = TextSearcher::open(&*SCOPES).expect("searcher");
        let hits = searcher
            .search(&TextSearchOptions {
                countries: vec!["BE".to_owned()],
                ..TextSearchOptions::new("Lindon", 5)
            })
            .expect("search");
        assert_eq!(hit_ids(&hits), ["osm:node:9202"]);
    }

    #[test]
    fn a_numbered_query_asked_for_streets_answers_only_streets() {
        let searcher = TextSearcher::open(&*SCOPES).expect("searcher");
        let hits = searcher
            .search(&TextSearchOptions {
                layer: Some("street".to_owned()),
                countries: vec!["BE".to_owned()],
                ..TextSearchOptions::new("12 Maple Street", 5)
            })
            .expect("search");
        assert_eq!(hit_ids(&hits), ["osm:way:91021"]);
    }
}

mod plan;
use plan::{
    ContextPart, HouseNumber, NumberFit, NumberForms, QueryPlan, Word, number_fit, number_runs,
    unit_in,
};

mod queries;

impl TextSearcher {
    fn queries(&self) -> queries::Queries<'_> {
        queries::Queries {
            fields: &self.fields,
            context: &self.context,
            reader: &self.reader,
            tagger: &self.tagger,
            pack: &self.pack,
            parcel_statistics: &self.parcel_statistics,
            places: self.places,
            columns: &self.columns,
            blocks: &self.blocks,
            near_words: &self.near_words,
            area_words: &self.area_words,
            token_totals: &self.token_totals,
        }
    }
}

fn names_of(pack: &pack::Reader, record_id: RowIndex, name: &str) -> Result<Vec<String>> {
    let alt_names = reach::alt_names(pack, record_id)?;
    Ok(std::iter::once(name)
        .chain(pack.language_names(record_id))
        .chain(alt_names.iter().map(String::as_str))
        .filter_map(search_key)
        .collect())
}

fn importance(pack: &pack::Reader, record_id: RowIndex) -> Result<u8> {
    Ok(pack
        .records()
        .prominence(record_id)?
        .map_or(0, |prominence| prominence.importance))
}

fn plan_ranking(
    plan: &QueryPlan,
    query_words: &QueryWords,
    focus: Option<[f64; 2]>,
    postcode: QueryPostcode,
) -> Ranking {
    let number = plan.house_number.as_ref();
    Ranking {
        fame_first: false,
        enough: None,
        regional: false,
        query_words: query_words.clone(),
        house_number: number.and_then(HouseNumber::plain),
        number_texts: number
            .map(|number| number.forms.stated.clone())
            .unwrap_or_default(),
        abbreviated_numbers: number
            .map(|number| number.forms.abbreviated.clone())
            .unwrap_or_default(),
        flat_text: number
            .zip(plan.unit.as_deref())
            .map(|(number, unit)| number.flat_text(unit)),
        unit: plan.unit.clone().or_else(|| {
            let number = number.filter(|number| number.short.is_none())?;
            Some(number.text.split_once(' ')?.0.to_string())
        }),
        numbered: plan.house_number.is_some(),
        postcode,
        focus,
        near_first: false,
        typed_words: 0,
        whole_last: None,
        sought: plan
            .subject
            .iter()
            .map(|word| Word {
                text: word.text.clone(),
                corrected: word.corrected.clone(),
            })
            .chain(plan.unplaced.iter().cloned())
            .collect(),
    }
}

mod postcodes;

impl TextSearcher {
    pub fn postcode_reading(
        &self,
        options: &TextAutocompleteOptions,
    ) -> Result<Vec<TextSearchHit>> {
        self.postcodes().postcode_reading(options)
    }

    pub fn postcode_record_id(
        &self,
        postcode: &str,
        country: Option<&str>,
    ) -> Result<Option<String>> {
        self.postcodes().postcode_record_id(postcode, country)
    }

    fn postcodes(&self) -> postcodes::Postcodes<'_> {
        postcodes::Postcodes {
            queries: self.queries(),
            spatial: &self.spatial,
            columns: &self.columns,
        }
    }
}

mod judging;

impl TextSearcher {
    fn judging(&self) -> judging::Judging<'_> {
        judging::Judging {
            postcodes: self.postcodes(),
        }
    }
}

use judging::{Judged, Parts, RecordAreas, Standing, StatedArea, StatedNames, StatedPlaces};

mod documents;

impl TextSearcher {
    fn documents(&self) -> documents::Documents<'_> {
        documents::Documents {
            queries: self.queries(),
            pack: &self.pack,
            columns: &self.columns,
            spatial: &self.spatial,
            segments: &self.segments,
        }
    }
}

fn joint_score(tagger: &LatticeTagger, explanation: &Explanation, parts: &Parts) -> Option<f32> {
    let dictionaries = tagger.dictionaries();
    tagger.explain(explanation, |word| {
        parts.labels(word, |word| {
            dictionaries
                .regions(word)
                .into_iter()
                .map(RowIndex::from)
                .collect()
        })
    })
}

mod structured_search;

impl TextSearcher {
    fn structured_search(&self) -> structured_search::StructuredSearch<'_> {
        structured_search::StructuredSearch {
            documents: self.documents(),
            judging: self.judging(),
        }
    }
}

fn street_keys_of_context(tagger: &LatticeTagger, words: &[String]) -> Vec<String> {
    street_keys_of(words, &|word| tagger.dictionaries().describes_street(word))
}

fn rate(confidence: Option<&confidence::Model>, hits: &mut [TextSearchHit], numbered: Numbered) {
    for index in 0..hits.len() {
        let next = hits.get(index + 1).map(|next| next.score);
        let hit = &mut hits[index];
        hit.features.lower_rank = index > 0;
        hit.features.margin = match next {
            None => 1.0,
            Some(_) if hit.score <= 0.0 => 0.0,
            Some(next) => ((hit.score - next) / hit.score).clamp(0.0, 1.0),
        };
        hit.features.accuracy = hit
            .record
            .point
            .map(|point| Accuracy::of(point.precision, &hit.record.source));
        hit.confidence = confidence
            .as_ref()
            .and_then(|model| match (hit.fallback, numbered) {
                (true, _) => Some(0.0),
                (false, Numbered::Yes) if !places_contradicted(hit.matched) => {
                    Some(model.rate(&hit.features))
                }
                (false, _) => None,
            });
    }
}

fn one_per_item(pack: &pack::Reader, hits: &mut Vec<TextSearchHit>, limit: usize) -> Result<()> {
    let records = pack.records();
    let mut at = HashMap::new();
    let mut kept = Vec::<TextSearchHit>::with_capacity(hits.len());
    for hit in hits.drain(..) {
        let Some(item) = records.wikidata(hit.record_id)? else {
            kept.push(hit);
            continue;
        };
        if let Some(&held) = at.get(&item) {
            let place: &mut TextSearchHit = &mut kept[held];
            if place.record.layer == hit.record.layer
                && place.record.layer != Layer::Poi.as_str()
                && place.record.bbox.is_none()
                && hit.record.bbox.is_some()
            {
                *place = hit;
            }
        } else {
            at.insert(item, kept.len());
            kept.push(hit);
        }
    }
    kept.truncate(limit);
    *hits = kept;
    Ok(())
}

mod completion;

impl TextSearcher {
    pub fn place_in_area(&self, options: &TextAutocompleteOptions) -> Result<Vec<TextSearchHit>> {
        self.completion().place_in_area(options)
    }

    pub fn short_named(&self, options: &TextAutocompleteOptions) -> Result<Vec<TextSearchHit>> {
        self.completion().short_named(options)
    }

    pub(crate) fn in_scope(
        &self,
        options: &TextAutocompleteOptions,
        hit: &TextSearchHit,
    ) -> Result<bool> {
        in_scope(&self.pack, options, hit)
    }

    fn completion(&self) -> completion::Autocomplete<'_> {
        completion::Autocomplete {
            documents: self.documents(),
            confidence: self.confidence.as_ref(),
            prefix_lists: self.prefix_lists.as_deref(),
        }
    }
}

fn in_scope(
    pack: &pack::Reader,
    options: &TextAutocompleteOptions,
    hit: &TextSearchHit,
) -> Result<bool> {
    let layer = options.layer.as_deref().map(str::trim).unwrap_or_default();
    if !layer.is_empty() && layer != hit.record.layer {
        return Ok(false);
    }
    if !Filters::new(None, &[], options.bbox).admit(hit) {
        return Ok(false);
    }
    let wanted = options
        .countries
        .iter()
        .map(|country| country.trim())
        .filter(|country| !country.is_empty())
        .collect::<Vec<_>>();
    if wanted.is_empty() {
        return Ok(true);
    }
    Ok(
        reach::country_of(pack, hit.record_id)?.is_some_and(|country| {
            wanted
                .iter()
                .any(|wanted| wanted.eq_ignore_ascii_case(country.as_str()))
        }),
    )
}

mod listing;

impl TextSearcher {
    fn listing(&self) -> listing::Listing<'_> {
        listing::Listing {
            queries: self.queries(),
            columns: &self.columns,
        }
    }
}

mod place_search;

impl TextSearcher {
    pub fn place_point(
        &self,
        words: &str,
        focus: Option<[f64; 2]>,
        prefix: bool,
    ) -> Result<PlacePoint> {
        self.place_search().place_point(words, focus, prefix)
    }

    pub(crate) fn qualified_pois(&self, options: &TextSearchOptions) -> Result<Vec<TextSearchHit>> {
        self.place_search().qualified_pois(options)
    }

    pub(crate) fn matches_poi_name(&self, hit: &TextSearchHit, query: &str) -> Result<bool> {
        self.place_search().matches_poi_name(hit, query)
    }

    fn place_search(&self) -> place_search::PlaceSearch<'_> {
        place_search::PlaceSearch {
            completion: self.completion(),
            judging: self.judging(),
        }
    }
}

mod readings;
use readings::{Parses, Readings, clean_query, readings, spelt, trim_plan};
