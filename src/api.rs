use std::collections::{BTreeMap, HashMap};

use crate::error::{Error, Result};

pub use crate::feature_properties::{
    Accuracy, Address, AreaSource, Context, ContextArea, HierarchyArea, Highlight, PartMatch,
    QueryMatch, StreetParts,
};
use serde::Serialize;
use utoipa::ToSchema;

use crate::{
    country::CountryCode,
    licences::OSM_DATASET,
    pack::{
        LanguageNames, Reader, RowIndex, Summary, name_as, records, spatial_index,
        text_index::street_search_text,
    },
    record::{
        AccessPoint, AddressComponents, Brand, Contact, InterpolationAddressComponents, Layer,
        ObjectType, PlaceLayer, Record, RoadClass, chain::Covering, labels,
    },
    reverse::{self, MatchKind, ReverseResponse},
    search::TextSearchHit,
};

/// A GeoJSON FeatureCollection answering `/geocode`, `/places` or
/// `/autocomplete`.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct ForwardCollection {
    #[serde(rename = "type")]
    pub kind: FeatureCollectionType,
    /// The query, API version and the credits of the data sets the answer
    /// comes from.
    pub geocoding: ForwardGeocoding,
    pub features: Vec<ForwardFeature>,
    /// Searches that the typed text may become: a chain first, then a kind of
    /// place. `/autocomplete` offers them, a chain only when there is a `focus`
    /// or a `bbox` that reaches at most 50 km from its middle.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub searches: Vec<Search>,
}

/// A search offered beside the results while it is typed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct Search {
    #[serde(rename = "type")]
    pub lists: SearchType,
    /// The whole search, to send to `/places` as `q`.
    pub text: String,
}

/// What a search lists: the places of a `category`, such as pharmacies, or
/// the branches of a `chain`, such as Tim Hortons.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum SearchType {
    Category,
    Chain,
}

/// A GeoJSON FeatureCollection answering `/reverse`.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct ReverseCollection {
    #[serde(rename = "type")]
    pub kind: FeatureCollectionType,
    /// The queried point, API version and the credits of the data sets the
    /// answer comes from.
    pub geocoding: ReverseGeocoding,
    pub features: Vec<ReverseFeature>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
pub enum FeatureCollectionType {
    FeatureCollection,
}

/// API version. Changes only when a field is removed or changes meaning.
/// New optional fields keep the version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
pub enum Version {
    #[serde(rename = "1")]
    V1,
}

/// A data set an answer comes from and how its licence asks it to be
/// credited. OpenStreetMap is always first: every answer's areas and labels
/// come from it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct Attribution {
    /// Whom to credit, such as `© OpenStreetMap contributors`, or the data
    /// set's name when its licence asks for no credit or is not known.
    #[schema(example = "© OpenStreetMap contributors")]
    pub text: String,
    /// The licence's name, such as `ODbL 1.0` or `CC BY 4.0`. Absent when
    /// the data set's source states none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub licence: Option<String>,
    /// The licence's terms.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// The data set a result comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct Source {
    /// `osm`, or an imported data set such as `openaddresses:nz/countrywide`.
    #[schema(example = "osm")]
    pub dataset: String,
}

pub(crate) fn attribution<'a>(
    pack: &Reader,
    results: impl Iterator<Item = &'a Common>,
) -> Vec<Attribution> {
    let mut named = vec![OSM_DATASET];
    let mut zoned = false;
    for result in results {
        let dataset = result.source.dataset.as_str();
        if !named.contains(&dataset) {
            named.push(dataset);
        }
        zoned |= result.timezone.is_some();
    }
    let credit = |licence: crate::licences::Licence, dataset: &str| Attribution {
        text: licence.attribution.unwrap_or_else(|| dataset.to_string()),
        licence: Some(licence.name),
        url: licence.url,
    };
    named
        .into_iter()
        .map(|dataset| match pack.records().licence(dataset) {
            Some(licence) => credit(licence, dataset),
            None => Attribution {
                text: dataset.to_string(),
                licence: None,
                url: None,
            },
        })
        .chain(zoned.then(|| credit(crate::licences::timezones(), "timezones")))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct ForwardGeocoding {
    pub version: Version,
    /// Query as received, trimmed, with each run of whitespace collapsed to
    /// one space.
    pub query: String,
    pub attribution: Vec<Attribution>,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct ReverseGeocoding {
    pub version: Version,
    /// Queried point.
    pub point: LonLat,
    pub attribution: Vec<Attribution>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, ToSchema)]
pub struct LonLat {
    pub lon: f64,
    pub lat: f64,
}

/// One forward geocoding result.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct ForwardFeature {
    #[serde(rename = "type")]
    pub kind: FeatureType,
    pub geometry: Point,
    pub properties: ForwardProperties,
}

/// One reverse geocoding result: the address or street at the point, or an
/// area containing it.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct ReverseFeature {
    #[serde(rename = "type")]
    pub kind: FeatureType,
    pub geometry: Point,
    pub properties: ReverseProperties,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
pub enum FeatureType {
    Feature,
}

/// GeoJSON Point. `coordinates` is `[lon, lat]`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, ToSchema)]
pub struct Point {
    #[serde(rename = "type")]
    pub kind: PointType,
    pub coordinates: [f64; 2],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
pub enum PointType {
    Point,
}

/// Properties shared by forward and reverse results.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct Common {
    #[serde(skip)]
    pub(crate) tiger_range: Option<crate::pack::tiger::Range>,
    #[serde(skip)]
    pub(crate) tiger_block: Option<String>,
    #[serde(skip)]
    pub(crate) tiger_block_2010: Option<String>,
    #[serde(skip)]
    pub(crate) tiger_block_left: Option<String>,
    #[serde(skip)]
    pub(crate) tiger_block_right: Option<String>,
    /// Stable ID from the source data, such as `osm:node:123`. Store it to
    /// find the record again: it outlives a Pack rebuild.
    pub id: String,
    pub layer: Layer,
    pub accuracy: Accuracy,
    /// House number and street for an address (`12 King Street West`), or
    /// the name of a street, area or POI.
    pub name: String,
    /// ISO code of a result that is an area: on a country its ISO 3166-1
    /// alpha-2 code, on an area below it its ISO 3166-2 code, as
    /// `context` gives them. Absent on any other result, and on an area
    /// the source data gives no code.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(example = "MC")]
    pub code: Option<String>,
    /// One-line display label: `name` followed by its location. With
    /// `lang`, each part that names the result or one of its areas is that
    /// name in the language asked, as `name` and `context` are.
    pub label: String,
    /// POI category, such as `amenity:cafe`. Present only on POIs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// The class of road a street is, the most important of its ways, such
    /// as `motorway` or `residential`. Present only on streets.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub road_class: Option<RoadClass>,
    /// The chain a place belongs to, when its name may not say: "Tankstation
    /// Zanoli" is an Esso. Present only on places.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub brand: Option<Brand>,
    /// How to reach a place: its phone number, website and email, each as
    /// its source writes it. og rewrites none and does not check that one
    /// still answers. Present only on POIs that state at least one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contact: Option<Contact>,
    /// When a place is open, in OpenStreetMap's `opening_hours` syntax as
    /// its source writes it. og does not parse it, so it never says whether
    /// the place is open now. Present only on POIs that state it.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(example = "Mo-Fr 08:00-18:00; Sa 09:00-13:00")]
    pub opening_hours: Option<String>,
    /// The box around a result that covers more than a point, as `[west,
    /// south, east, north]` in degrees. It holds an area's outline, a
    /// street's line, or the outline a POI is drawn with. It is the
    /// narrowest box, so for a result that crosses the antimeridian `west`
    /// is greater than `east`, and only then. Absent on a result that is
    /// only a point.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(example = json!([7.4090279, 43.7247599, 7.4398704, 43.7519311]))]
    pub bbox: Option<[f64; 4]>,
    /// The IANA name of the timezone the result lies in, such as
    /// `Europe/Monaco`. Its offset from UTC is the reader's to compute,
    /// as it changes with the date. An area's is the zone it lies wholly in,
    /// and any other result's is the zone at its point. Absent on an area
    /// that reaches into two zones, where the timezone boundaries name no
    /// zone or two, and on every result of a Pack built without them.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(example = "Europe/Monaco")]
    pub timezone: Option<String>,
    /// The kinds of food a place serves, as OpenStreetMap's `cuisine` tag
    /// lists them, in lower case and in order. Absent on a result that
    /// states none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schema(example = json!(["pizza", "italian"]))]
    pub cuisine: Vec<String>,
    /// The building an address's source draws it as, and its name when it
    /// has one. Absent on an address mapped as a point on no building, and
    /// on every other result.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub building: Option<crate::record::Building>,
    /// For an address that states no postcode, the one postcode the other
    /// addresses of its street state, when they all state the same one. It
    /// is where the address most likely lies, and `address.postcode` stays
    /// what the source states. Absent on every other result.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(example = "94124")]
    pub street_postcode: Option<String>,
    #[serde(skip)]
    pub(crate) zcta_postcode: Option<String>,
    /// The points to route to when going to the result, which are the
    /// entrances OpenStreetMap maps for it. They are the nodes tagged
    /// `entrance` on the outline of the building or site an address or a
    /// POI is drawn with, or the result's own point when its node is so
    /// tagged. Absent when OpenStreetMap maps none, and on every other
    /// layer.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schema(example = json!([{"lon": 7.4263, "lat": 43.7396, "kind": "main"}]))]
    pub access: Vec<AccessPoint>,
    /// The address as the lines of a postal address, top to bottom, the way
    /// the result's country writes one. The country's address template
    /// says which parts go on which line and in what order. Each part is
    /// what `address` states or, where it states none, the area of
    /// `context`, and a part og has nothing for is left out. A region is
    /// its ISO 3166-2 short code where the template asks for one. The last
    /// line names the country as `context.country` does, so `lang` names it
    /// too. Present on an address with its house number, and on a POI that
    /// states its street. Absent on every other layer, and on a result in
    /// no country og has a template for.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schema(example = json!(["10 King Street West", "Toronto, ON M5H 1A1", "Canada"]))]
    pub address_lines: Vec<String>,
    /// Address parts stated by the source record.
    /// With `lang`, the street and the areas are named in the language asked,
    /// where the Pack has that name.
    #[serde(skip_serializing_if = "Address::is_empty")]
    pub address: Address,
    /// What stands closest to a place whose source states no address: an
    /// address, or a street where no address is close. Its street follows
    /// the place's name in `label`. It says where to look and is not the
    /// place's address, which `address` gives when a source states it.
    /// Absent on a place that states its street, on one with nothing close,
    /// and on every other layer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub near: Option<Near>,
    /// Areas around the result, and for an address found by `/reverse` the
    /// areas around the point asked about. The fields run from the larger
    /// area to the smaller. An area `context` has no field for is in
    /// `hierarchy`.
    #[serde(skip_serializing_if = "Context::is_empty")]
    pub context: Context,
    /// Every area that covers the result's point, outermost first, with the
    /// `context` fields it fills. A mapped area that fills no field is here
    /// too, so nothing `context` has no room for is lost. A town mapped only
    /// as a point is listed with `source`. `hierarchy=false` leaves the list
    /// out, and `/autocomplete` gives it only with `hierarchy=true`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub hierarchy: Vec<HierarchyArea>,
    #[serde(skip)]
    pub(crate) covering: Covering,
    #[serde(skip)]
    pub(crate) territories: Vec<CountryCode>,
    pub source: Source,
    /// The result's name in each further language `lang` asks for, by the
    /// code as asked. Present only when `lang` names more than one language
    /// and the result has a name in at least one of the others.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(example = json!({"de": "Genf"}))]
    pub translations: Option<BTreeMap<String, String>>,
    #[serde(skip)]
    pub record_id: Option<RowIndex>,
    #[serde(skip)]
    pub local_name: Option<String>,
    #[serde(skip)]
    pub(crate) street_names: LanguageNames,
    #[serde(skip)]
    pub(crate) street_language: Option<String>,
}

