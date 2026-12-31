use crate::{text_index::compact_postcode, util::fold::search_key, util::geo::haversine_m};
use std::collections::BTreeMap;

pub use crate::record::chain::AreaSource;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// A range of a result's `label` that the typed text matched.
///
/// `start` and `end` count Unicode scalar values from the start of the
/// label, `end` exclusive. They are not bytes and not UTF-16 code units, so
/// a client converts them to the offsets its strings use.
///
/// Search matches typed words against the record, not against the label,
/// so each typed word is placed by finding it again in the label, cut into
/// words and folded as the index folds text. `elysee` marks `Élysée`. A
/// word still being typed marks only the letters typed so far, and a word
/// matched through a typo marks the whole label word.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Highlight {
    pub start: usize,
    pub end: usize,
}

/// How each address part a query states matched one result. A part the
/// query does not state is absent, whatever the result holds for it. Every
/// result fills in parts the query left out, so naming them says nothing.
/// The query's parts are the ones its reading labels, so no query states a
/// district. A `country` filter states the country too. A query that is
/// wholly one of a place's names states the part that place is, its
/// `locality` for a town or a county, its `region`, `postcode`, `country`
/// or `street`, and that part is `matched`.
///
/// What judges each part is listed below.
///
/// - `housenumber`: `matched` when the result states the number.
///   `partial` when the number is placed on a range or between its
///   neighbours, or the result states the number the stated one starts
///   with (`407` for `407a`). `unmatched` when a street or an area answers
///   for it.
/// - `street`: the query's street words against the words of the result's
///   street, as search counts typos. `matched` when the street has each
///   word, the word an abbreviation stands for, or its abbreviation
///   (`Street` for a street written `St`), and the query writes every word
///   of the street but its type. `partial` when a word is a typo away or
///   missing, or the street has a word the query leaves out (`South Main
///   Street` for `Main St`). `unmatched` when it has none of them or the
///   result has no street.
/// - `unit`: `matched` when the result states the unit, else `unmatched`.
/// - `locality`: `matched` when an area the result lies in has the name.
///   `partial` when the name is read through a typo, is the postal town of
///   the stated postcode, or is a settlement mapped as a point beside the
///   result, and on a town or county result whose name has a word the
///   query leaves out (`East Providence` for `Providence`). `unmatched` when the result lies elsewhere or the Pack does
///   not know the name.
/// - `region` and `country`: `matched` when the result lies in the one
///   named, or in a country the `country` filter names. `partial` when the
///   name is read through a typo. `unmatched` when the Pack does not know
///   the name.
/// - `postcode`: `matched` when the result or its street states the
///   postcode. `partial` when one starts the other, or the result only
///   lies where the postcode does. `unmatched` when the result states
///   another or nothing places it.
///
/// On a `fallback` result the parts the area answers for are judged, and
/// every other stated part is `unmatched`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct QueryMatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub housenumber: Option<PartMatch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub street: Option<PartMatch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<PartMatch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locality: Option<PartMatch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<PartMatch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub postcode: Option<PartMatch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub country: Option<PartMatch>,
}

impl QueryMatch {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// How one stated address part matched a result, best first.
///
/// - `matched`: the result has the value the query states, after
///   normalisation such as case, accents and abbreviations.
/// - `partial`: the result's value differs and was accepted as the same.
/// - `unmatched`: the result does not have the part, has another value, or
///   nothing says it has the stated one.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum PartMatch {
    Matched,
    Partial,
    Unmatched,
}

/// How precisely the coordinates locate the result, most precise first.
///
/// - `rooftop`: the address or POI itself.
/// - `interpolated`: a house number placed between known neighbours.
/// - `street`: a point on the street.
/// - `centroid`: the centre of a mapped area.
/// - `approximate`: a point standing for something larger, such as a town
///   or postcode.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Accuracy {
    Rooftop,
    Interpolated,
    Street,
    Centroid,
    Approximate,
}

/// Address parts stated by the source record. Parts the record omits are
/// absent, not filled in from `context`. With `lang`, the street and the
/// areas are named in the language asked, where the Pack has that name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, ToSchema)]
pub struct Address {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub housenumber: Option<String>,
    #[serde(skip)]
    pub(crate) block_number_len: Option<std::num::NonZeroU16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub street: Option<String>,
    /// Named place the house number belongs to where there is no street
    /// (OSM `addr:place`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub place: Option<String>,
    /// Areas below the locality, outermost first (OSM `addr:suburb`,
    /// `addr:quarter`, `addr:neighbourhood`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub areas: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locality: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub postcode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub country: Option<String>,
    /// `street` split into its parts as written. Absent when the street has
    /// no type or direction to split off, such as `Broadway`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub street_parts: Option<StreetParts>,
}

