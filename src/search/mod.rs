use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    fmt, io,
    ops::{Bound, Range},
    path::Path,
    rc::Rc,
    sync::{Arc, OnceLock},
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
    categories::Kind,
    confidence::{Agreement, Features},
    context_postings::ContextPostings,
    pack::{self, Point, PointPrecision, RowIndex, Summary, record_store::ReadMemo},
    parse::{
        lattice::{
            self, Explanation, LabelSet, LatticeTagger, PlaceNesting, Tokens, automaton_builder,
            dictionary::{Dictionaries, Field as NameField, designates_unit},
            dictionary_key, glued_stem,
        },
        types::{Label, Tagged},
    },
    rank::{Ranker, Signals},
    record::labels,
    record::{AddressRecord, Layer, ObjectType, PlaceLayer, PoiRecord, Record},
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
    util::memo::Memo,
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
    budget: Budget,
    structured: Option<Arc<StructuredIndex>>,
    prefix_lists: Option<Arc<prefix_lists::PrefixLists>>,
    famed: Option<Arc<famed::Famed>>,
    segments: Arc<[(SegmentId, DocId, DocId)]>,
    token_totals: Arc<HashMap<Field, u64>>,
    blocks: Arc<near::Blocks>,
    near_words: Arc<Memo<NearWords, Arc<[String]>>>,
    marker_words: Arc<MarkerWords>,
    marked_numbers: Arc<Memo<String, Arc<[String]>>>,
    area_words: Arc<ReadMemo<RowIndex, Arc<[String]>>>,
    own_names: Arc<ReadMemo<RowIndex, Arc<[String]>>>,
    postcode_weights: Arc<ReadMemo<String, Arc<CountryWeights>>>,
    rank_names: Arc<ReadMemo<RowIndex, Arc<reach::RankNames>>>,
    place_table: Arc<pack::places::Reader>,
}

type CountryWeights = [(Option<CountryCode>, Score)];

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

    fn distance_m(&self, doc: DocId, [lon, lat]: [f64; 2]) -> Option<f64> {
        let [min_lon, min_lat, max_lon, max_lat] = self.extent(doc)?;
        Some(haversine_m(
            lon,
            lat,
            lon.clamp(dequantize(min_lon), dequantize(max_lon)),
            lat.clamp(dequantize(min_lat), dequantize(max_lat)),
        ))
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
    #[serde(skip)]
    pub(crate) placement: Placement,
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
pub const MAX_AUTOCOMPLETE_LIMIT: usize = 20;
const POSTCODE_RECORDS_READ: usize = 16;

pub(crate) const MIN_AUTOCOMPLETE_QUERY_CHARS: usize = 3;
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
const MAX_TOWN_TEXTS: usize = 8;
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
const MAX_PLACES_NAMED: usize = 4096;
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
            placement: Placement::Held,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct OfKinds<'a> {
    pub kinds: &'a [Kind],
    pub name: &'a str,
    pub around: Option<([f64; 2], f64)>,
    pub limit: usize,
}

impl TextSearcher {
    pub(crate) fn spatial(&self) -> &spatial_index::Reader {
        &self.spatial
    }

    pub fn open(pack_path: impl AsRef<Path>) -> Result<Self> {
        Self::from_pack(Arc::new(pack::Reader::open(pack_path)?))
    }

    pub fn from_pack(pack: Arc<pack::Reader>) -> Result<Self> {
        Self::with_models(pack, |pack| {
            Ok((confidence::Model::load(pack)?, Ranker::load(pack)?))
        })
    }

    pub(crate) fn unfitted(pack: Arc<pack::Reader>) -> Result<Self> {
        Self::with_models(pack, |_| Ok((None, None)))
    }