/// The address or the street closest to a place that states no address.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct Near {
    #[schema(example = "osm:node:13832440777")]
    pub id: String,
    /// `address`, or `street` where no address is close.
    pub layer: Layer,
    /// The address's number and street, or the street's name. With `lang`,
    /// the street is named in the language asked.
    #[schema(example = "150 Simcoe Street")]
    pub name: String,
    /// Distance from the place in meters.
    #[schema(example = 1.8)]
    pub distance_m: f64,
    #[serde(skip)]
    pub(crate) housenumber: Option<String>,
    #[serde(skip)]
    pub(crate) street: String,
    #[serde(skip)]
    pub(crate) in_label: bool,
}

/// Properties of a forward geocoding result.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct ForwardProperties {
    #[serde(flatten)]
    pub common: Common,
    /// Probability, from 0 to 1, that this is the address the query asks
    /// for. Of results at 0.8, about 8 in 10 are correct. Present only when
    /// the Pack is calibrated. A `fallback` result always carries `0`. Any
    /// other result carries a value only when the query states a house
    /// number, the queries calibration measures.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(minimum = 0, maximum = 1)]
    pub confidence: Option<f32>,
    /// `true` when no match was found and the result is the most precise
    /// place the query names instead: the street of a house number missing
    /// from the data, its postcode, a town or other area, its region or its
    /// country. `layer` says which. Also `true` on a match that lies outside
    /// a town, region or country the query states; `match` says which part.
    /// Absent otherwise.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    #[schema(value_type = Option<bool>)]
    pub fallback: bool,
    /// Distance from the request's `focus` point in meters. Present only
    /// when the request gives `focus`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub distance_m: Option<f64>,
    /// How each address part the query states matched the result. Present
    /// on a `/geocode` result when the query states a part. A place found
    /// because the whole query is one of its names states the part it is.
    /// Absent on `/places` and `/autocomplete`. A place is sought by its
    /// name and a suggestion by what is typed so far, which no address
    /// reading judges.
    #[serde(rename = "match", skip_serializing_if = "Option::is_none")]
    pub matched: Option<QueryMatch>,
    /// The parts of `label` the typed text matched, in order, none
    /// overlapping. Present on `/autocomplete` results, the only ones found
    /// by text still being typed. A place suggested for the kind the text
    /// names is marked where the typed words lie in its label too. Absent
    /// when no typed word can be placed in the label.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schema(value_type = Option<Vec<Highlight>>)]
    pub highlights: Vec<Highlight>,
}

/// Properties of a reverse geocoding result.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct ReverseProperties {
    #[serde(flatten)]
    pub common: Common,
    /// Distance from the queried point in meters. Present only on the
    /// address or street result, not on areas.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub distance_m: Option<f64>,
    /// Containment evidence keyed by area level, present on the first result.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub area_evidence: BTreeMap<String, ReverseAreaEvidence>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AreaEvidenceSource {
    Atom,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct ReverseAreaEvidence {
    pub source: AreaEvidenceSource,
    /// Distance in metres to the nearest edge in the surrounding cells where this level changes.
    pub margin_m: Option<f64>,
    pub ambiguous: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub alternatives: Vec<ContextArea>,
}

impl Accuracy {
    pub fn of(precision: records::PointPrecision, source: &records::Source) -> Self {
        match precision {
            records::PointPrecision::Point => Self::Rooftop,
            records::PointPrecision::Estimated => Self::Interpolated,
            records::PointPrecision::RepresentativePoint => Self::Street,
            records::PointPrecision::Centroid => match source.object_type {
                Some(ObjectType::Way | ObjectType::Relation) => Self::Centroid,
                Some(ObjectType::Node | ObjectType::Row) | None => Self::Approximate,
            },
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Rooftop => "rooftop",
            Self::Interpolated => "interpolated",
            Self::Street => "street",
            Self::Centroid => "centroid",
            Self::Approximate => "approximate",
        }
    }
}

impl Address {
    fn names_a_street(&self) -> bool {
        self.street.is_some() || self.place.is_some() || !self.areas.is_empty()
    }

    fn area_names_mut(&mut self) -> impl Iterator<Item = &mut String> {
        [
            &mut self.locality,
            &mut self.region,
            &mut self.country,
            &mut self.place,
        ]
        .into_iter()
        .flatten()
        .chain(&mut self.areas)
    }

    pub(crate) fn block_parts(&self) -> Option<(&str, Option<&str>)> {
        let number = self.housenumber.as_deref()?;
        let (block, house) = number.split_at_checked(usize::from(self.block_number_len?.get()))?;
        if house.is_empty() {
            Some((block, None))
        } else {
            Some((
                block,
                Some(house.strip_prefix('-').filter(|house| !house.is_empty())?),
            ))
        }
    }

    pub fn with_parts(mut self) -> Self {
        self.street_parts = self
            .street
            .as_deref()
            .and_then(crate::search::road::StreetParts::of)
            .map(|parts| StreetParts {
                prefix: parts.prefix.map(str::to_string),
                name: parts.name,
                kind: parts.kind.map(str::to_string),
                suffix: parts.suffix.map(str::to_string),
            });
        self
    }

    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    pub fn postcode(postcode: &str) -> Self {
        Self {
            postcode: stated(Some(postcode)),
            ..Self::default()
        }
    }
}

impl From<&AddressComponents> for Address {
    fn from(address: &AddressComponents) -> Self {
        Self {
            housenumber: stated(Some(&address.number)),
            block_number_len: address.block_number_len,
            unit: stated(address.unit.as_deref()),
            street: stated(address.street.as_deref()),
            place: stated(address.place.as_deref()),
            areas: address
                .areas
                .iter()
                .filter(|area| !area.trim().is_empty())
                .cloned()
                .collect(),
            locality: stated(address.locality.as_deref()),
            region: stated(address.region.as_deref()),
            postcode: stated(address.postcode.as_deref()),
            country: stated(address.country.as_deref()),
            ..Self::default()
        }
    }
}

impl From<&InterpolationAddressComponents> for Address {
    fn from(address: &InterpolationAddressComponents) -> Self {
        Self {
            street: stated(address.street.as_deref()),
            place: stated(address.place.as_deref()),
            locality: stated(address.locality.as_deref()),
            region: stated(address.region.as_deref()),
            postcode: stated(address.postcode.as_deref()),
            country: stated(address.country.as_deref()),
            ..Self::default()
        }
    }
}

fn stated(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

impl Context {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    fn tier_mut(&mut self, layer: PlaceLayer) -> &mut Option<ContextArea> {
        match layer {
            PlaceLayer::SubNeighbourhood => &mut self.subneighbourhood,
            PlaceLayer::Neighbourhood => &mut self.neighbourhood,
            PlaceLayer::SubLocality => &mut self.sublocality,
            PlaceLayer::Locality => &mut self.locality,
            PlaceLayer::SubDistrict => &mut self.subdistrict,
            PlaceLayer::District => &mut self.district,
            PlaceLayer::SubRegion => &mut self.subregion,
            PlaceLayer::Region => &mut self.region,
            PlaceLayer::Country => &mut self.country,
            PlaceLayer::Place => &mut self.place,
        }
    }

    /// Its areas, smallest first.
    ///
    /// ```
    /// use open_geocode::api::{Context, ContextArea};
    ///
    /// let area = |name: &str| ContextArea {
    ///     id: name.to_string(),
    ///     name: name.to_string(),
    ///     code: None,
    ///     translations: None,
    ///     source: None,
    ///     record_id: 0,
    ///     settlement_name: false,
    ///     local_name: None,
    ///     wikidata: None,
    ///     plate_code: None,
    ///     census_code: None,
    /// };
    /// let context = Context {
    ///     country: Some(area("New Zealand")),
    ///     locality: Some(area("Wellington")),
    ///     ..Context::default()
    /// };
    /// let names: Vec<&str> = context.areas().map(|area| area.name.as_str()).collect();
    /// assert_eq!(names, ["Wellington", "New Zealand"]);
    /// ```
    pub fn areas(&self) -> impl Iterator<Item = &ContextArea> {
        [
            &self.subneighbourhood,
            &self.neighbourhood,
            &self.sublocality,
            &self.locality,
            &self.subdistrict,
            &self.district,
            &self.subregion,
            &self.region,
            &self.country,
            &self.place,
        ]
        .into_iter()
        .flatten()
    }

    fn areas_mut(&mut self) -> impl Iterator<Item = &mut ContextArea> {
        [
            &mut self.subneighbourhood,
            &mut self.neighbourhood,
            &mut self.sublocality,
            &mut self.locality,
            &mut self.subdistrict,
            &mut self.district,
            &mut self.subregion,
            &mut self.region,
            &mut self.country,
            &mut self.place,
        ]
        .into_iter()
        .flatten()
    }
}

impl Point {
    fn new(lon: f64, lat: f64) -> Self {
        Self {
            kind: PointType::Point,
            coordinates: [lon, lat],
        }
    }

    pub fn lon(&self) -> f64 {
        self.coordinates[0]
    }

    pub fn lat(&self) -> f64 {
        self.coordinates[1]
    }
}

impl ForwardFeature {
    fn new(lon: f64, lat: f64, properties: ForwardProperties) -> Self {
        Self {
            kind: FeatureType::Feature,
            geometry: Point::new(lon, lat),
            properties,
        }
    }

    pub fn lon(&self) -> f64 {
        self.geometry.lon()
    }

    pub fn lat(&self) -> f64 {
        self.geometry.lat()
    }
}

impl ReverseFeature {
    fn new(lon: f64, lat: f64, properties: ReverseProperties) -> Self {
        Self {
            kind: FeatureType::Feature,
            geometry: Point::new(lon, lat),
            properties,
        }
    }

    pub fn lon(&self) -> f64 {
        self.geometry.lon()
    }

    pub fn lat(&self) -> f64 {
        self.geometry.lat()
    }
}

#[derive(Debug)]
pub struct Contexts<'a> {
    pack: &'a Reader,
    areas: HashMap<RowIndex, Option<ContextArea>>,
    keys: HashMap<RowIndex, Vec<String>>,
}

impl<'a> Contexts<'a> {
    pub fn new(pack: &'a Reader) -> Self {
        Self {
            pack,
            areas: HashMap::new(),
            keys: HashMap::new(),
        }
    }

    pub fn of(&mut self, record_id: RowIndex) -> Result<Context> {
        let covering = self.pack.covering_record(record_id)?;
        self.named(&covering)
    }

    fn named(&mut self, covering: &Covering) -> Result<Context> {
        let mut context = Context::default();
        for (tier, area) in PlaceLayer::ALL.into_iter().zip(covering.tiers) {
            *context.tier_mut(tier) = self.area(area)?;
        }
        if let (Some(town), Some(basis)) = (&mut context.locality, covering.basis) {
            town.source = Some(basis.source);
            let settlement = self.pack.settlement_name(town.record_id);
            if let Some(name) = settlement.filter(|_| basis.settlement_name) {
                town.name = name.to_string();
                town.settlement_name = true;
            }
        }
        Ok(context)
    }