/// The parts of a street name, as written: `W Main St N` is the prefix `W`,
/// the name `Main`, the type `St` and the suffix `N`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, ToSchema)]
pub struct StreetParts {
    /// Direction before the name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    /// The street's own name, without its type and directions.
    pub name: String,
    /// Street type, such as `Street` or `Ave`.
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Direction after the name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suffix: Option<String>,
}

/// Containing areas, one per tier, most specific first. A tier the country
/// does not map is absent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, ToSchema)]
pub struct Context {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subneighbourhood: Option<ContextArea>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub neighbourhood: Option<ContextArea>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sublocality: Option<ContextArea>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locality: Option<ContextArea>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subdistrict: Option<ContextArea>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub district: Option<ContextArea>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subregion: Option<ContextArea>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<ContextArea>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub country: Option<ContextArea>,
    /// Named area outside the administrative levels, usually an island.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub place: Option<ContextArea>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct ContextArea {
    /// Stable ID from the source data, as in a result's `id`.
    pub id: String,
    pub name: String,
    /// ISO code of the area. On `country` its ISO 3166-1 alpha-2 code, such
    /// as `NZ`. On an area below it, its ISO 3166-2 code, such as `CA-ON`,
    /// when the source data gives one.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(example = "NZ")]
    pub code: Option<String>,
    /// The area's name in each further language `lang` asks for, by the
    /// code as asked. Present only when `lang` names more than one language
    /// and the area has a name in at least one of the others.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(example = json!({"de": "Genf"}))]
    pub translations: Option<BTreeMap<String, String>>,
    /// Present on `locality` of `context`, and on an area of `hierarchy` that
    /// is near the result and is not known to cover it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<AreaSource>,
    #[serde(skip)]
    pub record_id: u64,
    #[serde(skip)]
    pub settlement_name: bool,
    #[serde(skip)]
    pub local_name: Option<String>,
    #[serde(skip)]
    pub wikidata: Option<u32>,
    #[serde(skip)]
    pub plate_code: Option<String>,
    #[serde(skip)]
    pub census_code: Option<String>,
}

/// One area around a result. `hierarchy` lists every area that covers the
/// result's point, also the areas no `context` field holds. It also lists the
/// areas of `context` that come from the nearest record and are not known to
/// cover the point, each with the source `point`. A point that no area covers
/// lists all areas of that record this way.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct HierarchyArea {
    #[serde(flatten)]
    pub area: ContextArea,
    /// The area's level as OpenStreetMap tags it, which means something else
    /// in every country. Absent on an area without one, such as an island.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(example = 6)]
    pub admin_level: Option<u8>,
    /// The fields of `context` that hold this area, outermost first. Absent
    /// on an area no field holds, and two on a city that is a region too.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schema(value_type = Vec<String>, example = json!(["district"]))]
    pub tiers: Vec<&'static str>,
}

pub(crate) const DISPUTED_HOUSE_RADIUS_M: f64 = 1_000.0;

pub(crate) struct House {
    key: (String, String, Option<String>),
    point: [f64; 2],
    postcode: Option<String>,
    locality: Option<String>,
    accuracy: Accuracy,
    stated: usize,
}

impl House {
    pub(crate) fn from_hit(record: &crate::pack::Summary) -> Option<Self> {
        if record.layer != crate::record::Layer::Address.as_str() {
            return None;
        }
        let point = record.point?;
        Self::new(
            &record.address,
            Accuracy::of(point.precision, &record.source),
            [point.lon, point.lat],
        )
    }

    pub(crate) fn new(address: &Address, accuracy: Accuracy, point: [f64; 2]) -> Option<Self> {
        let street = search_key(address.street.as_deref()?)?;
        let number = search_key(address.housenumber.as_deref()?)?;
        let unit = address.unit.as_deref().and_then(search_key);
        let stated = [
            &address.locality,
            &address.region,
            &address.postcode,
            &address.country,
        ]
        .iter()
        .filter(|part| part.is_some())
        .count();
        Some(Self {
            key: (street, number, unit),
            point,
            postcode: address.postcode.as_deref().and_then(compact_postcode),
            locality: address.locality.as_deref().and_then(search_key),
            accuracy,
            stated,
        })
    }

    pub(crate) fn is_same(&self, other: &Self) -> bool {
        fn differ(left: Option<&String>, right: Option<&String>) -> bool {
            left.zip(right).is_some_and(|(left, right)| left != right)
        }
        let apart = match (&self.postcode, &other.postcode) {
            (Some(left), Some(right)) => left != right,
            _ => differ(self.locality.as_ref(), other.locality.as_ref()),
        };
        self.key == other.key
            && !apart
            && haversine_m(self.point[0], self.point[1], other.point[0], other.point[1])
                <= DISPUTED_HOUSE_RADIUS_M
    }

    pub(crate) fn outranks(&self, held: &Self) -> bool {
        (self.accuracy, std::cmp::Reverse(self.stated))
            < (held.accuracy, std::cmp::Reverse(held.stated))
    }
}