    fn with_models(
        pack: Arc<pack::Reader>,
        models: impl FnOnce(&pack::Reader) -> Result<(Option<confidence::Model>, Option<Ranker>)>,
    ) -> Result<Self> {
        let index = open_text_index(pack.container())?;
        let schema = index.schema();
        let fields = Fields::from_schema(&schema)?;
        let reader = index.reader()?;
        let context = Arc::new(ContextPostings::open(pack.container())?);
        context.check(&reader.searcher())?;
        let spatial = spatial_index::Reader::open(pack.container(), pack.records().clone())?;
        let place_table = Arc::new(pack::places::load(&pack)?);
        let tagger = Arc::new(
            LatticeTagger::from_container(pack.container())?.with_places(Arc::clone(&place_table)),
        );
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
        let marker_words = MarkerWords::read(&reader.searcher(), fields.address_number)?;
        let (confidence, ranker) = models(&pack)?;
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
            budget: Budget::DEFAULT,
            structured,
            prefix_lists,
            famed,
            segments: Arc::from(segments),
            blocks: Arc::new(blocks),
            near_words: Arc::default(),
            marker_words: Arc::new(marker_words),
            marked_numbers: Arc::default(),
            area_words: Arc::default(),
            own_names: Arc::default(),
            postcode_weights: Arc::default(),
            rank_names: Arc::default(),
            token_totals: Arc::new(token_totals),
            place_table,
        })
    }

    pub fn place_table(&self) -> &pack::places::Reader {
        &self.place_table
    }

    pub fn tagger(&self) -> &LatticeTagger {
        &self.tagger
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

    pub fn with_budget(mut self, budget: Budget) -> Self {
        self.budget = budget;
        self
    }

    pub fn set_ranker(&mut self, ranker: Option<Ranker>) {
        self.ranker = ranker;
    }

    pub(crate) fn take_ranker(&mut self) -> Option<Ranker> {
        self.ranker.take()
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

    pub fn request(&self) -> Request {
        Request::new(self.budget)
    }

    pub fn search(&self, options: &TextSearchOptions) -> Result<Vec<TextSearchHit>> {
        self.search_within(options, &self.request())
    }

    pub(crate) fn search_within(
        &self,
        options: &TextSearchOptions,
        request: &Request,
    ) -> Result<Vec<TextSearchHit>> {
        let mut hits = self.search_at(options, request)?;
        if !self.places {
            stated_country(&options.countries, &mut hits);
        }
        Ok(hits)
    }

    fn search_at(
        &self,
        options: &TextSearchOptions,
        request: &Request,
    ) -> Result<Vec<TextSearchHit>> {
        let asked = effective_limit(options.limit);
        let window;
        let options = if asked < CHOOSER_HITS {
            window = TextSearchOptions {
                limit: CHOOSER_HITS,
                ..options.clone()
            };
            &window
        } else {
            options
        };
        let mut hits = self.search_at_with(options, request)?;
        rate(self.confidence.as_ref(), &mut hits);
        hits.truncate(asked);
        Ok(hits)
    }

    pub(crate) fn place_only(
        &self,
        options: &TextSearchOptions,
        typing: bool,
        request: &Request,
    ) -> Result<Option<(Vec<TextSearchHit>, bool)>> {
        let limit = effective_limit(options.limit);
        let lookup = request.for_a_lookup();
        let Some((mut places, bare, plan)) = self.place_only_within(options, typing, &lookup)?
        else {
            return Ok(None);
        };
        self.stated_after(&mut places, &[plan], options, limit)?;
        if !self.places {
            stated_country(&options.countries, &mut places);
        }
        Ok(Some((places, bare)))
    }

    fn place_only_within(
        &self,
        options: &TextSearchOptions,
        typing: bool,
        request: &Request,
    ) -> Result<Option<(Vec<TextSearchHit>, bool, QueryPlan)>> {
        let limit = effective_limit(options.limit);
        let written = options.query.trim();
        if limit == 0 || written.is_empty() {
            return Ok(None);
        }
        let typing = typing
            && !options
                .query
                .ends_with(|end: char| end.is_whitespace() || end == ',');
        let query_text = clean_query(written);
        let Some((mut places, plan, bare)) = self.place_search(request).coarse(
            &query_text,
            &Filters::of(options),
            options.focus,
            limit,
            typing,
        )?
        else {
            return Ok(None);
        };
        self.present(&mut places, std::slice::from_ref(&plan), Numbered::No)?;
        Ok(Some((places, bare, plan)))
    }

    fn search_at_with(
        &self,
        options: &TextSearchOptions,
        request: &Request,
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
        let mut lead = Vec::new();
        if let Some((mut places, bare, plan)) = self.place_only_within(options, false, request)? {
            let below_town = places.first().is_some_and(|place| {
                matches!(
                    Layer::parse(&place.record.layer),
                    Some(Layer::Neighbourhood | Layer::Place)
                )
            });
            if !(bare || below_town) || places.len() >= limit {
                self.stated_after(&mut places, &[plan], options, limit)?;
                return Ok(places);
            }
            lead = places;
        }
        let named = self.place_search(request).places_by_name(
            query_text,
            &filters,
            options.focus,
            limit,
        )?;
        let variants = self.search_variants(
            query_text,
            &filters,
            options.focus,
            limit.saturating_add(1),
            Retrieval::Query,
            request,
        )?;
        let mut hits = self.order(
            variants.answers,
            named,
            variants.order.as_ref(),
            &variants.plans,
            options,
            variants
                .plans
                .iter()
                .any(|plan| plan.house_number.is_some()),
        )?;
        hits = self.with_fallback(
            hits,
            query_text,
            &[],
            &filters,
            options.focus,
            limit + 1,
            request,
        )?;
        one_per_item(&self.pack, &mut hits, limit)?;
        self.present(&mut hits, &variants.plans, variants.numbered)?;
        if !lead.is_empty() {
            hits.retain(|hit| !lead.iter().any(|held| held.record_id == hit.record_id));
            lead.extend(hits);
            lead.truncate(limit);
            hits = lead;
        }
        self.stated_after(&mut hits, &variants.plans, options, limit)?;
        Ok(hits)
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
        let request = Request::new(self.budget);
        let mut pooled = Vec::new();
        let mut hits = self
            .search_variants(
                query_text,
                &filters,
                options.focus,
                limit + 1,
                Retrieval::Pool(&mut pooled),
                &request,
            )?
            .answers
            .into_iter()
            .map(|answer| answer.hit)
            .collect::<Vec<_>>();
        hits.truncate(limit);
        Ok((hits, pooled))
    }

    pub fn count_of_kinds(&self, kinds: &[Kind]) -> Result<u64> {
        let searcher = self.reader.searcher();
        let mut count = 0;
        for kind in kinds {
            let mut fewest = None::<u64>;
            for term in kind.terms() {
                let docs = searcher.doc_freq(&Term::from_field_text(self.fields.kind, &term))?;
                fewest = Some(fewest.map_or(docs, |fewest| fewest.min(docs)));
            }
            count += fewest.unwrap_or_default();
        }
        Ok(count)
    }

    pub fn of_kinds(
        &self,
        OfKinds {
            kinds,
            name,
            around,
            limit,
        }: OfKinds<'_>,
        countries: &[String],
        bbox: Option<BoundingBox>,
        request: &Request,
    ) -> Result<Vec<TextSearchHit>> {
        let clauses = kinds
            .iter()
            .map(|kind| -> (Occur, Box<dyn Query>) {
                let tags = kind
                    .terms()
                    .map(|term| exact_term(self.fields.kind, &term))
                    .collect::<Vec<_>>();
                (Occur::Should, Box::new(BooleanQuery::intersection(tags)))
            })
            .collect::<Vec<_>>();
        if clauses.is_empty() {
            return Ok(Vec::new());
        }
        let mut query = vec![(
            Occur::Must,
            Box::new(BooleanQuery::new(clauses)) as Box<dyn Query>,
        )];
        query.extend(holding(self.fields.name_text, name));
        let filters = Filters::new(None, countries, bbox);
        query.extend(self.queries().scope_clauses(&filters));
        let query = BooleanQuery::new(query);
        let records = self.pack.records();
        let request = &request.for_a_lookup();
        let mut accept = |hit: &TextSearchHit| {
            Ok(hit.record.layer == Layer::Poi.as_str()
                && filters.admit(hit)
                && records.poi_is_of(hit.record_id, kinds)?)
        };
        match around {
            Some(around) => {
                self.documents()
                    .nearest_hits(&query, around, limit, request, &mut accept)
            }
            None => self.documents().ranked_hits(
                &query,
                &Ranking::default(),
                limit,
                request,
                &mut accept,
            ),
        }
    }

    pub(crate) fn nearest_holding(
        &self,
        words: &str,
        around: ([f64; 2], f64),
        limit: usize,
        (countries, bbox): (&[String], Option<BoundingBox>),
        request: &Request,
        accept: &mut impl FnMut(&TextSearchHit) -> Result<bool>,
    ) -> Result<Vec<TextSearchHit>> {
        let words = search_key(words).unwrap_or_default();
        let mut query = holding(self.fields.content_text, &words);
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let filters = Filters::new(None, countries, bbox);
        query.extend(self.queries().scope_clauses(&filters));
        let query = BooleanQuery::new(query);
        let mut accept = |hit: &TextSearchHit| Ok(filters.admit(hit) && accept(hit)?);
        self.documents()
            .nearest_hits(&query, around, limit, request, &mut accept)
    }

    pub(crate) fn names(&self, hit: &TextSearchHit) -> Result<Vec<String>> {
        self.pack.records().names(hit.record_id)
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
pub(crate) const TOWN_RADIUS_M: f64 = FOCUS_BANDS_M[2];

pub(crate) fn middle_of_a_town(bbox: BoundingBox) -> Option<[f64; 2]> {
    let middle = [
        f64::midpoint(bbox.min_lon, bbox.max_lon),
        f64::midpoint(bbox.min_lat, bbox.max_lat),
    ];
    let reach = haversine_m(middle[0], middle[1], bbox.max_lon, bbox.max_lat);
    (reach <= BIAS_RADIUS_M).then_some(middle)
}

fn bias_bounds(focus: [f64; 2]) -> BoundingBox {
    bounds_around(focus, BIAS_RADIUS_M)
}

fn bounds_around([lon, lat]: [f64; 2], radius_m: f64) -> BoundingBox {
    const METRES_PER_DEGREE: f64 = 110_000.0;
    let lat_span = radius_m / METRES_PER_DEGREE;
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

fn holding(field: Field, words: &str) -> Vec<(Occur, Box<dyn Query>)> {
    autocomplete_query_tokens(&expand_address_abbreviations(words))
        .iter()
        .map(|word| (Occur::Must, exact_term(field, word)))
        .collect()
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
    let address = &record.address;
    let flat = address
        .unit
        .as_deref()
        .zip(address.housenumber.as_deref())
        .map(|(unit, number)| format!("{unit} {number}"));
    [address.housenumber.clone(), flat]
        .into_iter()
        .flatten()
        .filter_map(|number| search_key(&number))
        .any(|stated| ranking.states_number(&stated))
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
    let named = if part == Label::Street {
        street_name(record)
    } else {
        area_layers(part)
            .iter()
            .any(|layer| layer.as_str() == record.layer)
            .then_some(record.name.as_str())?
    };
    let cover = SubjectCover::of(plan, named);
    let whole = cover
        .label
        .iter()
        .zip(&cover.covered)
        .all(|(word, covered)| {
            *covered
                || (part == Label::Street
                    && dictionaries.is_street_type(word)
                    && !dictionaries.is_direction(word))
        });
    let as_written = !plan.subject_part.1.0;
    Some(match (cover.written, cover.near) {
        (0, 0) => PartMatch::Unmatched,
        (written, _) if written == plan.subject.len() && whole && as_written => PartMatch::Matched,
        _ => PartMatch::Partial,
    })
}

pub(crate) fn street_name(record: &Summary) -> &str {
    if record.layer == Layer::Street.as_str() {
        record.name.as_str()
    } else {
        record.address.street.as_deref().unwrap_or_default()
    }
}

fn carries_asked_house(plan: &QueryPlan, marker: Option<&NumberMarker>, record: &Summary) -> bool {
    let Some(number) = &plan.house_number else {
        return false;
    };
    let carries_number = number_key(record).is_some_and(|stated| {
        number.forms.terms().any(|form| *form == stated)
            || marker.is_some_and(|marker| marker.numbers.contains(&stated))
    });
    let cover = SubjectCover::of(plan, street_name(record));
    carries_number && !plan.subject.is_empty() && cover.written + cover.near == plan.subject.len()
}

struct SubjectCover {
    label: Vec<String>,
    covered: Vec<bool>,
    written: usize,
    near: usize,
}

impl SubjectCover {
    fn of(plan: &QueryPlan, named: &str) -> Self {
        let label = search_key(named)
            .unwrap_or_default()
            .split_whitespace()
            .map(str::to_string)
            .collect::<Vec<_>>();
        let mut covered = vec![false; label.len()];
        let (mut written, mut near) = (0, 0);
        for word in &plan.subject {
            let forms = lattice::forms_both_ways(&word.text);
            let as_written =
                |label: &str| label == word.text || forms.iter().any(|form| form == label);
            let close = |label: &str| {
                word.corrected.as_deref() == Some(label)
                    || typo_distance(&word.text, label).is_some()
            };
            if let Some(at) = label.iter().position(|label| as_written(label)) {
                written += 1;
                covered[at] = true;
            } else if let Some(at) = label.iter().position(|label| close(label)) {
                near += 1;
                covered[at] = true;
            }
        }
        Self {
            label,
            covered,
            written,
            near,
        }
    }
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

struct Variants {
    query: String,
    answers: Vec<answer::Ranked>,
    numbered: Numbered,
    order: Option<names::NameOrder>,
    plans: Vec<QueryPlan>,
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

fn filter_by<T>(items: Vec<T>, keep: impl Fn(usize) -> bool) -> Vec<T> {
    items
        .into_iter()
        .enumerate()
        .filter(|(index, _)| keep(*index))
        .map(|(_, item)| item)
        .collect()
}

#[cfg(test)]
thread_local! {
    static LAST_STRUCTURED: Cell<bool> = const { Cell::new(false) };
    static TEXT_SEARCHES: Cell<usize> = const { Cell::new(0) };
    static READS_MARKED_NUMBERS: Cell<bool> = const { Cell::new(true) };
    static MARKER_LOOKUPS: Cell<usize> = const { Cell::new(0) };
    static MARKER_PROBES: Cell<usize> = const { Cell::new(0) };
    static PIPELINE_ENTRIES: Cell<usize> = const { Cell::new(0) };
    static FORM_READINGS: Cell<usize> = const { Cell::new(0) };
    static FORM_ANSWERS: Cell<usize> = const { Cell::new(0) };
}

const STRUCTURED_CANDIDATES: usize = 4_000;

fn segment_docs(docs: &[DocId], base: DocId, end: DocId) -> Vec<DocId> {
    let from = docs.partition_point(|doc| *doc < base);
    let to = docs.partition_point(|doc| *doc < end);
    docs[from..to].iter().map(|doc| doc - base).collect()
}

const STRUCTURED_READINGS: usize = 5;
const STRUCTURED_SPOTS: usize = 8;
const CHOOSER_HITS: usize = 10;
const SPOT_POINTS: usize = 256;
const STREET_DISK_M: f64 = 100.0;
const EXTENT_READ: usize = 4_000;
const MATCH_CELLS: usize = 1_024;
const MATCHED_STREETS: usize = 16;
const SPOT_M: f64 = 200.0;
const STREET_CELLS: usize = 64;

struct StructuredContext<'a, 'b> {
    structured: Option<&'a StructuredIndex>,
    readings: &'a [Reading],
    stated: &'a [StatedPlaces],
    search: &'a Search<'b>,
    request: &'a Request,
    from: usize,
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
const FORM_STREET: u8 = 3;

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

const MAX_EXPLAINED: usize = 64;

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
    postal: Option<String>,
}

#[derive(Debug, Default)]
struct PostcodeWeights {
    terms: HashMap<String, Arc<CountryWeights>>,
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
    areas: Option<Arc<OnceLock<Vec<PostcodeArea>>>>,
}

#[derive(Debug, Clone)]
struct PostcodeArea {
    points: Vec<[f64; 2]>,
    members: Vec<RowIndex>,
    spread_m: f64,
    reach_m: OnceLock<f64>,
}

impl PostcodeArea {
    fn new(points: Vec<[f64; 2]>, members: Vec<RowIndex>) -> Self {
        let count = points.len() as f64;
        let lon = points.iter().map(|[lon, _]| lon).sum::<f64>() / count;
        let lat = points.iter().map(|[_, lat]| lat).sum::<f64>() / count;
        let spread_m = points
            .iter()
            .map(|[point_lon, point_lat]| haversine_m(lon, lat, *point_lon, *point_lat))
            .fold(POSTCODE_AREA_REACH_FLOOR_M, f64::max);
        Self {
            points,
            members,
            spread_m,
            reach_m: OnceLock::new(),
        }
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
            areas: None,
            explicit: false,
        }
    }

    fn placed(self) -> Self {
        Self {
            areas: (!self.forms.is_empty()).then(Arc::default),
            ..self
        }
    }

    fn known_areas(&self) -> &[PostcodeArea] {
        self.areas
            .as_ref()
            .and_then(|areas| areas.get())
            .map_or(&[], Vec::as_slice)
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
        self.known_areas()
            .iter()
            .map(|area| area.distance_m(lon, lat))
            .min_by(f64::total_cmp)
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
    request: &Request,
) -> Result<Vec<TextSearchHit>> {
    if !reach::ranks(options) {
        return Ok(hits);
    }
    let lookup = request.for_a_lookup();
    let famous = match searcher.completion(&lookup).listed_places(options)? {
        Some(listed) => listed,
        None => match &searcher.famed {
            Some(famed) => {
                let how = if read {
                    famed::Lookup::InOrder
                } else if explained(&options.query, &hits, LastWord::MayBeBegun) {
                    famed::Lookup::AsWritten
                } else {
                    famed::Lookup::Forgiving
                };
                searcher.famed_places(famed, options, how, &lookup)?
            }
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
    typed: &TypedPlaces<'_>,
) -> Result<Vec<TextSearchHit>> {
    let hits = suggest_expanded(addresses, places, options, typed)?;
    addresses.with_marked_completions(options, hits, typed.request())
}

fn suggest_expanded(
    addresses: &TextSearcher,
    places: &TextSearcher,
    options: &TextAutocompleteOptions,
    typed: &TypedPlaces<'_>,
) -> Result<Vec<TextSearchHit>> {
    let hits = suggest_written(addresses, places, options, typed)?;
    if !hits.is_empty() {
        return Ok(hits);
    }
    for query in addresses.abbreviation_texts(&options.query)? {
        let full = TextAutocompleteOptions {
            query,
            ..options.clone()
        };
        let typed = addresses.typed_places(&full.query, &full.countries, typed.request())?;
        let found = suggest_written(addresses, places, &full, &typed)?;
        if !found.is_empty() {
            return Ok(found);
        }
    }
    Ok(hits)
}

fn suggest_written(
    addresses: &TextSearcher,
    places: &TextSearcher,
    options: &TextAutocompleteOptions,
    typed: &TypedPlaces<'_>,
) -> Result<Vec<TextSearchHit>> {
    let hits = suggest_typed(addresses, places, options, typed)?;
    if !hits.is_empty() || options.query.ends_with(char::is_whitespace) {
        return Ok(hits);
    }
    let Some((before, last)) = options.query.trim_end().rsplit_once(char::is_whitespace) else {
        return Ok(hits);
    };
    let Some(begun) = search_key(last).filter(|begun| begun.chars().count() <= SHORT_LAST_WORD)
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
    let shorter_places =
        addresses.typed_places(&shorter.query, &shorter.countries, typed.request())?;
    let mut found = suggest_typed(addresses, places, &shorter, &shorter_places)?;
    found.retain(|hit| {
        label_words(&hit.record)
            .iter()
            .any(|word| word.starts_with(begun.as_str()))
    });
    for hit in &mut found {
        hit.highlights = typed_highlights(&options.query, &hit.record.label);
    }
    Ok(found)
}

#[cfg(test)]
pub(crate) fn suggest_text(
    addresses: &TextSearcher,
    places: &TextSearcher,
    options: &TextAutocompleteOptions,
) -> Result<Vec<TextSearchHit>> {
    let request = addresses.request();
    let typed = addresses.typed_places(&options.query, &options.countries, &request)?;
    suggest(addresses, places, options, &typed)
}

fn suggest_typed(
    addresses: &TextSearcher,
    places: &TextSearcher,
    options: &TextAutocompleteOptions,
    typed: &TypedPlaces<'_>,
) -> Result<Vec<TextSearchHit>> {
    if options.layer.as_deref() == Some(Layer::Poi.as_str()) {
        return places.autocomplete(options, typed);
    }
    let request = typed.request();
    if addresses
        .completion(request)
        .numbered_completion_focus(options)
        .is_some()
    {
        return addresses.autocomplete(options, typed);
    }
    let directional = addresses
        .completion(request)
        .qualified_directional_completion(options)?;
    if !directional.is_empty() {
        return Ok(directional);
    }
    let tier = |completion, only_near: bool| -> Result<Vec<TextSearchHit>> {
        let mut addresses = addresses
            .completion(request)
            .autocomplete_as(options, completion)?;
        let mut places = places
            .completion(request)
            .autocomplete_as(options, completion)?;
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
        let prefix = !typed.has_region()
            && mixed.first().is_some_and(|hit| {
                !hit.fallback
                    && hit.features.number == Some(true)
                    && completion::still_typing(&options.query)
                    && autocomplete_tokens(&options.query)
                        .last()
                        .is_some_and(|last| {
                            label_words(&hit.record)
                                .iter()
                                .any(|word| word.len() > last.len() && word.starts_with(last))
                        })
            });
        if prefix {
            return Ok(mixed);
        }
        let mut addressed = typed.addressed(options)?;
        if let Some(first) = addressed.first() {
            if first.matched.region == Some(PartMatch::Matched) {
                addressed.truncate(effective_autocomplete_limit(options.limit));
                return Ok(addressed);
            }
            for hit in mixed {
                if !hit.placement.is_outside()
                    && !hit.fallback
                    && !typed.placement(&hit)?.is_outside()
                {
                    push_new_record(&mut addressed, hit);
                }
            }
            addressed.truncate(effective_autocomplete_limit(options.limit));
            return Ok(addressed);
        }
        if mixed.iter().all(|hit| hit.fallback)
            || mixed
                .first()
                .is_some_and(|hit| hit.fallback && hit.record.layer == Layer::Street.as_str())
        {
            let houses = addresses.complete_address(options, typed)?;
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
                .autocomplete_address(options, true, typed)?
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
        let typed = addresses.typed_places(&normalized.query, &normalized.countries, request)?;
        return suggest(addresses, places, &normalized, &typed);
    }
    let addressed = typed.addressed(options)?;
    if addressed.is_empty() {
        addresses.complete_address(options, typed)
    } else {
        Ok(addressed)
    }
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

pub(crate) fn kind_typo(query: &str, may_be: impl Fn(&str) -> bool) -> Option<Vec<Kind>> {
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
        if fewest.is_some_and(|fewest| edits > fewest) || !may_be(candidate) {
            continue;
        }
        if fewest.is_none_or(|fewest| edits < fewest) {
            fewest = Some(edits);
            found.clear();
        }
        found.push(candidate);
    }
    let kinds = found
        .into_iter()
        .filter_map(crate::categories::of_query)
        .flatten()
        .collect::<std::collections::BTreeSet<_>>();
    (!kinds.is_empty()).then(|| crate::categories::without_narrower(&kinds))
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
            let is_near = |hit: &TextSearchHit| usize::from(hit.signals.focus_band) < BIAS_BANDS;
            let whole = tokens.join(" ");
            let one_is_called_so = mixed.iter().chain(&rest).any(|hit| {
                is_near(hit)
                    && name_words(&hit.record.name).is_some_and(|name| {
                        name == whole
                            || reach::is_place(&hit.record.layer)
                                && words_start_as(&name, &tokens, typos)
                    })
            });
            let yields_to_that_name = |hit: &TextSearchHit| {
                one_is_called_so
                    && hit.record.layer == Layer::Poi.as_str()
                    && name_holds_further_in(&hit.record.name, &tokens, typos)
            };
            rest.sort_by_cached_key(|hit| match usize::from(hit.signals.focus_band) {
                ..reach::LOCAL_BANDS if !yields_to_that_name(hit) => Around::Local,
                ..BIAS_BANDS => Around::Near,
                _ => Around::Far,
            });
        }
        mixed.extend(rest);
    }
    mixed.truncate(limit);
    mixed
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Around {
    Local,
    Near,
    Far,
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

pub(crate) fn without_kind_words(tokens: &[String]) -> Option<(Vec<String>, Vec<Kind>)> {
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

pub(crate) fn is_of_kinds(hit: &TextSearchHit, kinds: &[Kind]) -> bool {
    hit.record.category.as_deref().is_some_and(|category| {
        kinds
            .iter()
            .any(|kind| kind.is_of(category, &hit.record.tags))
    })
}

pub(crate) fn name_words(name: &str) -> Option<String> {
    search_key(name).map(|key| autocomplete_query_tokens(&key).join(" "))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LastWord {
    Whole,
    MayBeBegun,
}

pub(crate) fn explained<'h>(
    query: &str,
    hits: impl IntoIterator<Item = &'h TextSearchHit>,
    last_word: LastWord,
) -> bool {
    let typed = autocomplete_tokens(query);
    typed.len() > 1
        && hits.into_iter().filter(|hit| !hit.fallback).any(|hit| {
            let words = label_words(&hit.record);
            typed.iter().enumerate().all(|(at, typed_word)| {
                let last = at + 1 == typed.len();
                words.iter().any(|word| match last_word {
                    LastWord::Whole if last => typed_word == word,
                    _ => types_word(typed_word, word, last),
                })
            })
        })
}

pub(crate) fn name_has(name: &str, words: &str) -> bool {
    let (Some(name), Some(words)) = (name_words(name), name_words(words)) else {
        return false;
    };
    let mut words = words.split_whitespace().peekable();
    words.peek().is_some() && words.all(|word| name.split_whitespace().any(|own| own == word))
}

pub(crate) fn name_nearly_has(name: &str, words: &str) -> bool {
    let (Some(name), Some(words)) = (name_words(name), name_words(words)) else {
        return false;
    };
    let is_meant = |typed: &str, own: &str| own == typed || typo_distance(typed, own).is_some();
    let mut words = words.split_whitespace().peekable();
    words.peek().is_some()
        && words.all(|word| name.split_whitespace().any(|own| is_meant(word, own)))
}

pub(crate) fn name_starts_as(name: &str, words: &[String], typos: bool) -> bool {
    name_words(name).is_some_and(|name| words_start_as(&name, words, typos))
}

fn name_holds_further_in(name: &str, words: &[String], typos: bool) -> bool {
    name_words(name).is_some_and(|name| words_held_further_in(&name, words, typos))
}

fn words_held_further_in(name: &str, words: &[String], typos: bool) -> bool {
    !words_start_as(name, words, typos)
        && name
            .match_indices(' ')
            .any(|(at, space)| words_start_as(&name[at + space.len()..], words, typos))
}

fn words_start_as(name: &str, words: &[String], typos: bool) -> bool {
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

pub(crate) fn typed_width(text: &str) -> usize {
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
    pub around: bool,
    pub known_abroad: Option<[f64; 2]>,
    pub called_so: Option<[f64; 2]>,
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
pub(crate) use reach::{FAME_GROUP, KnownFrom, ReadAs, WEAK_ROW};

use at_least::AtLeast;
use bounded::{Bounded, Extent};
use estimate::{NEIGHBOUR_STREET_RADIUS_M, Neighbour};
use phrase_prefix::PhrasePrefix;
use rank_window::{
    FOCUS_BANDS_M, FameKeys, RankKey, Renown, document_country, document_records, focus_band,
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
pub(crate) mod test_corpus;

#[cfg(test)]
mod punctuation_tests;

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
        assert!(kinds.contains(&Kind::from("aeroway aerodrome")));
        assert_eq!(without_kind_words(&words("airport")), None);
        assert_eq!(without_kind_words(&words("jfk")), None);
    }

    static LISTED: LazyLock<TempDir> = LazyLock::new(|| corpus("search-listed", write_listed));

    static UNLISTED: LazyLock<TempDir> = LazyLock::new(|| {
        let dir = TempDir::new("search-unlisted");
        let mut writer = PackFixture::create(&dir).expect("writer");
        write_listed(&mut writer);
        writer
            .seal_with_streets_and_ids()
            .publish()
            .expect("publish");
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

    #[test]
    fn only_a_record_with_every_typed_word_explains_a_text() {
        for (street, town) in [
            ("Parklaan", "Groningen"),
            ("Station Road", "Birmingham"),
            ("Rue du Moulin", "Lausanne"),
            ("Storgata", "Tromsø"),
            ("Садовая улица", "Калуга"),
            ("Ερμού", "Θεσσαλονίκη"),
            ("Phố Huế", "Hà Nội"),
        ] {
            let summary = Summary {
                label: format!("{street}, {town}"),
                name: street.to_string(),
                ..street_summary()
            };
            let hit = TextSearchHit::of_record(1, summary);
            let marked = TextSearchHit {
                fallback: true,
                ..hit.clone()
            };
            for text in [
                format!("{street}, {town}"),
                format!("{town} {street}"),
                format!("{street} {}", town.to_lowercase()),
            ] {
                assert!(
                    explained(&text, std::slice::from_ref(&hit), LastWord::MayBeBegun),
                    "{text}"
                );
                assert!(
                    !explained(&text, std::slice::from_ref(&marked), LastWord::MayBeBegun),
                    "{text}"
                );
                assert!(!explained(&text, &[], LastWord::MayBeBegun), "{text}");
                assert!(!explained(
                    &format!("{text} bakery"),
                    std::slice::from_ref(&hit),
                    LastWord::MayBeBegun
                ));
            }
            let letters = town.chars().collect::<Vec<_>>();
            for cut in 1..=letters.len() {
                let begun = letters[..cut].iter().collect::<String>();
                let text = format!("{street}, {begun}");
                assert!(
                    explained(&text, std::slice::from_ref(&hit), LastWord::MayBeBegun),
                    "{text}"
                );
                assert_eq!(
                    explained(&text, std::slice::from_ref(&hit), LastWord::Whole),
                    cut == letters.len() || letters[cut - 1] == ' ' || letters[cut] == ' ',
                    "{text}"
                );
            }
            for slip in 1..letters.len() - 1 {
                let mut mistyped = letters.clone();
                mistyped.remove(slip);
                if mistyped[..] == letters[..mistyped.len()] || letters[slip] == ' ' {
                    continue;
                }
                let text = format!("{street}, {}", mistyped.iter().collect::<String>());
                assert!(
                    !explained(&text, std::slice::from_ref(&hit), LastWord::MayBeBegun),
                    "{text}"
                );
            }
            if !street.contains(' ') {
                assert!(
                    !explained(street, std::slice::from_ref(&hit), LastWord::MayBeBegun),
                    "{street}"
                );
            }
        }
    }

    #[test]
    fn a_short_form_at_the_end_of_a_text_may_still_be_a_word_begun() {
        for (street, short) in [
            ("Breed", "br"),
            ("Station Road", "rd"),
            ("Parkstraat", "str"),
            ("Church Street", "st"),
            ("Kraków", "kr"),
        ] {
            let summary = Summary {
                label: format!("HEMA, {street}"),
                name: "HEMA".to_string(),
                ..street_summary()
            };
            let hits = [TextSearchHit::of_record(1, summary)];
            let text = format!("Hema {short}");
            assert!(!explained(&text, &hits, LastWord::Whole), "{text}");
            let text = format!("Hema {}", street.to_lowercase());
            assert!(explained(&text, &hits, LastWord::Whole), "{text}");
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
        rank_places(
            &searcher,
            &options,
            Vec::new(),
            &Caller::default(),
            false,
            &searcher.request(),
        )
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
            let hits = suggest_text(&searcher, &searcher.places(), &options).expect("suggest");
            rank_places(
                &searcher,
                &options,
                hits,
                &Caller::default(),
                false,
                &searcher.request(),
            )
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
        let hits = suggest_text(&searcher, &searcher.places(), &options).expect("suggest");
        rank_places(
            &searcher,
            &options,
            hits,
            &Caller::default(),
            false,
            &searcher.request(),
        )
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
        let found = searcher
            .famed_places(
                famed,
                &options,
                famed::Lookup::Forgiving,
                &Request::new(Budget::DEFAULT),
            )
            .expect("famed");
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
            .autocomplete_text(&TextAutocompleteOptions::new("10 King St", 5))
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
    fn autocomplete_confidence_uses_the_judged_house_and_street_even_on_prefixes() {
        let searcher = TextSearcher::open(&*RANKING).expect("searcher");
        let mut seen = 0;
        for query in ["342 Prince Albert St", "342 Albert Street", "342 Albert St"] {
            let options = TextAutocompleteOptions::new(query, 5);
            let suggestions = searcher.autocomplete_text(&options).expect("autocomplete");
            for hit in suggestions {
                if hit.record.address.housenumber.as_deref() == Some("342") {
                    seen += 1;
                    assert_eq!(
                        hit.features.matched.housenumber,
                        Some(PartMatch::Matched),
                        "{query}"
                    );
                    assert!(hit.features.matched.street.is_some(), "{query}");
                }
            }
        }
        assert!(seen > 0);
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
            .autocomplete_text(&TextAutocompleteOptions {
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
    fn a_saint_in_a_street_name_keeps_the_house_across_spellings() {
        let searcher = TextSearcher::open(&*POSTCODES).expect("searcher");
        for (title, name, id) in [
            ("St", "Martin", "osm:node:38551"),
            ("Ste", "Marie", "osm:node:38552"),
        ] {
            for kind in ["Boulevard", "Bd"] {
                let address = format!("24 {kind} {title} {name}");
                let query = format!("{address} Belleville");
                let hits = top_ids_limited(&searcher, &query, 1);
                assert_eq!(hits, [id], "{query}");
                let fielded = searcher
                    .geocode_address(&AddressGeocodeOptions {
                        locality: Some("Belleville".to_owned()),
                        ..address_options(&address, 1)
                    })
                    .expect("fielded");
                assert_eq!(
                    fielded.map(|h| h.hit.record.id),
                    Some(id.to_owned()),
                    "{query}"
                );
            }
        }
    }

    #[test]
    fn requested_page_size_preserves_ranked_addresses() {
        let searcher = TextSearcher::open(&*POSTCODES).expect("searcher");
        for (street, code) in [("King Street", "N7N 1A1"), ("Church Street", "3902")] {
            for end in ["", code] {
                let query = format!("10 {street} {end}");
                let all = top_ids_limited(&searcher, &query, 50);
                assert!(!all.is_empty(), "{query}");
                for size in [1, 2, 3, 5, 9, 10, 11, 12, 13, 20, 49] {
                    let page = top_ids_limited(&searcher, &query, size);
                    assert_eq!(page, &all[..size.min(all.len())], "{query} at {size}");
                }
            }
        }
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
        assert!(
            kind_typo("pharmcy", |_| true)
                .is_some_and(|found| found.contains(&"amenity pharmacy".into()))
        );
        assert!(
            kind_typo("apoteek", |_| true)
                .is_some_and(|found| found.contains(&"amenity pharmacy".into()))
        );
        assert_eq!(kind_typo("pharmcy", |_| false), None);
        assert_eq!(kind_typo("ph", |_| true), None);
        assert_eq!(kind_typo("pharmacy near", |_| true), None);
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
    fn a_house_in_the_stated_town_is_kept_when_no_outline_holds_the_unconfirmed_detail() {
        let searcher = TextSearcher::open(&*AREAS).expect("searcher");
        let ask = |query: &str| {
            let options = TextSearchOptions::new(query, 1);
            searcher.search(&options).expect("search")
        };
        let found = ask("182 Pedro Street, Old Market, Maridale");
        assert_eq!(found[0].record.id, "osm:node:2041");
        assert_eq!(found[0].matched.locality, Some(PartMatch::Partial));
        let found = ask("184 Pedro Street, Old Market, Maridale");
        assert_eq!(found[0].record.id, "osm:node:2042");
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
    fn finds_a_block_whose_number_starts_with_a_word() {
        let searcher = TextSearcher::open(&*NUMBERS).expect("searcher");

        for query in [
            "жк. Илинден бл. 47",
            "ж.к. Илинден бл. 47, София",
            "бл. 47 ж.к. Илинден, София",
        ] {
            let hits = searcher
                .search(&TextSearchOptions::new(query, 1))
                .expect("search");
            assert_eq!(
                (hits[0].record.id.as_str(), hits[0].matched.housenumber),
                ("osm:node:1251", Some(PartMatch::Matched)),
                "{query}"
            );
        }
        assert_eq!(
            top_ids(&searcher, "ж.к. Илинден бл. 48, София")[0],
            "osm:node:1253"
        );
        assert_eq!(
            geocode(&searcher, "бл. 47 ж.к. Илинден", Some("София"), None).as_deref(),
            Some("osm:node:1251")
        );
    }

    #[test]
    fn a_stated_place_or_focus_outranks_the_word_before_the_number() {
        let searcher = TextSearcher::open(&*NUMBERS).expect("searcher");
        let first = |query: &str, focus: Option<[f64; 2]>| {
            let options = TextSearchOptions {
                focus,
                ..TextSearchOptions::new(query, 5)
            };
            let hits = searcher.search(&options).expect("search");
            hits.into_iter().next().expect("a hit").record.id
        };
        let johor_bahru = [103.74, 1.48];
        let kuala_lumpur = [101.69, 3.15];
        for query in [
            "No 20 Jalan Stesen",
            "Jalan Stesen No 20",
            "Jalan Stesen No20",
        ] {
            assert_eq!(first(query, Some(johor_bahru)), "osm:node:1256", "{query}");
            assert_eq!(first(query, Some(kuala_lumpur)), "osm:node:1255", "{query}");
            assert_eq!(first(query, None), "osm:node:1255", "{query}");
        }
        assert_eq!(
            first("20 Jalan Stesen", Some(kuala_lumpur)),
            "osm:node:1255"
        );
        assert_eq!(first("20 Jalan Stesen", None), "osm:node:1256");
    }

    #[test]
    fn finds_a_block_however_its_word_is_written() {
        let searcher = TextSearcher::open(&*NUMBERS).expect("searcher");
        for (query, expected) in [
            ("ж.к. Илинден блок 47, София", "osm:node:1251"),
            ("ж.к. Илинден, блок 47", "osm:node:1251"),
            ("ж.к. Илинден бл47", "osm:node:1251"),
            ("бл47 ж.к. Илинден, София", "osm:node:1251"),
            ("47 ж.к. Илинден, София", "osm:node:1251"),
            ("ж.к. Илинден бл. 48", "osm:node:1253"),
            ("Люлин 5 бл. 512", "osm:node:1257"),
            ("ж.к. Люлин 5, бл. 512, София", "osm:node:1257"),
        ] {
            let hits = searcher
                .search(&TextSearchOptions::new(query, 1))
                .expect("search");
            assert_eq!(
                (hits[0].record.id.as_str(), hits[0].matched.housenumber),
                (expected, Some(PartMatch::Matched)),
                "{query}"
            );
        }
    }

    #[test]
    fn a_number_marked_only_elsewhere_is_still_placed_between_its_neighbours() {
        let searcher = TextSearcher::open(&*NUMBERS).expect("searcher");
        assert_eq!(
            top_ids(&searcher, "Bayview Avenue No 14"),
            ["derived:estimate:14:osm:node:710:osm:node:711"]
        );
        assert_eq!(top_ids(&searcher, "Bayview Avenue No 20"), ["osm:node:711"]);
    }

    #[test]
    fn autocomplete_adds_the_house_stored_with_the_word_typed() {
        let searcher = TextSearcher::open(&*NUMBERS).expect("searcher");
        let places = searcher.places();
        for (query, focus, expected) in [
            (
                "No 20 Jalan St",
                None,
                &["osm:node:1255", "osm:node:1256"][..],
            ),
            (
                "No 20 Jalan St",
                Some([103.74, 1.48]),
                &["osm:node:1256", "osm:node:1255"],
            ),
            ("ж.к. Илинден бл47", None, &["osm:node:1251"]),
            ("ж.к. Илинден блок 47 Соф", None, &["osm:node:1251"]),
        ] {
            let options = TextAutocompleteOptions {
                focus,
                ..TextAutocompleteOptions::new(query, 5)
            };
            for hits in [
                searcher.autocomplete_text(&options).expect("autocomplete"),
                suggest_text(&searcher, &places, &options).expect("suggestions"),
            ] {
                assert_eq!(hit_ids(&hits), expected, "{query}");
                assert!(!hits[0].highlights.is_empty(), "{query}");
            }
        }
    }

    #[test]
    fn a_word_before_a_number_held_only_elsewhere_leaves_the_number_as_read() {
        let searcher = TextSearcher::open(&*NUMBERS).expect("searcher");

        for (query, expected) in [
            ("Bayview Avenue No 20", "osm:node:711"),
            ("Илинден бл. 47, Рилци", "osm:node:1254"),
        ] {
            let hits = searcher
                .search(&TextSearchOptions::new(query, 1))
                .expect("search");
            assert_eq!(
                (hits[0].record.id.as_str(), hits[0].matched.housenumber),
                (expected, Some(PartMatch::Matched)),
                "{query}"
            );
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
    fn finds_a_street_whose_type_is_abbreviated_with_a_hyphen() {
        let searcher = TextSearcher::open(&*NUMBERS).expect("searcher");

        for (query, expected) in [
            ("город москва, пр-кт ломоносовский, 18", "osm:node:1111"),
            ("москва, ломоносовский пр-кт, 18", "osm:node:1111"),
            ("пр-кт ломоносовский, 18", "osm:node:1111"),
            ("пр-кт.Ломоносовский 18, Москва", "osm:node:1111"),
            ("пр\u{2011}кт ломоносовский 18, Москва", "osm:node:1111"),
            ("пр\u{2013}кт ломоносовский 18, Москва", "osm:node:1111"),
            ("пр кт ломоносовский 18, Москва", "osm:node:1111"),
            ("пр-кт Мира 9", "osm:node:1127"),
            ("пр-кт Мира 9, Москва", "osm:node:1127"),
            ("город москва, б-р ореховый, 3", "osm:node:1113"),
            ("б-р ореховый 3", "osm:node:1113"),
            ("ореховый б-р 3", "osm:node:1113"),
        ] {
            assert_eq!(top_ids(&searcher, query)[0], expected, "{query}");
        }
    }

    #[test]
    fn finds_a_street_stored_with_its_type_abbreviated() {
        let searcher = TextSearcher::open(&*ABBREVIATED).expect("searcher");

        for (query, expected) in [
            ("пр-кт Победы 7", "osm:node:1121"),
            ("пр-кт Победы 7, Москва", "osm:node:1121"),
            ("пр-кт.Победы 7, Москва", "osm:node:1121"),
            ("пр\u{2011}кт Победы 7, Москва", "osm:node:1121"),
            ("пр\u{2013}кт Победы 7, Москва", "osm:node:1121"),
            ("пр кт Победы 7, Москва", "osm:node:1121"),
            ("проспект Победы 7, Москва", "osm:node:1121"),
            ("улица Победы 7, Москва", "osm:node:1122"),
            ("B-dul Decebal 5, București", "osm:node:1123"),
            ("Bulevardul Decebal 5, București", "osm:node:1123"),
            ("Strada Decebal 5, București", "osm:node:1124"),
            ("C/Le Corbusier 5, Madrid", "osm:node:1125"),
        ] {
            assert_eq!(
                top_ids(&searcher, query).first().map(String::as_str),
                Some(expected),
                "{query}"
            );
        }
        for (query, expected) in [
            ("пр-кт Победы", "osm:way:1131"),
            ("проспект Победы", "osm:way:1131"),
            ("пр-кт ломоносовский", "osm:way:1134"),
        ] {
            let hits = searcher
                .search(&TextSearchOptions {
                    layer: Some(Layer::Street.as_str().to_string()),
                    ..TextSearchOptions::new(query, 5)
                })
                .expect("search");
            assert_eq!(hit_ids(&hits)[0], expected, "{query}");
        }
    }

    #[test]
    fn completes_a_street_whose_type_is_abbreviated_with_a_hyphen() {
        let numbers = TextSearcher::open(&*NUMBERS).expect("searcher");
        let abbreviated = TextSearcher::open(&*ABBREVIATED).expect("searcher");
        for (searcher, query, expected) in [
            (&numbers, "б-р ореховый", "osm:way:1133"),
            (&numbers, "ореховый б-р", "osm:way:1133"),
            (&numbers, "бульвар ореховый", "osm:way:1133"),
            (&numbers, "ореховый бульвар", "osm:way:1133"),
            (&abbreviated, "пр-кт побед", "osm:way:1131"),
            (&abbreviated, "проспект побед", "osm:way:1131"),
        ] {
            let hits = suggest_text(searcher, searcher, &TextAutocompleteOptions::new(query, 5))
                .expect("autocomplete");
            assert_eq!(hit_ids(&hits).first(), Some(&expected), "{query}");
        }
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
            .autocomplete_text(&TextAutocompleteOptions::new("13 spruce", 5))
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

mod marked_number;
use marked_number::{MarkedRequest, MarkerFit, MarkerWords, NumberMarker, number_key};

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
            marker_words: &self.marker_words,
            marked_numbers: &self.marked_numbers,
            area_words: &self.area_words,
            own_names: &self.own_names,
            postcode_weights: &self.postcode_weights,
            token_totals: &self.token_totals,
            place_table: &self.place_table,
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
            let number =
                number.filter(|number| number.short.is_none() && number.marker.is_none())?;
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
            named_places: RefCell::default(),
        }
    }
}

use judging::{Judged, Parts, RecordAreas, Standing, StatedNames};

mod placement;
use placement::{Chain, Placement, Placer, Stand, StatedPlaces, Verdict};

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

#[inline]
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

impl TextSearchHit {
    fn linkage(&self) -> QueryMatch {
        if self.matched.is_empty() {
            self.features.matched
        } else {
            self.matched
        }
    }
}

pub(crate) fn confidence_eligible(hit: &TextSearchHit) -> bool {
    hit.features.numbered
        && !hit.fallback
        && !hit.placement.is_outside()
        && !places_contradicted(hit.linkage())
}

fn capture_margin(hits: &mut [TextSearchHit], numbered: Numbered) {
    for index in 0..hits.len() {
        let next = hits.get(index + 1).map(|next| next.score);
        let hit = &mut hits[index];
        hit.features.numbered = numbered == Numbered::Yes;
        hit.features.margin = match next {
            None => 1.0,
            Some(_) if hit.score <= 0.0 => 0.0,
            Some(next) => ((hit.score - next) / hit.score).clamp(0.0, 1.0),
        };
    }
}

fn rate(confidence: Option<&confidence::Model>, hits: &mut [TextSearchHit]) {
    for hit in hits.iter_mut().filter(|hit| hit.fallback) {
        hit.confidence = confidence.map(|_| 0.0);
    }
    if !hits.iter().any(|hit| hit.features.numbered) {
        return;
    }
    let houses = hits
        .iter()
        .map(|hit| crate::feature_properties::House::from_hit(&hit.record))
        .collect::<Vec<_>>();
    for index in 0..hits.len() {
        let (before, tail) = hits.split_at_mut(index);
        let (hit, after) = tail.split_first_mut().expect("index is in the result list");

        if !hit.features.numbered {
            continue;
        }
        let competitor = before
            .iter()
            .enumerate()
            .chain(after.iter().enumerate().map(|(i, h)| (index + 1 + i, h)))
            .find(|(at, other)| {
                hit.record_id != other.record_id
                    && !houses[index]
                        .as_ref()
                        .zip(houses[*at].as_ref())
                        .is_some_and(|(a, b)| a.is_same(b))
            })
            .map(|(_, other)| other);
        confidence::observe(hit, competitor);
        hit.features.lower_rank = index > 0;
        hit.features.accuracy = hit
            .record
            .point
            .map(|point| Accuracy::of(point.precision, &hit.record.source));
        if !hit.fallback {
            hit.confidence = confidence
                .filter(|_| confidence_eligible(hit))
                .map(|model| model.rate(&hit.features));
        }
    }
}

fn same_address(held: &TextSearchHit, hit: &TextSearchHit) -> bool {
    held.record.layer == Layer::Address.as_str()
        && held.record.layer == hit.record.layer
        && held.record.label == hit.record.label
}

fn one_per_item(pack: &pack::Reader, hits: &mut Vec<TextSearchHit>, limit: usize) -> Result<()> {
    let records = pack.records();
    let mut at = HashMap::new();
    let mut kept = Vec::<TextSearchHit>::with_capacity(hits.len());
    for hit in hits.drain(..) {
        let Some(item) = records.wikidata(hit.record_id)? else {
            if !kept.iter().any(|held| same_address(held, &hit)) {
                kept.push(hit);
            }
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
pub use completion::TypedPlaces;

impl TextSearcher {
    pub fn place_in_area(
        &self,
        options: &TextAutocompleteOptions,
        request: &Request,
    ) -> Result<Vec<TextSearchHit>> {
        self.completion(&request.for_a_lookup())
            .place_in_area(options, &self.judging())
    }

    pub fn short_named(
        &self,
        options: &TextAutocompleteOptions,
        request: &Request,
    ) -> Result<Vec<TextSearchHit>> {
        self.completion(&request.for_a_lookup())
            .short_named(options)
    }

    pub(crate) fn in_scope(
        &self,
        options: &TextAutocompleteOptions,
        hit: &TextSearchHit,
    ) -> Result<bool> {
        in_scope(&self.pack, options, hit)
    }

    fn completion<'a>(&'a self, request: &'a Request) -> completion::Autocomplete<'a> {
        completion::Autocomplete {
            documents: self.documents(),
            prefix_lists: self.prefix_lists.as_deref(),
            request,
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
pub(crate) use place_search::{OfPois, PoiNames};

impl TextSearcher {
    pub(crate) fn place_point(
        &self,
        words: &str,
        focus: Option<[f64; 2]>,
        poi: Option<OfPois>,
        typed: &TypedPlaces<'_>,
    ) -> Result<PlacePoint> {
        self.place_search(typed.request())
            .place_point(words, focus, poi, typed)
    }

    pub(crate) fn own_names(&self, record_id: RowIndex) -> Result<Arc<[String]>> {
        self.queries().own_names(record_id)
    }

    pub(crate) fn is_at_least_a(&self, sort: &str, hit: &TextSearchHit) -> Result<bool> {
        let place_type = self.pack.records().place_type(hit.record_id)?;
        let is_drawn = place_type
            .as_deref()
            .is_some_and(|sort| sort.starts_with(crate::record::ADMIN_LEVEL));
        let rank = if is_drawn && hit.record.layer == Layer::Locality.as_str() {
            self.pack.town_rank(hit.record_id)
        } else {
            place_type.as_deref().and_then(crate::record::place_rank)
        };
        Ok(rank.is_some_and(|rank| Some(rank) <= crate::record::place_rank(sort)))
    }

    pub(crate) fn qualified_pois(
        &self,
        options: &TextSearchOptions,
        named: PoiNames,
        request: &Request,
    ) -> Result<Vec<TextSearchHit>> {
        self.place_search(&request.for_a_lookup())
            .qualified_pois(options, named)
    }

    pub(crate) fn matches_poi_name(
        &self,
        hit: &TextSearchHit,
        query: &str,
        request: &Request,
    ) -> Result<bool> {
        self.place_search(&request.for_a_lookup())
            .matches_poi_name(hit, query)
    }

    fn place_search<'a>(&'a self, request: &'a Request) -> place_search::PlaceSearch<'a> {
        place_search::PlaceSearch {
            completion: self.completion(request),
            judging: self.judging(),
        }
    }
}

mod readings;
use readings::{
    FormKind, FormRequest, FormText, Parses, Reading, Readings, clean_query, form_texts, readings,
    spelt,
};

mod text_search;
use text_search::Retrieval;

mod answer;
use answer::StreetFit;

mod pool;
use answer::Precision;
use pool::{Attempt, Candidate, Offered, PlacedOutside, Pool, Pooled};

mod respelling;

mod request;
pub use request::{Budget, MAX_READS, MAX_SEARCHES, MAX_WALKED, Request};

mod fallback;

mod fields;

mod japanese;
use japanese::{JapaneseListed, JapaneseListing};