    fn hierarchy(&mut self, covering: &Covering) -> Result<Vec<HierarchyArea>> {
        let mut listed = Vec::new();
        for row in covering.with_the_areas_nearby() {
            let Some(mut area) = self.area(Some(row))? else {
                continue;
            };
            let admin_level = self.pack.area_tags(row)?.and_then(|tags| tags.admin_level);
            if !covering.areas.contains(&row) {
                area.source = Some(AreaSource::Point);
            }
            listed.push(HierarchyArea {
                area,
                admin_level,
                tiers: covering.tiers_of(row).map(PlaceLayer::as_str).collect(),
            });
        }
        Ok(listed)
    }

    fn is_code(&self, record_id: RowIndex, stated: &str) -> bool {
        self.code(record_id).is_some_and(|code| {
            code.eq_ignore_ascii_case(stated)
                || code
                    .split_once('-')
                    .is_some_and(|(_, short)| short.eq_ignore_ascii_case(stated))
        })
    }

    fn names_area(&mut self, record_id: RowIndex, stated: &str) -> Result<bool> {
        let Some(stated) = crate::util::fold::search_key(stated) else {
            return Ok(false);
        };
        if !self.keys.contains_key(&record_id) {
            let names = self.pack.records().names(record_id)?;
            let keys = names
                .iter()
                .map(String::as_str)
                .chain(self.pack.language_names(record_id))
                .filter_map(crate::util::fold::search_key)
                .collect();
            self.keys.insert(record_id, keys);
        }
        Ok(self.keys[&record_id].contains(&stated))
    }

    fn code(&self, record_id: RowIndex) -> Option<String> {
        self.pack
            .country_code(record_id)
            .map(|code| code.as_str().to_string())
            .or_else(|| self.pack.subdivision_code(record_id).map(str::to_string))
    }

    fn area(&mut self, record_id: Option<RowIndex>) -> Result<Option<ContextArea>> {
        let Some(record_id) = record_id else {
            return Ok(None);
        };
        if let Some(area) = self.areas.get(&record_id) {
            return Ok(area.clone());
        }
        let area = self
            .pack
            .context_record(record_id)?
            .map(|record| {
                Ok::<_, crate::Error>(ContextArea {
                    id: record.id,
                    name: record.name,
                    code: self.code(record_id),
                    translations: None,
                    source: None,
                    record_id,
                    settlement_name: false,
                    local_name: None,
                    wikidata: self.pack.records().wikidata(record_id)?,
                    plate_code: self.pack.plate_code(record_id).map(str::to_string),
                    census_code: self.pack.census_code(record_id).map(str::to_string),
                })
            })
            .transpose()?;
        self.areas.insert(record_id, area.clone());
        Ok(area)
    }
}

impl ForwardCollection {
    pub fn list_hierarchies(&mut self, pack: &Reader) -> Result<()> {
        let results = self.features.iter_mut();
        list_hierarchies(pack, results.map(|feature| &mut feature.properties.common))
    }
}

impl ReverseCollection {
    pub fn list_hierarchies(&mut self, pack: &Reader) -> Result<()> {
        let results = self.features.iter_mut();
        list_hierarchies(pack, results.map(|feature| &mut feature.properties.common))
    }
}

fn list_hierarchies<'a>(
    pack: &Reader,
    results: impl IntoIterator<Item = &'a mut Common>,
) -> Result<()> {
    let mut contexts = Contexts::new(pack);
    for common in results {
        common.hierarchy = contexts.hierarchy(&common.covering)?;
    }
    Ok(())
}

pub fn forward_collection(
    pack: &Reader,
    query: String,
    hits: Vec<TextSearchHit>,
) -> Result<ForwardCollection> {
    let mut contexts = Contexts::new(pack);
    let features = hits
        .into_iter()
        .map(|hit| forward_feature(&mut contexts, hit))
        .collect::<Result<Vec<_>>>()?;
    let attribution = attribution(
        pack,
        features.iter().map(|feature| &feature.properties.common),
    );
    Ok(ForwardCollection {
        kind: FeatureCollectionType::FeatureCollection,
        geocoding: ForwardGeocoding {
            version: Version::V1,
            query,
            attribution,
        },
        features,
        searches: Vec::new(),
    })
}

/// The languages a request asks names in, which `lang` gives as
/// comma-separated language codes, such as `fr,de`. The first names each
/// result and area, and the others give their `translations`. Repeats
/// count once.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Languages(Vec<String>);

/// Most distinct languages one request may ask names in. Each one adds a
/// name to every result and every area of it, so the cap bounds the size of
/// an answer.
pub const MAX_LANGUAGES: usize = 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LanguagesError {
    NotACode(String),
    TooMany(usize),
}

impl Languages {
    /// Reads `lang`. A language code is two or three letters, then optional
    /// subtags of letters and digits, such as `de`, `zh-Hant` or `pt-BR`.
    /// Repeats are dropped before the cap counts, keeping the first spelling.
    ///
    /// ```
    /// use open_geocode::api::{Languages, LanguagesError};
    ///
    /// let languages = Languages::parse("pt-BR, de,PT-br,zh-Hant").unwrap();
    /// assert_eq!(languages.codes(), ["pt-BR", "de", "zh-Hant"]);
    /// assert_eq!(
    ///     Languages::parse("de,d3"),
    ///     Err(LanguagesError::NotACode("d3".to_string()))
    /// );
    /// ```
    pub fn parse(lang: &str) -> std::result::Result<Self, LanguagesError> {
        let mut codes = Vec::<String>::new();
        for code in lang
            .split(',')
            .map(str::trim)
            .filter(|code| !code.is_empty())
        {
            if !is_language_code(code) {
                return Err(LanguagesError::NotACode(code.to_string()));
            }
            if !codes.iter().any(|known| known.eq_ignore_ascii_case(code)) {
                codes.push(code.to_string());
            }
        }
        if codes.len() > MAX_LANGUAGES {
            return Err(LanguagesError::TooMany(codes.len()));
        }
        Ok(Self(codes))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn codes(&self) -> &[String] {
        &self.0
    }
}

fn is_language_code(code: &str) -> bool {
    let mut parts = code.split(['-', '_']);
    let language = parts.next().unwrap_or_default();
    (2..=3).contains(&language.len())
        && language.bytes().all(|byte| byte.is_ascii_alphabetic())
        && parts.all(|part| {
            !part.is_empty()
                && part.len() <= 8
                && part.bytes().all(|byte| byte.is_ascii_alphanumeric())
        })
}

fn localize_names(
    named_in: impl Fn(&str) -> Option<String>,
    languages: &Languages,
    name: &mut String,
    local_name: &mut Option<String>,
    translations: &mut Option<BTreeMap<String, String>>,
) {
    let Some((first, others)) = languages.codes().split_first() else {
        return;
    };
    if let Some(named) = named_in(first)
        && named != *name
    {
        *local_name = Some(std::mem::replace(name, named));
    }
    let found = others
        .iter()
        .filter_map(|code| Some((code.clone(), named_in(code)?)))
        .collect::<BTreeMap<_, _>>();
    if !found.is_empty() {
        translations.get_or_insert_default().extend(found);
    }
}

const ADDRESS_STREET_RADIUS_M: f64 = 500.0;

fn read_street_names(
    pack: &Reader,
    streets: &spatial_index::Reader,
    common: &mut Common,
    [lon, lat]: [f64; 2],
) -> Result<()> {
    if common.layer == Layer::Street || !common.street_names.is_empty() || pack.names_no_street() {
        return Ok(());
    }
    let street = common.near.as_ref().map(|near| near.street.as_str());
    let Some(stated) = common
        .address
        .street
        .as_deref()
        .or(street)
        .and_then(street_search_text)
    else {
        return Ok(());
    };
    let is_stated = |name: &str| street_search_text(name).as_ref() == Some(&stated);
    for near in streets.segment_candidates(lon, lat, Layer::Street, ADDRESS_STREET_RADIUS_M, 0)? {
        let names = pack.street_names(near.record_id)?;
        if names.iter().any(|(_, name)| is_stated(name))
            || !names.is_empty() && is_stated(&pack.records().summary(near.record_id)?.name)
        {
            common.street_names = names;
            return Ok(());
        }
    }
    Ok(())
}

fn localize_street(common: &mut Common, languages: &Languages) -> Option<Renamed> {
    let Common {
        layer,
        name,
        address,
        near,
        local_name,
        translations,
        street_names,
        street_language,
        ..
    } = common;
    let (first, others) = languages.codes().split_first()?;
    if let Some(near) = near {
        let named = name_as(street_names, first)?.1.to_string();
        near.name = labels::numbered_street(near.housenumber.as_deref(), Some(&named));
        let local = std::mem::replace(&mut near.street, named.clone());
        return (local != named).then_some((local, named));
    }
    let street = match layer {
        Layer::Street => name.clone(),
        _ => address.street.clone()?,
    };
    let number = match layer {
        Layer::Street => None,
        _ => address.housenumber.clone(),
    };
    let line = |street: &str| labels::numbered_street(number.as_deref(), Some(street));
    let local = line(&street);
    let names_answer = match layer {
        Layer::Street | Layer::Address | Layer::Interpolation if *name == local => true,
        Layer::Street | Layer::Address | Layer::Interpolation => return None,
        _ => false,
    };
    if names_answer {
        let found = others
            .iter()
            .filter_map(|code| Some((code.clone(), line(name_as(street_names, code)?.1))))
            .collect::<BTreeMap<_, _>>();
        if !found.is_empty() {
            translations.get_or_insert_default().extend(found);
        }
    }
    let (held, named) = name_as(street_names, first)?;
    *street_language = Some(held.to_string());
    if named == street {
        return None;
    }
    let translated = line(named);
    if address.street.is_some() {
        address.street = Some(named.to_string());
        *address = std::mem::take(address).with_parts();
    }
    if names_answer {
        *local_name = Some(std::mem::replace(name, translated.clone()));
    }
    (names_answer || number.is_some()).then_some((local, translated))
}

fn localize_area(pack: &Reader, area: &mut ContextArea, languages: &Languages) {
    let names = pack.names_of_area(area);
    localize_names(
        |code| name_as(names, code).map(|(_, name)| name.to_string()),
        languages,
        &mut area.name,
        &mut area.local_name,
        &mut area.translations,
    );
}

fn localize_common(
    pack: &Reader,
    common: &mut Common,
    languages: &Languages,
    keep_name: bool,
) -> Vec<Moved> {
    let local = common.name.clone();
    let of_street = matches!(
        common.layer,
        Layer::Street | Layer::Address | Layer::Interpolation
    );
    let mut line = None;
    if !keep_name {
        if let Some(record_id) = common.record_id.filter(|_| !of_street) {
            localize_names(
                |code| pack.name_in(record_id, code),
                languages,
                &mut common.name,
                &mut common.local_name,
                &mut common.translations,
            );
        }
        line = localize_street(common, languages);
    }
    let context = &mut common.context;
    let listed = common.hierarchy.iter_mut().map(|listed| &mut listed.area);
    for area in context.areas_mut().chain(listed) {
        localize_area(pack, area, languages);
    }
    for part in common.address.area_names_mut() {
        if let Some(area) = context
            .areas()
            .find(|area| area.local_name.as_deref() == Some(part.as_str()))
        {
            part.clone_from(&area.name);
        }
    }
    common.address_lines = crate::address_template::lines::address_lines(
        common.layer,
        &common.address,
        &common.context,
    );
    let renamed = common
        .local_name
        .as_deref()
        .filter(|_| !of_street && !keep_name)
        .map(|local| (local, common.name.as_str()))
        .into_iter()
        .chain(
            common
                .context
                .areas()
                .filter_map(|area| Some((area.local_name.as_deref()?, area.name.as_str()))),
        )
        .map(|(local, named)| (local.to_string(), named.to_string()))
        .collect::<Vec<_>>();
    let own = std::iter::once((local, common.name.clone()))
        .chain(line.filter(|_| !of_street))
        .collect::<Vec<_>>();
    let (label, moved) = relabel_own(&common.label, &own, &renamed);
    common.label = label;
    moved
}

type Renamed = (String, String);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Moved {
    start: usize,
    end: usize,
    to: Option<usize>,
}

const LABEL_SEPARATOR: &str = ", ";

fn relabel(label: &str, renamed: &[Renamed]) -> (String, Vec<Moved>) {
    relabel_own(label, &[], renamed)
}

fn relabel_own(label: &str, mut own: &[Renamed], renamed: &[Renamed]) -> (String, Vec<Moved>) {
    let starts = |rest: &str, local: &str| {
        !local.is_empty()
            && rest
                .strip_prefix(local)
                .is_some_and(|after| after.is_empty() || after.starts_with(LABEL_SEPARATOR))
    };
    let mut parts = Vec::new();
    let mut moved = Vec::new();
    let (mut start, mut to) = (0, 0);
    let mut unread = Some(label);
    while let Some(rest) = unread {
        let found = if let Some(at) = own.iter().position(|(local, _)| starts(rest, local)) {
            let found = &own[at];
            own = &own[at + 1..];
            Some(found)
        } else {
            renamed.iter().find(|(local, _)| starts(rest, local))
        };
        let part = found.map_or_else(
            || rest.split(LABEL_SEPARATOR).next().unwrap_or(rest),
            |(local, _)| local.as_str(),
        );
        let written = found.map_or(part, |(_, named)| named.as_str());
        let length = part.chars().count();
        moved.push(Moved {
            start,
            end: start + length,
            to: (written == part).then_some(to),
        });
        to += written.chars().count() + LABEL_SEPARATOR.chars().count();
        start += length + LABEL_SEPARATOR.chars().count();
        parts.push(written);
        unread = rest[part.len()..].strip_prefix(LABEL_SEPARATOR);
    }
    (parts.join(LABEL_SEPARATOR), moved)
}

fn move_highlights(highlights: &mut Vec<Highlight>, moved: &[Moved]) {
    highlights.retain_mut(|highlight| {
        let Some(part) = moved
            .iter()
            .find(|part| part.start <= highlight.start && highlight.end <= part.end)
        else {
            return false;
        };
        let Some(to) = part.to else {
            return false;
        };
        let shift = |offset: usize| offset - part.start + to;
        (highlight.start, highlight.end) = (shift(highlight.start), shift(highlight.end));
        true
    });
}

pub fn localize_forward(pack: &Reader, collection: &mut ForwardCollection, languages: &Languages) {
    for feature in &mut collection.features {
        let moved = localize_common(pack, &mut feature.properties.common, languages, false);
        move_highlights(&mut feature.properties.highlights, &moved);
    }
}

pub(crate) fn localize_forward_with_streets(
    pack: &Reader,
    streets: &spatial_index::Reader,
    collection: &mut ForwardCollection,
    languages: &Languages,
) -> Result<()> {
    if languages.is_empty() {
        return Ok(());
    }
    for feature in &mut collection.features {
        read_street_names(
            pack,
            streets,
            &mut feature.properties.common,
            feature.geometry.coordinates,
        )?;
    }
    localize_forward(pack, collection, languages);
    Ok(())
}

fn scripts(text: &str) -> std::collections::HashSet<unicode_script::Script> {
    use unicode_script::{Script, UnicodeScript};
    text.chars()
        .filter(|character| character.is_alphabetic())
        .map(|character| match character.script() {
            Script::Hiragana | Script::Katakana => Script::Han,
            script => script,
        })
        .filter(|script| !matches!(script, Script::Common | Script::Inherited))
        .collect()
}

pub fn localize_to_query(pack: &Reader, collection: &mut ForwardCollection, query: &str) {
    let typed = scripts(query);
    let first = crate::util::fold::search_key(query)
        .and_then(|key| key.split_whitespace().next().map(str::to_string))
        .unwrap_or_default();
    let packed = typed.iter().any(|script| {
        matches!(
            script,
            unicode_script::Script::Han | unicode_script::Script::Hangul
        )
    });
    if typed.is_empty() || first.chars().count() < 3 && !packed {
        return;
    }
    for feature in &mut collection.features {
        let common = &feature.properties.common;
        let Some(record_id) = common.record_id else {
            continue;
        };
        let typed_as = |name: &str| {
            crate::util::fold::search_key(name).is_some_and(|name| name.starts_with(&first))
        };
        let holds_typed = |name: &str| {
            crate::util::fold::search_key(name)
                .is_some_and(|name| name.split_whitespace().any(|word| word.starts_with(&first)))
        };
        if holds_typed(&common.name) {
            if !scripts(&common.label).is_subset(&typed) {
                let areas = common
                    .context
                    .areas()
                    .map(|area| area.record_id)
                    .collect::<Vec<_>>();
                let mut counts = BTreeMap::<String, usize>::new();
                for area in areas {
                    for (code, name) in pack.names_by_language(area) {
                        if scripts(name).is_subset(&typed) {
                            *counts.entry(code.clone()).or_default() += 1;
                        }
                    }
                }
                let best = counts
                    .into_iter()
                    .max_by_key(|(code, count)| (*count, std::cmp::Reverse(code.clone())));
                if let Some((code, _)) = best
                    && let Ok(languages) = Languages::parse(&code)
                {
                    let moved =
                        localize_common(pack, &mut feature.properties.common, &languages, true);
                    move_highlights(&mut feature.properties.highlights, &moved);
                }
            }
            continue;
        }
        let foreign = !scripts(&common.label).is_subset(&typed);
        let fits = |name: &str| scripts(name).is_subset(&typed) && (foreign || holds_typed(name));
        let names = match common.layer {
            Layer::Street => &common.street_names[..],
            _ => pack.names_by_language(record_id),
        };
        let code = names
            .iter()
            .filter(|(_, name)| fits(name))
            .min_by_key(|(code, name)| {
                (
                    !holds_typed(name),
                    code != "en",
                    !typed_as(name),
                    code.clone(),
                )
            })
            .map(|(code, _)| code.clone());
        let place = !matches!(common.layer, Layer::Poi | Layer::Address | Layer::Street);
        let other = match code {
            Some(_) => None,
            None if !place && !foreign => continue,
            None => {
                let alt_names = match pack.records().record(record_id) {
                    Ok(crate::record::Record::Place(_, record)) => record.alt_names,
                    Ok(crate::record::Record::Poi(record)) => record.alt_names,
                    _ => Vec::new(),
                };
                let readable = |name: &String| scripts(name).is_subset(&typed);
                let words = crate::util::fold::search_key(query).unwrap_or_default();
                let words = words.split_whitespace().collect::<Vec<_>>();
                let typed_name = alt_names
                    .iter()
                    .filter(|name| fits(name) && holds_typed(name))
                    .min_by_key(|name| {
                        let own = crate::util::fold::search_key(name).unwrap_or_default();
                        let own = own
                            .split_whitespace()
                            .map(str::to_string)
                            .collect::<Vec<_>>();
                        let matched = words
                            .iter()
                            .filter(|word| own.iter().any(|part| part.starts_with(**word)))
                            .count();
                        (std::cmp::Reverse(matched), own.len(), name.len())
                    });
                match typed_name.or_else(|| alt_names.iter().find(|name| foreign && readable(name)))
                {
                    Some(name) => Some(name.clone()),
                    None => continue,
                }
            }
        };
        let english = typed
            .iter()
            .all(|script| *script == unicode_script::Script::Latin);
        let code = match (code, english) {
            (Some(code), _) => code,
            (None, true) => "en".to_string(),
            (None, false) => String::new(),
        };
        if let Ok(languages) = Languages::parse(&code) {
            let moved = localize_common(pack, &mut feature.properties.common, &languages, false);
            move_highlights(&mut feature.properties.highlights, &moved);
        }
        if let Some(other) = other {
            let common = &mut feature.properties.common;
            if let Some(rest) = common.label.strip_prefix(common.name.as_str()) {
                common.label = format!("{other}{rest}");
                let (old, new) = (common.name.chars().count(), other.chars().count());
                feature.properties.highlights.retain_mut(|highlight| {
                    if highlight.start < old {
                        return false;
                    }
                    (highlight.start, highlight.end) =
                        (highlight.start - old + new, highlight.end - old + new);
                    true
                });
            }
            common.name = other;
        }
    }
}

pub(crate) fn fold_same_places(features: &mut Vec<ForwardFeature>) {
    let mut kept: Vec<ForwardFeature> = Vec::with_capacity(features.len());
    for feature in features.drain(..) {
        let common = &feature.properties.common;
        let areal = |common: &Common| {
            matches!(
                common.layer,
                Layer::Locality
                    | Layer::District
                    | Layer::Neighbourhood
                    | Layer::Region
                    | Layer::Country
                    | Layer::Place
            )
        };
        let within = |outer: &Common, inner: &Common| {
            areal(outer)
                && areal(inner)
                && !matches!(outer.layer, Layer::Region | Layer::Country)
                && inner.context.areas().any(|area| area.id == outer.id)
        };
        let same = kept.iter().any(|held| {
            let other = &held.properties.common;
            other.name.trim().eq_ignore_ascii_case(common.name.trim())
                && (within(other, common) || within(common, other))
        });
        if !same {
            kept.push(feature);
        }
    }
    *features = kept;
}

pub(crate) fn place_labels(collection: &mut ForwardCollection) {
    let labels = collection
        .features
        .iter()
        .map(|feature| place_label(&feature.properties.common, false))
        .collect::<Vec<_>>();
    let shown = labels
        .iter()
        .zip(&collection.features)
        .map(|(label, feature)| {
            label
                .clone()
                .unwrap_or_else(|| feature.properties.common.label.clone())
        })
        .collect::<Vec<_>>();
    let clashes = labels
        .iter()
        .enumerate()
        .map(|(at, label)| {
            label.is_some()
                && shown
                    .iter()
                    .enumerate()
                    .any(|(other, held)| other != at && Some(held) == label.as_ref())
        })
        .collect::<Vec<_>>();
    for ((feature, label), clashes) in collection.features.iter_mut().zip(labels).zip(clashes) {
        let common = &mut feature.properties.common;
        let label = if clashes {
            place_label(common, true)
        } else {
            label
        };
        if let Some(label) = label {
            common.label = label;
        }
    }
    let labels = collection
        .features
        .iter()
        .map(|feature| feature.properties.common.label.clone())
        .collect::<Vec<_>>();
    for (at, feature) in collection.features.iter_mut().enumerate() {
        let highlights = &mut feature.properties.highlights;
        let common = &mut feature.properties.common;
        let clashes = labels
            .iter()
            .enumerate()
            .any(|(other, label)| other != at && *label == common.label);
        let Some(kind) = common
            .category
            .as_deref()
            .and_then(|category| category.rsplit(':').next())
            .map(|kind| kind.replace('_', " "))
        else {
            continue;
        };
        if clashes {
            add_after_name(common, highlights, &format!(" ({kind})"));
        }
    }
}

pub(crate) fn distinct_place_labels(collection: &mut ForwardCollection) {
    for county in [false, true] {
        let labels = collection
            .features
            .iter()
            .map(|feature| feature.properties.common.label.clone())
            .collect::<Vec<_>>();
        for (at, feature) in collection.features.iter_mut().enumerate() {
            let common = &mut feature.properties.common;
            let clashes = labels
                .iter()
                .enumerate()
                .any(|(other, label)| other != at && *label == common.label);
            if !clashes {
                continue;
            }
            let mut plain = common.clone();
            plain.label.clone_from(&plain.name);
            if let Some(label) = place_label(&plain, county) {
                common.label = label;
            }
        }
    }
}

fn place_label(common: &Common, county: bool) -> Option<String> {
    use crate::address_template::{StateForm, state_form};

    if common.label != common.name {
        return None;
    }
    let Context {
        locality,
        district,
        subregion,
        region,
        country,
        ..
    } = &common.context;
    let (town, state, nation) = match common.layer {
        Layer::Locality | Layer::District | Layer::Place => (false, true, true),
        Layer::Neighbourhood | Layer::Postcode => (true, true, true),
        Layer::Region => (false, false, true),
        _ => return None,
    };
    let form = country
        .as_ref()
        .and_then(|area| area.code.as_deref())
        .map_or(StateForm::Unwritten, state_form);
    let mut parts = vec![common.name.trim().to_string()];
    let mut push = |area: &Option<ContextArea>, name: Option<&str>| {
        let Some(area) = area else {
            return;
        };
        let name = name.unwrap_or(&area.name).trim();
        if area.id != common.id
            && !name.is_empty()
            && !parts.iter().any(|part| part.eq_ignore_ascii_case(name))
        {
            parts.push(name.to_string());
        }
    };
    if town {
        push(locality, None);
    }
    if county {
        push(
            if district.is_some() {
                district
            } else {
                subregion
            },
            None,
        );
    }
    if state {
        let code = region
            .as_ref()
            .and_then(|area| area.code.as_deref())
            .and_then(|code| code.split_once('-'))
            .map(|(_, code)| code);
        match form {
            StateForm::Code => push(region, code),
            StateForm::Name => push(region, None),
            StateForm::Unwritten => {}
        }
    }
    if nation {
        push(country, None);
    }
    (parts.len() > 1).then(|| parts.join(LABEL_SEPARATOR))
}

pub fn localize_reverse(pack: &Reader, collection: &mut ReverseCollection, languages: &Languages) {
    for feature in &mut collection.features {
        localize_common(pack, &mut feature.properties.common, languages, false);
        for evidence in feature.properties.area_evidence.values_mut() {
            for area in &mut evidence.alternatives {
                localize_area(pack, area, languages);
            }
        }
    }
}

pub(crate) fn localize_reverse_with_streets(
    pack: &Reader,
    streets: &spatial_index::Reader,
    collection: &mut ReverseCollection,
    languages: &Languages,
) -> Result<()> {
    if languages.is_empty() {
        return Ok(());
    }
    for feature in &mut collection.features {
        read_street_names(
            pack,
            streets,
            &mut feature.properties.common,
            feature.geometry.coordinates,
        )?;
    }
    localize_reverse(pack, collection, languages);
    Ok(())
}

pub fn measure_from(collection: &mut ForwardCollection, focus: Option<[f64; 2]>) {
    let Some([lon, lat]) = focus else {
        return;
    };
    for feature in &mut collection.features {
        let [feature_lon, feature_lat] = feature.geometry.coordinates;
        let metres = crate::geo::haversine_m(lon, lat, feature_lon, feature_lat);
        feature.properties.distance_m = Some((metres * 100.0).round() / 100.0);
    }
}

pub fn forward_feature(contexts: &mut Contexts, hit: TextSearchHit) -> Result<ForwardFeature> {
    let point = hit
        .record
        .point
        .ok_or_else(|| Error::Inconsistent(format!("search hit {} has no point", hit.record.id)))?;
    let accuracy = Accuracy::of(point.precision, &hit.record.source);
    let covering = if point.precision == records::PointPrecision::Estimated {
        contexts
            .pack
            .covering_point([point.lon, point.lat], hit.record_id)?
    } else {
        contexts.pack.covering_record(hit.record_id)?
    };
    let mut common = common(contexts, hit.record_id, hit.record, accuracy, &covering)?;
    let mut highlights = hit.highlights;
    let moved = name_stated_parts(contexts, &mut common)?;
    if !moved.is_empty() {
        move_highlights(&mut highlights, &moved);
    }
    label_with_the_street(&mut common, &mut highlights);
    let properties = ForwardProperties {
        common,
        confidence: hit.confidence,
        fallback: hit.fallback,
        distance_m: None,
        matched: (!hit.matched.is_empty()).then_some(hit.matched),
        highlights,
    };
    Ok(ForwardFeature::new(point.lon, point.lat, properties))
}

fn area_evidence(
    contexts: &mut Contexts<'_>,
    hits: &[crate::builder::osm::areas::runtime::Hit; PlaceLayer::ALL.len()],
) -> Result<BTreeMap<String, ReverseAreaEvidence>> {
    let mut evidence = BTreeMap::new();
    for (layer, hit) in PlaceLayer::ALL.into_iter().zip(hits) {
        if hit.row.is_none() && !hit.ambiguous {
            continue;
        }
        let alternatives = hit
            .alternatives
            .iter()
            .filter_map(|&row| contexts.area(Some(row)).transpose())
            .collect::<Result<Vec<_>>>()?;
        evidence.insert(
            layer.as_str().to_string(),
            ReverseAreaEvidence {
                source: AreaEvidenceSource::Atom,
                margin_m: hit.margin_m,
                ambiguous: hit.ambiguous,
                alternatives,
            },
        );
    }
    Ok(evidence)
}

pub fn reverse_collection(pack: &Reader, response: &ReverseResponse) -> Result<ReverseCollection> {
    let mut contexts = Contexts::new(pack);
    let mut features = Vec::new();
    if let Some(result) = &response.result
        && let Some(record_id) = result.primary_record_id
    {
        let mut summary = pack.record_summary(record_id)?;
        let own_point = summary
            .point
            .ok_or_else(|| Error::Inconsistent(format!("record {record_id} has no point")))?;
        let (lon, lat) = result
            .point
            .as_ref()
            .map_or((own_point.lon, own_point.lat), |point| {
                (point.lon, point.lat)
            });
        let accuracy = match result.point.as_ref().map(|point| point.precision) {
            Some(reverse::PointPrecision::Estimated) => Accuracy::Interpolated,
            Some(reverse::PointPrecision::Street) => Accuracy::Street,
            Some(reverse::PointPrecision::Point | reverse::PointPrecision::Context) | None => {
                Accuracy::of(own_point.precision, &summary.source)
            }
        };
        if result.match_kind == MatchKind::EstimatedAddress {
            let number = result.estimated_number.ok_or_else(|| {
                Error::Inconsistent(format!(
                    "estimated address {:?} carries no house number",
                    result.label
                ))
            })?;
            if result
                .id
                .as_deref()
                .is_some_and(|id| id.starts_with("derived:tiger:"))
            {
                summary.name = format!("{number} {}", summary.name);
                summary.address.housenumber = Some(number.to_string());
                summary.address.street.clone_from(&result.context.street);
                summary
                    .address
                    .postcode
                    .clone_from(&result.context.postcode);
                summary.source.dataset = crate::pack::tiger::DATASET.into();
            } else {
                let interpolation = pack.interpolation(record_id)?.ok_or_else(|| {
                    Error::Inconsistent(format!("record {record_id} is not an interpolation"))
                })?;
                summary.name = labels::estimated_address_name(number, &interpolation.address)
                    .unwrap_or_else(|| format!("{number} {}", interpolation.name()));
                summary.address = Address {
                    housenumber: Some(number.to_string()),
                    ..Address::from(&interpolation.address)
                };
            }
        }
        if let Some(id) = &result.id {
            summary.id.clone_from(id);
        }
        if let Some(layer) = &result.layer {
            summary.layer.clone_from(layer);
        }
        summary.label.clone_from(&result.label);
        let area_evidence = area_evidence(&mut contexts, &result.evidence.atom_areas)?;
        features.reserve(result.evidence.context_record_ids.len() + 1);
        append_reverse_areas(&mut contexts, &mut features, &result.evidence, record_id)?;
        let covering = &result.evidence.covering;
        let mut common = common(&mut contexts, record_id, summary, accuracy, covering)?;
        name_stated_parts(&mut contexts, &mut common)?;
        label_with_the_street(&mut common, &mut []);
        let properties = ReverseProperties {
            common,
            distance_m: result.distance_m,
            area_evidence,
        };
        features.insert(0, ReverseFeature::new(lon, lat, properties));
    }

    let attribution = attribution(
        pack,
        features.iter().map(|feature| &feature.properties.common),
    );
    Ok(ReverseCollection {
        kind: FeatureCollectionType::FeatureCollection,
        geocoding: ReverseGeocoding {
            version: Version::V1,
            point: LonLat {
                lon: response.lon,
                lat: response.lat,
            },
            attribution,
        },
        features,
    })
}

fn append_reverse_areas(
    contexts: &mut Contexts<'_>,
    features: &mut Vec<ReverseFeature>,
    evidence: &reverse::Evidence,
    primary_record_id: RowIndex,
) -> Result<()> {
    let tiers = PlaceLayer::ALL.into_iter().zip(evidence.covering.tiers);
    let mut areas = Vec::new();
    for &record_id in &evidence.context_record_ids {
        if record_id == primary_record_id || areas.iter().any(|(id, _, _)| *id == record_id) {
            continue;
        }
        let tier = tiers
            .clone()
            .rev()
            .find_map(|(layer, row)| (row == Some(record_id)).then_some(layer));
        areas.push((record_id, contexts.pack.record_summary(record_id)?, tier));
    }
    areas.sort_by_key(|(_, summary, tier)| (breadth(&summary.layer), std::cmp::Reverse(*tier)));
    for (record_id, summary, _) in areas {
        let point = summary.point.ok_or_else(|| {
            Error::Inconsistent(format!("context record {record_id} has no point"))
        })?;
        let accuracy = Accuracy::of(point.precision, &summary.source);
        let covering = contexts.pack.covering_record(record_id)?;
        let common = common(contexts, record_id, summary, accuracy, &covering)?;
        let properties = ReverseProperties {
            common,
            distance_m: None,
            area_evidence: BTreeMap::new(),
        };
        features.push(ReverseFeature::new(point.lon, point.lat, properties));
    }

    Ok(())
}

fn breadth(layer: &str) -> usize {
    const ORDER: [Layer; 7] = [
        Layer::Postcode,
        Layer::Neighbourhood,
        Layer::Locality,
        Layer::District,
        Layer::Region,
        Layer::Country,
        Layer::Place,
    ];
    ORDER
        .iter()
        .position(|candidate| candidate.as_str() == layer)
        .unwrap_or(ORDER.len())
}

const NEAR_ADDRESS_M: f64 = 50.0;
const NEAR_STREET_M: f64 = 100.0;
const NEAR_ADDRESSES_READ: usize = 6;

fn near(pack: &Reader, record_id: RowIndex, [lon, lat]: [f64; 2]) -> Result<Option<Near>> {
    let spatial = pack.spatial();
    for found in spatial.house_candidates(lon, lat, NEAR_ADDRESS_M, NEAR_ADDRESSES_READ)? {
        if found.record_id == record_id {
            continue;
        }
        let Record::Address(record) = pack.records().record(found.record_id)? else {
            continue;
        };
        let is_a_number = record.address.number.chars().any(char::is_numeric);
        if let Some(street) = record.address.subject().filter(|_| is_a_number) {
            return Ok(Some(Near {
                id: record.id(),
                layer: Layer::Address,
                name: labels::address_name(&record.address),
                distance_m: found.distance_m,
                housenumber: stated(Some(&record.address.number)),
                street: street.to_string(),
                in_label: false,
            }));
        }
    }
    for found in spatial.segment_candidates(lon, lat, Layer::Street, NEAR_STREET_M, 1)? {
        if let Some(street) = pack.street(found.record_id)? {
            return Ok(Some(Near {
                id: street.id(),
                layer: Layer::Street,
                name: street.name.clone(),
                distance_m: found.distance_m,
                housenumber: None,
                street: street.name,
                in_label: false,
            }));
        }
    }
    Ok(None)
}

fn label_with_the_street(common: &mut Common, highlights: &mut [Highlight]) {
    let Some(street) = common
        .near
        .as_ref()
        .map(|near| near.street.trim().to_string())
    else {
        return;
    };
    let words = |text: &str| {
        crate::util::fold::search_key(text).map_or_else(String::new, |key| format!(" {key} "))
    };
    if street.is_empty() || words(&common.label).contains(&words(&street)) {
        return;
    }
    let label = common.label.len();
    add_after_name(common, highlights, &format!("{LABEL_SEPARATOR}{street}"));
    if let Some(near) = &mut common.near {
        near.in_label = common.label.len() > label;
    }
}

pub(crate) fn leave_out_what_is_near(common: &mut Common, highlights: &mut [Highlight]) {
    let Some(near) = common.near.take().filter(|near| near.in_label) else {
        return;
    };
    let added = format!("{LABEL_SEPARATOR}{}", near.street.trim());
    let from = if common.label.starts_with(&common.name) {
        common.name.len()
    } else {
        0
    };
    let Some(at) = common.label[from..].find(&added).map(|at| from + at) else {
        return;
    };
    let end = common.label[..at + added.len()].chars().count();
    common.label.replace_range(at..at + added.len(), "");
    let added = added.chars().count();
    for highlight in highlights
        .iter_mut()
        .filter(|highlight| highlight.start >= end)
    {
        highlight.start -= added;
        highlight.end -= added;
    }
}

fn add_after_name(common: &mut Common, highlights: &mut [Highlight], added: &str) {
    let Some(rest) = common.label.strip_prefix(common.name.as_str()) else {
        return;
    };
    common.label = format!("{}{added}{rest}", common.name);
    let (at, added) = (common.name.chars().count(), added.chars().count());
    for highlight in highlights
        .iter_mut()
        .filter(|highlight| highlight.start >= at)
    {
        highlight.start += added;
        highlight.end += added;
    }
}

fn common(
    contexts: &mut Contexts,
    record_id: RowIndex,
    summary: Summary,
    accuracy: Accuracy,
    covering: &Covering,
) -> Result<Common> {
    let layer = Layer::parse(&summary.layer).ok_or_else(|| {
        Error::Inconsistent(format!(
            "record {record_id} has unknown layer {}",
            summary.layer
        ))
    })?;
    let tiger_estimate = summary.source.dataset == crate::pack::tiger::DATASET;
    let tiger_number = summary
        .address
        .housenumber
        .as_deref()
        .filter(|_| tiger_estimate)
        .and_then(|number| number.parse().ok());
    let tiger_range = match tiger_number {
        Some(number) => contexts
            .pack
            .tiger_ranges
            .for_street(record_id)?
            .into_iter()
            .find(|range| range.id(number) == summary.id),
        None => None,
    };
    let address = summary.address.with_parts();
    let near = match summary.point {
        Some(point) if layer == Layer::Poi && !address.names_a_street() => {
            near(contexts.pack, record_id, [point.lon, point.lat])?
        }
        _ => None,
    };
    let context = contexts.named(covering)?;
    let stored_address = layer == Layer::Address
        && !summary.id.starts_with("derived:")
        && accuracy != Accuracy::Interpolated;
    let zcta_postcode =
        (stored_address && address.postcode.is_none() && summary.street_postcode.is_none())
            .then(|| contexts.pack.tiger_zcta.postcode(record_id))
            .transpose()?
            .flatten();
    let side = |direction| {
        tiger_range.map_or(Ok(None), |range| {
            contexts
                .pack
                .tiger_side_blocks
                .code(range.side_key(direction))
        })
    };
    let tiger_block = if stored_address {
        contexts.pack.tiger_blocks.code(record_id)?
    } else {
        tiger_range.map_or(Ok(None), |range| side(range.side))?
    };
    let tiger_block_2010 = stored_address
        .then(|| contexts.pack.tiger_historical.code(record_id))
        .transpose()?
        .flatten();
    let street_names = match (layer, &tiger_range) {
        (Layer::Street, _) => contexts.pack.street_names(record_id)?,
        (_, Some(range)) => contexts.pack.street_names(range.street)?,
        _ => LanguageNames::new(),
    };
    let tiger_block_left = side(b'L')?;
    let tiger_block_right = side(b'R')?;
    let mut around = covering.with_the_areas_nearby();
    around.extend(contexts.pack.enclosing_areas(record_id)?);
    Ok(Common {
        tiger_range,
        tiger_block,
        tiger_block_2010,
        tiger_block_left,
        tiger_block_right,
        id: summary.id,
        code: layer
            .is_context()
            .then(|| contexts.code(record_id))
            .flatten(),
        layer,
        accuracy,
        name: summary.name,
        label: summary.label,
        category: summary.category,
        road_class: summary.road_class,
        brand: summary.brand,
        contact: summary.contact,
        opening_hours: summary.opening_hours,
        bbox: if tiger_estimate { None } else { summary.bbox },
        timezone: if tiger_estimate {
            None
        } else {
            summary.timezone
        },
        cuisine: crate::record::cuisines(&summary.tags),
        street_postcode: summary.street_postcode,
        zcta_postcode,
        building: summary.building,
        access: summary.access,
        address_lines: crate::address_template::lines::address_lines(layer, &address, &context),
        address,
        near,
        context,
        hierarchy: Vec::new(),
        covering: covering.clone(),
        territories: (contexts.pack.territories(record_id, &around).copied()).collect(),
        source: Source {
            dataset: summary.source.dataset,
        },
        translations: None,
        record_id: Some(record_id),
        local_name: None,
        street_names,
        street_language: None,
    })
}

fn name_stated_parts(contexts: &mut Contexts, common: &mut Common) -> Result<Vec<Moved>> {
    let areas = common
        .context
        .areas()
        .map(|area| (area.record_id, area.name.clone()))
        .collect::<Vec<_>>();
    let mut renamed = Vec::new();
    for part in common.address.area_names_mut() {
        if areas
            .iter()
            .any(|(record_id, name)| part == name || contexts.is_code(*record_id, part))
        {
            continue;
        }
        for (record_id, name) in &areas {
            if contexts.names_area(*record_id, part)? {
                renamed.push((std::mem::replace(part, name.clone()), name.clone()));
                break;
            }
        }
    }
    if renamed.is_empty() {
        return Ok(Vec::new());
    }
    common.address_lines = crate::address_template::lines::address_lines(
        common.layer,
        &common.address,
        &common.context,
    );
    let (label, moved) = relabel(&common.label, &renamed);
    common.label = label;
    Ok(moved)
}

/// The result columns of one forward feature, by name, in the order
/// `geocode batch` writes them. With no feature the same columns come back
/// empty, so this is also the one list of column names.
///
/// ```
/// use open_geocode::api::flat_columns;
///
/// let columns = flat_columns(None);
/// assert_eq!(columns[0].0, "confidence");
/// assert!(columns.iter().all(|(_, value)| value.is_empty()));
/// ```
pub fn flat_columns(feature: Option<&ForwardFeature>) -> Vec<(&'static str, String)> {
    flat(
        feature.map(|feature| (&feature.properties.common, feature.geometry.coordinates)),
        feature.and_then(|feature| feature.properties.confidence.map(|value| value.to_string())),
    )
}

pub fn reverse_flat_columns(feature: Option<&ReverseFeature>) -> Vec<(&'static str, String)> {
    flat(
        feature.map(|feature| (&feature.properties.common, feature.geometry.coordinates)),
        None,
    )
}

fn flat(
    feature: Option<(&Common, [f64; 2])>,
    confidence: Option<String>,
) -> Vec<(&'static str, String)> {
    let common = feature.map(|(common, _)| common);
    let field =
        |value: &dyn Fn(&Common) -> Option<String>| common.and_then(value).unwrap_or_default();
    let area = |area: fn(&Context) -> &Option<ContextArea>| {
        common
            .and_then(|common| area(&common.context).as_ref())
            .map(|area| area.name.clone())
            .unwrap_or_default()
    };
    let coordinate = |index: usize| {
        feature
            .map(|(_, coordinates)| format!("{:.7}", coordinates[index]))
            .unwrap_or_default()
    };
    vec![
        ("confidence", confidence.unwrap_or_default()),
        ("id", field(&|p| Some(p.id.clone()))),
        ("layer", field(&|p| Some(p.layer.as_str().to_string()))),
        (
            "accuracy",
            field(&|p| Some(p.accuracy.as_str().to_string())),
        ),
        ("name", field(&|p| Some(p.name.clone()))),
        ("label", field(&|p| Some(p.label.clone()))),
        ("category", field(&|p| p.category.clone())),
        (
            "brand",
            field(&|p| p.brand.as_ref().map(|brand| brand.name.clone())),
        ),
        (
            "road_class",
            field(&|p| p.road_class.map(|class| class.as_str().to_string())),
        ),
        ("lat", coordinate(1)),
        ("lon", coordinate(0)),
        (
            "bbox",
            field(&|p| {
                p.bbox
                    .map(|bbox| bbox.map(|side| format!("{side:.7}")).join(","))
            }),
        ),
        ("timezone", field(&|p| p.timezone.clone())),
        (
            "access",
            field(&|p| {
                let points = p
                    .access
                    .iter()
                    .map(|point| format!("{:.7},{:.7},{}", point.lon, point.lat, point.kind));
                Some(points.collect::<Vec<_>>().join("; "))
            }),
        ),
        (
            "address_housenumber",
            field(&|p| p.address.housenumber.clone()),
        ),
        ("address_unit", field(&|p| p.address.unit.clone())),
        ("address_street", field(&|p| p.address.street.clone())),
        ("address_place", field(&|p| p.address.place.clone())),
        (
            "address_areas",
            field(&|p| Some(p.address.areas.join("; "))),
        ),
        ("address_locality", field(&|p| p.address.locality.clone())),
        ("address_region", field(&|p| p.address.region.clone())),
        ("address_postcode", field(&|p| p.address.postcode.clone())),
        ("address_country", field(&|p| p.address.country.clone())),
        (
            "address_lines",
            field(&|p| Some(p.address_lines.join("; "))),
        ),
        (
            "context_neighbourhood",
            area(|context| &context.neighbourhood),
        ),
        ("context_locality", area(|context| &context.locality)),
        ("context_district", area(|context| &context.district)),
        ("context_region", area(|context| &context.region)),
        ("context_country", area(|context| &context.country)),
        ("context_place", area(|context| &context.place)),
        ("source_dataset", field(&|p| Some(p.source.dataset.clone()))),
    ]
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::{
        http::{server::router_tests::state_for, test_reply::get_ok},
        pack::fixture::PackFixture,
        record::StreetRecord,
        search::test_corpus::{KINDS, NAMED_STREETS},
        test_support::TempDir,
        util::random::SplitMix64,
    };

    const WRITTEN: [&str; 6] = ["Vosk", "Орла", "Ζερμ", "نبرو", "קלומ", "झरीप"];

    fn made_up(random: &mut SplitMix64, words: usize) -> String {
        let script = WRITTEN[random.below(WRITTEN.len())]
            .chars()
            .collect::<Vec<_>>();
        let word = |random: &mut SplitMix64| {
            (0..5 + random.below(4))
                .map(|_| script[random.below(script.len())])
                .collect::<String>()
        };
        (0..words)
            .map(|_| word(random))
            .collect::<Vec<_>>()
            .join(" ")
    }

    struct Spot {
        shop: RowIndex,
        name: String,
        stated: Option<String>,
        houses: Vec<(f64, String, String)>,
        road: Option<(f64, String)>,
    }

    fn spots(dir: &TempDir) -> (Reader, Vec<Spot>) {
        use crate::http::test_records::{address, house, poi};

        const M: f64 = 1.0 / 111_195.0;
        const DIGITS: [&str; 4] = ["0123456789", "٠١٢٣٤٥٦٧٨٩", "۰۱۲۳۴۵۶۷۸۹", "०१२३४५६७८९"];
        const NO_NUMBERS: [&str; 6] = ["Branch", "s/n", "Planta Baja", "ساختمان", "ब्लॉक", "南口"];
        let mut random = SplitMix64(1507);
        let mut writer = PackFixture::create(dir).expect("writer");
        let mut spots = Vec::new();
        for at in 0..300_i64 {
            let (lon, id) = (-20.0 + at as f64 * 0.05, 100 * at);
            let mut houses = Vec::new();
            for nth in 0..random.below(4) as i64 {
                let away = 1.5 + random.below(120) as f64;
                let (number, street) = (1 + random.below(300), made_up(&mut random, 2));
                let digits = DIGITS[random.below(DIGITS.len())]
                    .chars()
                    .collect::<Vec<_>>();
                let number = (number.to_string().bytes())
                    .map(|digit| digits[usize::from(digit - b'0')])
                    .collect::<String>();
                let record = house(id + 10 + nth, [lon, away * M], address(&number, &street));
                writer.add(&record.into(), None).expect("house");
                houses.push((away, format!("{number} {street}"), street));
            }
            if random.chance(0.4) {
                let word = NO_NUMBERS[random.below(NO_NUMBERS.len())];
                let stated = address(word, &made_up(&mut random, 2));
                let record = house(id + 20, [lon, 0.5 * M], stated);
                writer
                    .add(&record.into(), None)
                    .expect("a house without a number");
            }
            let road = random.chance(0.8).then(|| {
                let (away, name) = (1.5 + random.below(180) as f64, made_up(&mut random, 2));
                let lat = -away * M;
                let record = StreetRecord {
                    name: name.clone(),
                    road_class: RoadClass::Residential,
                    alt_names: Vec::new(),
                    locality: None,
                    geometry: geojson::Geometry::new(geojson::GeometryValue::LineString {
                        coordinates: vec![
                            vec![lon - 0.001, lat].into(),
                            vec![lon + 0.001, lat].into(),
                        ],
                    }),
                    representative_point: [lon, lat],
                    source: crate::record::SourceProvenance::osm(ObjectType::Way, id + 2),
                    other_ways: Default::default(),
                    language_names: LanguageNames::new(),
                };
                writer.add(&record.into(), None).expect("road");
                (away, name)
            });
            let mut name = made_up(&mut random, 1);
            if let Some((_, _, street)) = houses.first()
                && random.chance(0.2)
            {
                name = format!("{name} {street}");
            }
            let mut record = poi(id + 1, &name, "amenity:cafe", [lon, 0.0]);
            let stated = random.chance(0.3).then(|| made_up(&mut random, 2));
            record.address = stated.as_deref().map(|street| address("7", street));
            let shop = writer.add(&record.into(), None).expect("shop");
            spots.push(Spot {
                shop,
                name,
                stated,
                houses,
                road,
            });
        }
        writer.finish().expect("Pack");
        (Reader::open(dir).expect("open"), spots)
    }

    #[test]
    fn a_place_that_states_no_address_says_what_stands_closest() {
        let dir = TempDir::new("near");
        let (pack, spots) = spots(&dir);
        let mut seen = BTreeMap::<&str, usize>::new();
        for spot in &spots {
            let summary = pack.record_summary(spot.shop).expect("summary");
            let mut hit = TextSearchHit::of_record(spot.shop, summary);
            let letters = spot.name.chars().count();
            hit.highlights = vec![Highlight {
                start: 0,
                end: letters,
            }];
            let answer = forward_feature(&mut Contexts::new(&pack), hit).expect("answer");
            let common = &answer.properties.common;
            let house = (spot.houses.iter())
                .filter(|(away, ..)| *away < NEAR_ADDRESS_M)
                .min_by(|one, other| one.0.total_cmp(&other.0));
            let road = (spot.road.as_ref()).filter(|(away, _)| *away < NEAR_STREET_M);
            let expected = match (&spot.stated, house, road) {
                (None, Some((away, line, street)), _) => {
                    Some((Layer::Address, line, street, *away))
                }
                (None, None, Some((away, street))) => Some((Layer::Street, street, street, *away)),
                (Some(_), ..) | (None, None, None) => None,
            };
            let case = match (&spot.stated, &expected) {
                (Some(_), _) => "stated",
                (None, Some((Layer::Address, ..))) => "address",
                (None, Some(_)) => "street",
                (None, None) => "nothing",
            };
            *seen.entry(case).or_default() += 1;
            assert_eq!(common.near.is_some(), expected.is_some(), "{common:?}");
            assert_eq!(
                common.address.street, spot.stated,
                "what stands close is never given as the place's own address"
            );
            let Some((near, (layer, line, street, away))) = common.near.as_ref().zip(expected)
            else {
                let stated = (spot.stated.iter()).map(|street| format!(", 7 {street}"));
                let label = std::iter::once(spot.name.clone()).chain(stated);
                assert_eq!(common.label, label.collect::<String>());
                continue;
            };
            assert_eq!((near.layer, &near.name), (layer, line), "{common:?}");
            assert!((near.distance_m - away).abs() < 0.5, "{near:?} at {away}");
            let label = if spot.name.ends_with(street.as_str()) {
                *seen.entry("named after it").or_default() += 1;
                spot.name.clone()
            } else {
                format!("{}, {street}", spot.name)
            };
            assert_eq!(common.label, label, "the street is said once");
        }
        for case in ["stated", "address", "street", "nothing", "named after it"] {
            assert!(seen.get(case).is_some_and(|count| *count > 8), "{seen:?}");
        }
    }

    #[test]
    fn a_street_put_into_a_label_moves_what_is_marked_after_it() {
        let dir = TempDir::new("near-marks");
        let (pack, spots) = spots(&dir);
        let mut moved = 0;
        for spot in &spots {
            let mut summary = pack.record_summary(spot.shop).expect("summary");
            summary.label += ", Ünterwald";
            let marked = |label: &str, marks: &[Highlight]| {
                let letters = label.chars().collect::<Vec<_>>();
                (marks.iter())
                    .map(|mark| letters[mark.start..mark.end].iter().collect::<String>())
                    .collect::<Vec<_>>()
            };
            let (first, all) = (spot.name.chars().count(), summary.label.chars().count());
            let marks = vec![
                Highlight { start: 0, end: 2 },
                Highlight {
                    start: 1,
                    end: first,
                },
                Highlight {
                    start: all - 9,
                    end: all,
                },
            ];
            let before = (summary.label.clone(), marked(&summary.label, &marks));
            let given = marks.clone();
            let mut hit = TextSearchHit::of_record(spot.shop, summary);
            hit.highlights = marks;
            let mut answer = forward_feature(&mut Contexts::new(&pack), hit).expect("answer");
            let properties = &mut answer.properties;
            let label = &properties.common.label;
            assert_eq!(marked(label, &properties.highlights), before.1);
            moved += usize::from(*label != before.0);
            if moved % 2 == 0 {
                let kind = " (cafe)";
                add_after_name(&mut properties.common, &mut properties.highlights, kind);
                leave_out_what_is_near(&mut properties.common, &mut properties.highlights);
                let label = &mut properties.common.label;
                *label = label.replacen(kind, "", 1);
            } else {
                let marks = &mut properties.highlights;
                leave_out_what_is_near(&mut properties.common, marks);
                assert_eq!(*marks, given);
            }
            assert_eq!(properties.common.label, before.0);
            assert_eq!(properties.common.near, None);
        }
        assert!(moved > 50, "{moved} labels gained a street");
    }

    #[test]
    fn the_street_close_to_a_place_is_named_in_the_language_asked() {
        let (dir, streets) = &*NAMED_STREETS;
        let pack = Reader::open(dir).expect("open");
        let mut renamed = 0;
        for street in streets {
            for (code, named) in &street.names {
                let summary = Summary {
                    label: format!("Vosmaer, {}, Ünterwald", street.name),
                    name: "Vosmaer".into(),
                    ..pack
                        .record_summary(0)
                        .expect("any record gives the other fields")
                };
                let mut common = common(
                    &mut Contexts::new(&pack),
                    0,
                    summary,
                    Accuracy::Rooftop,
                    &Covering::default(),
                )
                .expect("common");
                common.layer = Layer::Poi;
                common.record_id = None;
                common.address = Address::default();
                common.near = Some(Near {
                    id: "osm:node:1".into(),
                    layer: Layer::Address,
                    name: format!("12 {}", street.name),
                    distance_m: 3.0,
                    housenumber: Some("12".into()),
                    street: street.name.clone(),
                    in_label: true,
                });
                common.street_names.clone_from(&street.names);
                let languages = Languages::parse(code).expect("a code");
                localize_common(&pack, &mut common, &languages, false);
                let near = common.near.as_ref().expect("near");
                assert_eq!(near.name, format!("12 {named}"));
                assert_eq!(common.label, format!("Vosmaer, {named}, Ünterwald"));
                assert_eq!(common.name, "Vosmaer");
                assert!(common.address.is_empty());
                leave_out_what_is_near(&mut common, &mut []);
                assert_eq!(common.label, "Vosmaer, Ünterwald");
                renamed += usize::from(*named != street.name);
            }
        }
        assert!(renamed > 10, "{renamed} streets have another name");
    }

    #[test]
    fn a_label_names_its_parts_as_lang_does_and_its_highlights_follow() {
        let renamed = [("Monaco".to_string(), "Монако-Вилль".to_string())];
        let (label, moved) = relabel("Casino, Place du Casino, Monaco, 98000, MC", &renamed);
        assert_eq!(label, "Casino, Place du Casino, Монако-Вилль, 98000, MC");
        let mut highlights = vec![
            Highlight { start: 0, end: 3 },
            Highlight { start: 25, end: 28 },
            Highlight { start: 33, end: 38 },
        ];
        move_highlights(&mut highlights, &moved);
        assert_eq!(
            highlights,
            [
                Highlight { start: 0, end: 3 },
                Highlight { start: 39, end: 44 }
            ]
        );
    }

    fn renamed_answer(local: &Value, named: &str) -> Value {
        let mut answer = local.clone();
        let found = &mut answer["properties"];
        let street = found["address"]["street"]
            .as_str()
            .expect("street")
            .to_string();
        let number = found["address"]["housenumber"]
            .as_str()
            .expect("number")
            .to_string();
        let [from, to] = [&street, named].map(|street| format!("{number} {street}"));
        let label = found["label"].as_str().expect("label").to_string();
        let (before, line) = match found["name"].as_str().expect("name") {
            shop if found["layer"] == "poi" => label.split_at(shop.len() + ", ".len()),
            _ => ("", label.as_str()),
        };
        if let Some(after) = line.strip_prefix(&from) {
            found["label"] = json!(format!("{before}{to}{after}"));
        } else {
            assert_eq!(found["layer"], "poi", "a house label opens with the house");
        }
        if found["name"] == json!(from) {
            found["name"] = json!(to);
        }
        found["address"]["street"] = json!(named);
        answer
    }

    fn without_split(answer: &Value) -> Value {
        let mut answer = answer.clone();
        let found = &mut answer["properties"];
        for (of, field) in [
            ("address", "street_parts"),
            ("", "address_lines"),
            ("", "highlights"),
        ] {
            let holder = if of.is_empty() {
                &mut *found
            } else {
                &mut found[of]
            };
            holder.as_object_mut().expect("object").remove(field);
        }
        answer
    }

    #[tokio::test]
    async fn every_vendor_names_the_street_in_the_language_and_keeps_the_number() {
        let mut random = SplitMix64(299);
        let (dir, streets) = &*NAMED_STREETS;
        let router = crate::runtime::build_router(state_for(dir, true), None, None);
        let component = |answer: &Value, kind: &str| {
            answer["results"][0]["addressComponents"]
                .as_array()
                .and_then(|parts| parts.iter().find(|part| part["types"][0] == kind))
                .map_or(Value::Null, |part| part["longText"].clone())
        };
        let read = |vendor: &str, answer: &Value| match vendor {
            "google" => (
                component(answer, "street_number"),
                component(answer, "route"),
                answer["results"][0]["location"]["longitude"].as_f64(),
            ),
            "mapbox" => {
                let found = &answer["features"][0];
                let address = &found["properties"]["context"]["address"];
                (
                    address["address_number"].clone(),
                    address["street_name"].clone(),
                    found["geometry"]["coordinates"][0].as_f64(),
                )
            }
            _ => {
                let found = &answer["items"][0];
                (
                    found["address"]["houseNumber"].clone(),
                    found["address"]["street"].clone(),
                    found["position"]["lng"].as_f64(),
                )
            }
        };
        let mut renamed = std::collections::BTreeSet::new();
        for street in streets.iter().filter(|street| street.kind != "poi") {
            let (lon, lat) = (street.beside(), street.lat);
            let text = format!("{} {}, {}", street.number, street.name, street.town);
            let text = |field: &str| {
                serde_urlencoded::to_string([(field, text.as_str())]).expect("a query")
            };
            for (vendor, way, uri, lang) in [
                (
                    "google",
                    "forward",
                    format!("/compat/google/v4/geocode/address?{}", text("addressQuery")),
                    "languageCode",
                ),
                (
                    "google",
                    "reverse",
                    format!("/compat/google/v4/geocode/location/{lat},{lon}?"),
                    "languageCode",
                ),
                (
                    "mapbox",
                    "forward",
                    format!("/compat/mapbox/search/geocode/v6/forward?{}", text("q")),
                    "language",
                ),
                (
                    "mapbox",
                    "reverse",
                    format!(
                        "/compat/mapbox/search/geocode/v6/reverse?longitude={lon}&latitude={lat}"
                    ),
                    "language",
                ),
                (
                    "here",
                    "forward",
                    format!("/compat/here/v1/geocode?{}", text("q")),
                    "lang",
                ),
                (
                    "here",
                    "reverse",
                    format!("/compat/here/v1/revgeocode?at={lat},{lon}"),
                    "lang",
                ),
            ] {
                let (number, local, at) = read(vendor, &get_ok(&router, &uri).await);
                if number.is_null() || !at.is_some_and(|at| (at - lon).abs() < 0.01) {
                    continue;
                }
                let [code, _] = street.two_codes(&mut random);
                let held = street.names.iter().find(|(held, _)| held == code);
                let expected = held.map_or_else(|| local.clone(), |(_, named)| json!(named));
                let answer = get_ok(&router, format!("{uri}&{lang}={code}")).await;
                assert_eq!(
                    read(vendor, &answer),
                    (number, expected.clone(), at),
                    "{uri} {code} {}",
                    street.kind
                );
                if expected != local {
                    renamed.insert((vendor, way, street.kind));
                }
            }
        }
        let every = ["google", "here", "mapbox"]
            .into_iter()
            .flat_map(|vendor| ["forward", "reverse"].map(|way| (vendor, way)))
            .flat_map(|(vendor, way)| {
                KINDS
                    .into_iter()
                    .filter(|kind| *kind != "poi")
                    .map(move |kind| (vendor, way, kind))
            })
            .collect();
        assert_eq!(renamed, every);
    }

    #[tokio::test]
    async fn lang_changes_the_street_of_an_answer_and_nothing_else() {
        let mut random = SplitMix64(300);
        let (dir, streets) = &*NAMED_STREETS;
        let router = crate::runtime::build_router(state_for(dir, true), None, None);
        let first = async |uri: String| get_ok(&router, uri).await["features"][0].clone();
        let mut renamed = BTreeMap::<(&str, &str), usize>::new();
        for street in streets {
            let encoded =
                |text: String| serde_urlencoded::to_string([("q", text)]).expect("a query");
            let (layer, asked) = match street.kind {
                "poi" => (
                    "&layer=poi",
                    format!("/autocomplete?{}", encoded(street.shop.clone())),
                ),
                _ => (
                    "",
                    format!(
                        "/geocode?{}",
                        encoded(format!(
                            "{} {}, {}",
                            street.number, street.name, street.town
                        ))
                    ),
                ),
            };
            let at = format!("/reverse?lon={}&lat={}{layer}", street.beside(), street.lat);
            let reversed = first(at.clone()).await;
            let found = first(asked.clone()).await;
            for code in street.two_codes(&mut random) {
                let held = street.names.iter().find(|(held, _)| held == code);
                for (way, uri, local) in [("reverse", &at, &reversed), ("forward", &asked, &found)]
                {
                    let at = local["geometry"]["coordinates"][0].as_f64();
                    if local["properties"]["address"]["housenumber"].is_null()
                        || !at.is_some_and(|at| (at - street.lon).abs() < 0.01)
                    {
                        continue;
                    }
                    let answer = first(format!("{uri}&lang={code}")).await;
                    let context = format!("{} {way} {code} {}", street.kind, street.name);
                    let Some((_, named)) = held else {
                        assert_eq!(answer, *local, "{context}");
                        continue;
                    };
                    assert_eq!(
                        without_split(&answer),
                        without_split(&renamed_answer(local, named)),
                        "{context}"
                    );
                    let before = local["properties"]["address"]["street"]
                        .as_str()
                        .expect("street");
                    assert_eq!(
                        answer["properties"]["address_lines"].to_string(),
                        local["properties"]["address_lines"]
                            .to_string()
                            .replacen(before, named, 1),
                        "{context}"
                    );
                    if local["properties"]["address"]["street"] != json!(named) {
                        *renamed.entry((street.kind, way)).or_default() += 1;
                    }
                }
            }
        }
        let seen = renamed.keys().copied().collect::<Vec<_>>();
        let mut every = KINDS
            .into_iter()
            .flat_map(|kind| [(kind, "forward"), (kind, "reverse")])
            .collect::<Vec<_>>();
        every.sort_unstable();
        assert_eq!(seen, every);
    }

    #[test]
    fn a_renamed_street_leaves_a_town_of_the_same_name_in_the_label() {
        let own = [("Wien".to_string(), "Vienna Road".to_string())];
        assert_eq!(relabel_own("Wien, Wien", &own, &[]).0, "Vienna Road, Wien");
        let own = [("5 A, B".to_string(), "5 C".to_string())];
        assert_eq!(relabel_own("5 A, B, Wien", &own, &[]).0, "5 C, Wien");
    }

    const TWENTY: [&str; MAX_LANGUAGES] = [
        "ar", "bg", "cs", "da", "de", "el", "en", "es", "et", "fi", "fr", "he", "hu", "it", "ja",
        "ko", "nl", "pl", "pt", "ru",
    ];

    #[test]
    fn lang_takes_up_to_twenty_distinct_languages() {
        let languages = Languages::parse(&TWENTY.join(",")).expect("twenty is the cap");
        assert_eq!(languages.codes(), TWENTY);

        let twenty_one = format!("{},sv", TWENTY.join(","));
        assert_eq!(
            Languages::parse(&twenty_one),
            Err(LanguagesError::TooMany(21))
        );
    }

    #[test]
    fn repeats_drop_before_the_cap_counts_and_the_first_spelling_stays() {
        let repeated = format!("{},DE,de,Ar,ar", TWENTY.join(","));
        let languages = Languages::parse(&repeated).expect("repeats count once");
        assert_eq!(languages.codes(), TWENTY);

        let languages = Languages::parse("pt-BR, de,PT-br,fr,De").expect("repeats count once");
        assert_eq!(languages.codes(), ["pt-BR", "de", "fr"]);
    }

    #[test]
    fn a_malformed_code_is_named_even_past_the_cap() {
        let twenty_one = format!("{},sv,d3", TWENTY.join(","));
        assert_eq!(
            Languages::parse(&twenty_one),
            Err(LanguagesError::NotACode("d3".to_string()))
        );
    }

    #[test]
    fn an_answer_credits_openstreetmap_and_each_imported_data_set_it_holds() {
        use crate::reverse::tests::{BUENOS_AIRES, REVERSE_SPOTS};

        let pack = std::sync::Arc::new(Reader::open(&REVERSE_SPOTS.dir).expect("pack"));
        let geocoder =
            reverse::PackReverseGeocoder::from_pack(std::sync::Arc::clone(&pack)).expect("reverse");
        let [lon, lat] = BUENOS_AIRES;
        let response = geocoder
            .reverse(reverse::ReverseOptions::at(lon, lat))
            .expect("answer");
        let collection = reverse_collection(&pack, &response).expect("collection");
        let credits = serde_json::to_value(&collection.geocoding.attribution).expect("json");
        assert_eq!(
            credits,
            json!([
                {
                    "text": "© OpenStreetMap contributors",
                    "licence": "ODbL 1.0",
                    "url": "https://www.openstreetmap.org/copyright"
                },
                {
                    "text": "OpenAddresses ar/c/city_of_buenos_aires",
                    "licence": "CC BY 2.5 AR",
                    "url": "https://creativecommons.org/licenses/by/2.5/ar"
                }
            ])
        );
    }

    fn source(object_type: Option<ObjectType>) -> records::Source {
        records::Source {
            dataset: "osm".to_string(),
            object_type,
            object_id: object_type.map(|_| 1),
            derived_from: None,
            record_count: None,
        }
    }

    #[test]
    fn accuracy_says_how_the_point_relates_to_the_thing() {
        let node = source(Some(ObjectType::Node));
        let way = source(Some(ObjectType::Way));
        let derived = source(None);
        for (precision, source, accuracy) in [
            (records::PointPrecision::Point, &node, Accuracy::Rooftop),
            (
                records::PointPrecision::Estimated,
                &derived,
                Accuracy::Interpolated,
            ),
            (
                records::PointPrecision::RepresentativePoint,
                &way,
                Accuracy::Street,
            ),
            (records::PointPrecision::Centroid, &way, Accuracy::Centroid),
            (
                records::PointPrecision::Centroid,
                &node,
                Accuracy::Approximate,
            ),
            (
                records::PointPrecision::Centroid,
                &derived,
                Accuracy::Approximate,
            ),
        ] {
            assert_eq!(Accuracy::of(precision, source), accuracy, "{precision:?}");
        }
    }

    #[test]
    fn address_keeps_only_what_the_record_states() {
        let address = Address::from(&AddressComponents {
            block_number_len: None,
            number: "12".to_string(),
            street: Some("King Street West".to_string()),
            place: None,
            unit: Some(" ".to_string()),
            locality: Some(String::new()),
            areas: vec!["Old Town".to_string(), String::new()],
            region: None,
            postcode: Some("M5V 1A1".to_string()),
            country: None,
        });
        assert_eq!(
            serde_json::to_value(&address).expect("address JSON"),
            json!({
                "housenumber": "12",
                "street": "King Street West",
                "areas": ["Old Town"],
                "postcode": "M5V 1A1",
            })
        );
        assert!(Address::default().is_empty());
    }
}
