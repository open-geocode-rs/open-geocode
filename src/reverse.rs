use std::{collections::BTreeSet, path::Path, sync::Arc};

use crate::error::Result;
use serde::Serialize;

use crate::{
    builder::osm::areas::runtime,
    pack::{self, ContextRecord, RowIndex},
    record::{AddressComponents, AddressRecord, InterpolationAddressComponents, Layer, Record},
    record::{PlaceLayer, labels},
    spatial_index,
};

pub const DEFAULT_RADIUS_M: f64 = 30.0;
pub const MAX_RADIUS_M: f64 = 1_000.0;
const CONTEXT_RADIUS_M: f64 = 50_000.0;
const CANDIDATE_LIMIT: usize = 16;
const POSTCODE_CANDIDATE_LIMIT: usize = 6;

#[derive(Debug)]
pub struct PackReverseGeocoder {
    pack: Arc<pack::Reader>,
    spatial: spatial_index::Reader,
    atoms: Option<runtime::Reader>,
}

#[derive(Debug, Clone, Copy)]
pub struct GeocodeOptions {
    pub lon: f64,
    pub lat: f64,
    pub layer: Option<Layer>,
    pub radius_m: f64,
}

impl GeocodeOptions {
    pub const fn at(lon: f64, lat: f64) -> Self {
        Self {
            lon,
            lat,
            layer: None,
            radius_m: DEFAULT_RADIUS_M,
        }
    }
}

#[derive(Debug, Serialize, PartialEq)]
pub struct GeocodeResponse {
    pub lon: f64,
    pub lat: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<GeocodeResult>,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct GeocodeResult {
    pub match_kind: MatchKind,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub primary_record_id: Option<RowIndex>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub distance_m: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub point: Option<Point>,
    #[serde(skip)]
    pub estimated_number: Option<u32>,
    pub context: Context,
    pub evidence: Evidence,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MatchKind {
    ExplicitAddress,
    EstimatedAddress,
    NearestStreet,
    Poi,
    ContextOnly,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Point {
    pub lon: f64,
    pub lat: f64,
    pub precision: PointPrecision,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PointPrecision {
    Point,
    Estimated,
    Street,
    Context,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct Context {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub street: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub place: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub postcode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub neighbourhood: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locality: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub district: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub country: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subneighbourhood: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sublocality: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subdistrict: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subregion: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Evidence {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explicit_address_record_id: Option<RowIndex>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interpolation_record_id: Option<RowIndex>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub street_record_id: Option<RowIndex>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub context_record_ids: Vec<RowIndex>,
    #[serde(skip)]
    pub(crate) atom_areas: Option<[runtime::Hit; PlaceLayer::ALL.len()]>,
}

#[derive(Default)]
struct AtomContext {
    context: Context,
    ids: Vec<RowIndex>,
    hits: Option<[runtime::Hit; PlaceLayer::ALL.len()]>,
}

impl GeocodeResponse {
    fn listed(lon: f64, lat: f64, mut result: GeocodeResult) -> Self {
        result.evidence.context_record_ids.clear();
        Self {
            lon,
            lat,
            result: Some(result),
        }
    }
}

impl PackReverseGeocoder {
    pub fn open(pack_path: impl AsRef<Path>) -> Result<Self> {
        Self::from_pack(Arc::new(pack::Reader::open(pack_path)?))
    }

    pub fn from_pack(pack: Arc<pack::Reader>) -> Result<Self> {
        let spatial = spatial_index::Reader::open(pack.container(), pack.records().clone())?;
        let atoms = runtime::Reader::open(pack.container(), pack.manifest().record_count)?;
        Ok(Self {
            pack,
            spatial,
            atoms,
        })
    }

    pub fn nearest_pois(
        &self,
        [lon, lat]: [f64; 2],
        radius_m: f64,
        limit: usize,
        budget: u64,
        within: impl Fn(f64, f64) -> bool,
        accept: impl Fn(&str) -> bool,
    ) -> Result<Option<Vec<RowIndex>>> {
        let records = self.pack.records();
        Ok(self
            .spatial
            .poi_candidates_where(lon, lat, radius_m, limit, budget, |record_id, lon, lat| {
                Ok(within(lon, lat) && records.poi_category_is(record_id, &accept)?)
            })?
            .map(|candidates| {
                candidates
                    .into_iter()
                    .map(|candidate| candidate.record_id)
                    .collect()
            }))
    }

    fn atom_context(
        &self,
        options: GeocodeOptions,
        accuracy_m: Option<f64>,
    ) -> Result<AtomContext> {
        let Some(atoms) = &self.atoms else {
            return Ok(AtomContext::default());
        };
        let hits = atoms.at(options.lon, options.lat, accuracy_m)?;
        let mut context = Context::default();
        let mut ids = Vec::new();
        for (layer, hit) in PlaceLayer::ALL.into_iter().zip(&hits) {
            let Some(row) = hit.row else { continue };
            if let Some(record) = self.pack.context_record(row)? {
                match layer {
                    PlaceLayer::Country => context.country = Some(record.name),
                    PlaceLayer::Region => context.region = Some(record.name),
                    PlaceLayer::SubRegion => context.subregion = Some(record.name),
                    PlaceLayer::District => context.district = Some(record.name),
                    PlaceLayer::SubDistrict => context.subdistrict = Some(record.name),
                    PlaceLayer::Locality => context.locality = Some(record.name),
                    PlaceLayer::SubLocality => context.sublocality = Some(record.name),
                    PlaceLayer::Neighbourhood => context.neighbourhood = Some(record.name),
                    PlaceLayer::SubNeighbourhood => context.subneighbourhood = Some(record.name),
                    PlaceLayer::Place => context.place = Some(record.name),
                }
                ids.push(row);
            }
        }
        Ok(AtomContext {
            context,
            ids,
            hits: Some(hits),
        })
    }

    pub fn reverse(&self, options: GeocodeOptions) -> Result<GeocodeResponse> {
        self.reverse_with_accuracy(options, None)
    }

    pub(crate) fn reverse_with_accuracy(
        &self,
        options: GeocodeOptions,
        accuracy_m: Option<f64>,
    ) -> Result<GeocodeResponse> {
        let AtomContext {
            mut context,
            ids: mut context_record_ids,
            hits,
        } = self.atom_context(options, accuracy_m)?;

        if let Some(layer) = options.layer {
            let mut result =
                self.of_layer(layer, options, &mut context, &mut context_record_ids)?;
            if let Some(result) = &mut result {
                result.evidence.context_record_ids.clear();
                result.evidence.atom_areas = hits;
            }
            return Ok(GeocodeResponse {
                lon: options.lon,
                lat: options.lat,
                result,
            });
        }

        let mut result = self.explicit_address(options, &mut context, &mut context_record_ids)?;
        if result.is_none() {
            crate::stop::check()?;
            result = self.estimated_address(options, &mut context, &mut context_record_ids)?;
        }
        if result.is_none() {
            crate::stop::check()?;
            result = self.nearest_street(options, &mut context, &mut context_record_ids)?;
        }
        if result.is_none() {
            crate::stop::check()?;
            result = self.context_only(
                options,
                &mut context,
                &mut context_record_ids,
                hits.as_ref(),
            )?;
        }

        if let Some(result) = &mut result {
            result.evidence.atom_areas = hits;
        }

        Ok(GeocodeResponse {
            lon: options.lon,
            lat: options.lat,
            result,
        })
    }

    pub fn reverse_nearest(
        &self,
        options: GeocodeOptions,
        layer: Layer,
        limit: usize,
    ) -> Result<Vec<GeocodeResponse>> {
        self.reverse_nearest_with_accuracy(options, layer, limit, None)
    }

    pub(crate) fn reverse_nearest_with_accuracy(
        &self,
        options: GeocodeOptions,
        layer: Layer,
        limit: usize,
        accuracy_m: Option<f64>,
    ) -> Result<Vec<GeocodeResponse>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let (lon, lat) = (options.lon, options.lat);
        let seeded = self.atom_context(options, accuracy_m)?;
        let fresh = || (seeded.context.clone(), seeded.ids.clone());
        let found = match layer {
            Layer::Address => self
                .house_candidates(lon, lat, options.radius_m, limit)?
                .iter()
                .map(|candidate| {
                    let (mut context, mut ids) = fresh();
                    self.address_at(options, candidate, &mut context, &mut ids)
                })
                .collect::<Result<Vec<_>>>()?,
            Layer::Poi => self
                .spatial
                .poi_candidates(lon, lat, options.radius_m, limit)?
                .iter()
                .map(|candidate| {
                    let (mut context, mut ids) = fresh();
                    self.poi_at(options, candidate, &mut context, &mut ids)
                })
                .collect::<Result<Vec<_>>>()?,
            Layer::Street => self
                .spatial
                .segment_candidates(lon, lat, Layer::Street, options.radius_m, limit)?
                .iter()
                .map(|candidate| {
                    let (mut context, mut ids) = fresh();
                    self.street_at(options, candidate, &mut context, &mut ids)
                })
                .collect::<Result<Vec<_>>>()?,
            Layer::Interpolation => {
                let mut found = self
                    .spatial
                    .segment_candidates(lon, lat, Layer::Interpolation, options.radius_m, limit)?
                    .iter()
                    .map(|candidate| {
                        let (mut context, mut ids) = fresh();
                        self.estimated_at(options, candidate, &mut context, &mut ids)
                    })
                    .collect::<Result<Vec<_>>>()?;
                if found.iter().all(Option::is_none) {
                    let (mut context, mut ids) = fresh();
                    found.push(self.tiger_estimate(options, &mut context, &mut ids)?);
                }
                found
            }
            Layer::Country
            | Layer::District
            | Layer::Locality
            | Layer::Neighbourhood
            | Layer::Place
            | Layer::Postcode
            | Layer::Region => {
                let options = GeocodeOptions {
                    layer: Some(layer),
                    ..options
                };
                return Ok(self
                    .reverse_with_accuracy(options, accuracy_m)?
                    .result
                    .map(|result| GeocodeResponse::listed(lon, lat, result))
                    .into_iter()
                    .collect());
            }
        };
        Ok(found
            .into_iter()
            .flatten()
            .map(|mut result| {
                result.evidence.atom_areas.clone_from(&seeded.hits);
                GeocodeResponse::listed(lon, lat, result)
            })
            .collect())
    }

    pub(crate) fn reverse_addresses_where(
        &self,
        options: GeocodeOptions,
        accuracy_m: Option<f64>,
        limit: usize,
        accept: impl FnMut(RowIndex) -> Result<bool>,
    ) -> Result<Vec<GeocodeResponse>> {
        let (lon, lat) = (options.lon, options.lat);
        let seeded = self.atom_context(options, accuracy_m)?;
        self.spatial
            .address_candidates_where(lon, lat, options.radius_m, limit, accept)?
            .iter()
            .filter_map(|point| {
                self.address_at(
                    options,
                    point,
                    &mut seeded.context.clone(),
                    &mut seeded.ids.clone(),
                )
                .transpose()
            })
            .map(|found| {
                found.map(|mut result| {
                    result.evidence.atom_areas.clone_from(&seeded.hits);
                    GeocodeResponse::listed(lon, lat, result)
                })
            })
            .collect()
    }

    fn of_layer(
        &self,
        layer: Layer,
        options: GeocodeOptions,
        context: &mut Context,
        context_record_ids: &mut Vec<RowIndex>,
    ) -> Result<Option<GeocodeResult>> {
        match layer {
            Layer::Address => self.explicit_address(options, context, context_record_ids),
            Layer::Interpolation => self.estimated_address(options, context, context_record_ids),
            Layer::Street => self.nearest_street(options, context, context_record_ids),
            Layer::Poi => self.nearest_poi(options, context, context_record_ids),
            Layer::Country
            | Layer::District
            | Layer::Locality
            | Layer::Neighbourhood
            | Layer::Place
            | Layer::Postcode
            | Layer::Region => self.area(layer, options, context, context_record_ids),
        }
    }

    fn explicit_address(
        &self,
        options: GeocodeOptions,
        context: &mut Context,
        context_record_ids: &mut Vec<RowIndex>,
    ) -> Result<Option<GeocodeResult>> {
        let candidates = self.house_candidates(
            options.lon,
            options.lat,
            options.radius_m,
            POSTCODE_CANDIDATE_LIMIT,
        )?;
        let Some(first) = candidates.first() else {
            return Ok(None);
        };
        let candidate = self
            .corroborated_zip(first, &candidates[1..])?
            .unwrap_or(first);
        self.address_at(options, candidate, context, context_record_ids)
    }

    fn house_candidates(
        &self,
        lon: f64,
        lat: f64,
        radius_m: f64,
        limit: usize,
    ) -> Result<Vec<spatial_index::PointCandidate>> {
        let records = self.pack.records();
        if records.holds_parcels() {
            let houses =
                self.spatial
                    .address_candidates_where(lon, lat, radius_m, limit, |id| {
                        Ok(!records.is_parcel(id)?)
                    })?;
            if !houses.is_empty() {
                return Ok(houses);
            }
        }
        self.spatial.address_candidates(lon, lat, radius_m, limit)
    }

    fn corroborated_zip<'a>(
        &self,
        first: &spatial_index::PointCandidate,
        other: &'a [spatial_index::PointCandidate],
    ) -> Result<Option<&'a spatial_index::PointCandidate>> {
        if other.len() < 2 {
            return Ok(None);
        }
        let records = self.pack.records();
        let Record::Address(first_record) = records.record(first.record_id)? else {
            return Ok(None);
        };
        let address = &first_record.address;
        if address.country.as_deref().is_some_and(|country| {
            let code = if country.len() == 2 {
                Some(country)
            } else {
                crate::iso::alpha2_of(country).or_else(|| crate::iso::alpha2_of_name(country))
            };
            code.is_some_and(|code| !code.eq_ignore_ascii_case("US"))
        }) {
            return Ok(None);
        }
        let Some(zip) = address
            .postcode
            .as_deref()
            .filter(|zip| zip.len() == 5 && zip.bytes().all(|byte| byte.is_ascii_digit()))
        else {
            return Ok(None);
        };
        let Some(street) = address.street.as_deref() else {
            return Ok(None);
        };
        let mut plain = Vec::new();
        let mut extended = BTreeSet::new();
        for candidate in other {
            if candidate.distance_m > first.distance_m + DEFAULT_RADIUS_M {
                break;
            }
            let Record::Address(record) = records.record(candidate.record_id)? else {
                continue;
            };
            let same_house = record.address.number == address.number
                && record.address.unit == address.unit
                && record
                    .address
                    .street
                    .as_deref()
                    .is_some_and(|name| crate::search::road::same_road(name, street))
                && record.address.locality == address.locality
                && record.address.region == address.region;
            if !same_house {
                continue;
            }
            let Some(postcode) = record.address.postcode.as_deref() else {
                continue;
            };
            if postcode.len() == 5 && postcode.bytes().all(|byte| byte.is_ascii_digit()) {
                plain.push((postcode.to_string(), candidate));
            } else if let Some((base, addon)) = postcode.split_once('-')
                && base.len() == 5
                && addon.len() == 4
                && base
                    .bytes()
                    .chain(addon.bytes())
                    .all(|byte| byte.is_ascii_digit())
            {
                extended.insert(base.to_string());
            }
        }
        let Some(preferred) = extended
            .first()
            .filter(|preferred| extended.len() == 1 && preferred.as_str() != zip)
        else {
            return Ok(None);
        };
        Ok(plain
            .into_iter()
            .find_map(|(postcode, candidate)| (postcode == *preferred).then_some(candidate)))
    }

    fn address_at(
        &self,
        options: GeocodeOptions,
        candidate: &spatial_index::PointCandidate,
        context: &mut Context,
        context_record_ids: &mut Vec<RowIndex>,
    ) -> Result<Option<GeocodeResult>> {
        let record = self.pack.records().record(candidate.record_id)?;
        let Record::Address(AddressRecord { address, .. }) = &record else {
            return Ok(None);
        };

        self.enrich_record_context(candidate.record_id, context, context_record_ids)?;
        apply_address_context(context, address, self.atoms.is_none());
        self.fill_context(options, context, context_record_ids)?;

        Ok(Some(GeocodeResult {
            match_kind: MatchKind::ExplicitAddress,
            label: labels::address_label(address),
            primary_record_id: Some(candidate.record_id),
            id: Some(record.id()),
            layer: Some(record.layer().as_str().to_string()),
            distance_m: Some(candidate.distance_m),
            point: Some(Point {
                lon: candidate.lon,
                lat: candidate.lat,
                precision: PointPrecision::Point,
            }),
            estimated_number: None,
            context: context.clone(),
            evidence: Evidence {
                explicit_address_record_id: Some(candidate.record_id),
                context_record_ids: context_record_ids.clone(),
                ..Evidence::default()
            },
        }))
    }

    fn estimated_address(
        &self,
        options: GeocodeOptions,
        context: &mut Context,
        context_record_ids: &mut Vec<RowIndex>,
    ) -> Result<Option<GeocodeResult>> {
        for candidate in self.spatial.segment_candidates(
            options.lon,
            options.lat,
            Layer::Interpolation,
            options.radius_m,
            CANDIDATE_LIMIT,
        )? {
            crate::stop::check()?;
            if let Some(result) =
                self.estimated_at(options, &candidate, context, context_record_ids)?
            {
                return Ok(Some(result));
            }
        }
        self.tiger_estimate(options, context, context_record_ids)
    }

    fn tiger_estimate(
        &self,
        options: GeocodeOptions,
        context: &mut Context,
        context_record_ids: &mut Vec<RowIndex>,
    ) -> Result<Option<GeocodeResult>> {
        if self.pack.tiger_ranges.is_empty() {
            return Ok(None);
        }
        let radius = options.radius_m.min(40.0);
        let Some(candidate) = self
            .spatial
            .segment_candidates(options.lon, options.lat, Layer::Street, radius, 1)?
            .into_iter()
            .next()
        else {
            return Ok(None);
        };
        let Some(left) = self
            .spatial
            .left_of_line(&candidate, options.lon, options.lat)?
        else {
            return Ok(None);
        };
        let mut ranges = self
            .pack
            .tiger_ranges
            .for_street(candidate.record_id)
            .filter_map(|range| {
                let is_left = left == (range.start < range.end);
                if is_left != (range.side == b'L') {
                    return None;
                }
                Some((range, range.number_at(candidate.fraction)?))
            });
        let Some((range, number)) = ranges.next() else {
            return Ok(None);
        };
        if ranges.next().is_some() {
            return Ok(None);
        }
        let Some(street) = self.pack.street(candidate.record_id)? else {
            return Ok(None);
        };
        let Some([lon, lat]) = self.spatial.point_along_line(
            candidate.record_id,
            range.fraction(number).unwrap_or(candidate.fraction),
        )?
        else {
            return Ok(None);
        };
        let distance = crate::search::road::planar_m([options.lon, options.lat], [lon, lat]);
        if distance > radius {
            return Ok(None);
        }
        self.enrich_record_context(candidate.record_id, context, context_record_ids)?;
        context.street = Some(street.name.clone());
        context.postcode = range.postcode().or_else(|| {
            self.pack
                .tiger_side_zips
                .postcode(range.side_key(range.side))
        });
        self.fill_context(options, context, context_record_ids)?;
        Ok(Some(GeocodeResult {
            match_kind: MatchKind::EstimatedAddress,
            label: compose_label(&format!("{number} {}", street.name), context),
            primary_record_id: Some(candidate.record_id),
            id: Some(range.id(number)),
            layer: Some(Layer::Interpolation.as_str().into()),
            distance_m: Some(distance),
            point: Some(Point {
                lon,
                lat,
                precision: PointPrecision::Estimated,
            }),
            estimated_number: Some(number),
            context: context.clone(),
            evidence: Evidence {
                street_record_id: Some(candidate.record_id),
                context_record_ids: context_record_ids.clone(),
                ..Evidence::default()
            },
        }))
    }

    fn estimated_at(
        &self,
        options: GeocodeOptions,
        candidate: &spatial_index::SegmentCandidate,
        context: &mut Context,
        context_record_ids: &mut Vec<RowIndex>,
    ) -> Result<Option<GeocodeResult>> {
        let Some(interpolation) = self.pack.interpolation(candidate.record_id)? else {
            return Ok(None);
        };
        let number = interpolation.interpolation.number_at(candidate.fraction);
        self.enrich_record_context(candidate.record_id, context, context_record_ids)?;
        apply_interpolation_context(context, &interpolation.address, self.atoms.is_none());
        self.fill_context(options, context, context_record_ids)?;
        let primary = labels::estimated_address_name(number, &interpolation.address)
            .unwrap_or_else(|| format!("{} {}", number, interpolation.name()));

        Ok(Some(GeocodeResult {
            match_kind: MatchKind::EstimatedAddress,
            label: compose_label(&primary, context),
            primary_record_id: Some(candidate.record_id),
            id: Some(interpolation.id()),
            layer: Some("interpolation".to_string()),
            distance_m: Some(candidate.distance_m),
            point: Some(Point {
                lon: candidate.closest_lon,
                lat: candidate.closest_lat,
                precision: PointPrecision::Estimated,
            }),
            estimated_number: Some(number),
            context: context.clone(),
            evidence: Evidence {
                interpolation_record_id: Some(candidate.record_id),
                context_record_ids: context_record_ids.clone(),
                ..Evidence::default()
            },
        }))
    }

    fn nearest_street(
        &self,
        options: GeocodeOptions,
        context: &mut Context,
        context_record_ids: &mut Vec<RowIndex>,
    ) -> Result<Option<GeocodeResult>> {
        let Some(candidate) = self
            .spatial
            .segment_candidates(options.lon, options.lat, Layer::Street, options.radius_m, 1)?
            .into_iter()
            .next()
        else {
            return Ok(None);
        };
        self.street_at(options, &candidate, context, context_record_ids)
    }

    fn street_at(
        &self,
        options: GeocodeOptions,
        candidate: &spatial_index::SegmentCandidate,
        context: &mut Context,
        context_record_ids: &mut Vec<RowIndex>,
    ) -> Result<Option<GeocodeResult>> {
        let Some(street) = self.pack.street(candidate.record_id)? else {
            return Ok(None);
        };

        set_if_missing(&mut context.street, street.name.clone());
        self.enrich_record_context(candidate.record_id, context, context_record_ids)?;
        self.fill_context(options, context, context_record_ids)?;

        Ok(Some(GeocodeResult {
            match_kind: MatchKind::NearestStreet,
            label: compose_label(&street.name, context),
            primary_record_id: Some(candidate.record_id),
            id: Some(street.id()),
            layer: Some("street".to_string()),
            distance_m: Some(candidate.distance_m),
            point: Some(Point {
                lon: candidate.closest_lon,
                lat: candidate.closest_lat,
                precision: PointPrecision::Street,
            }),
            estimated_number: None,
            context: context.clone(),
            evidence: Evidence {
                street_record_id: Some(candidate.record_id),
                context_record_ids: context_record_ids.clone(),
                ..Evidence::default()
            },
        }))
    }

    fn nearest_poi(
        &self,
        options: GeocodeOptions,
        context: &mut Context,
        context_record_ids: &mut Vec<RowIndex>,
    ) -> Result<Option<GeocodeResult>> {
        let Some(candidate) = self
            .spatial
            .poi_candidates(options.lon, options.lat, options.radius_m, 1)?
            .into_iter()
            .next()
        else {
            return Ok(None);
        };
        self.poi_at(options, &candidate, context, context_record_ids)
    }

    fn poi_at(
        &self,
        options: GeocodeOptions,
        candidate: &spatial_index::PointCandidate,
        context: &mut Context,
        context_record_ids: &mut Vec<RowIndex>,
    ) -> Result<Option<GeocodeResult>> {
        let record = self.pack.records().record(candidate.record_id)?;
        let Record::Poi(poi) = &record else {
            return Ok(None);
        };

        self.enrich_record_context(candidate.record_id, context, context_record_ids)?;
        if let Some(address) = &poi.address {
            apply_address_context(context, address, self.atoms.is_none());
        }
        self.fill_context(options, context, context_record_ids)?;

        Ok(Some(GeocodeResult {
            match_kind: MatchKind::Poi,
            label: compose_label(&poi.name, context),
            primary_record_id: Some(candidate.record_id),
            id: Some(record.id()),
            layer: Some(Layer::Poi.as_str().to_string()),
            distance_m: Some(candidate.distance_m),
            point: Some(Point {
                lon: candidate.lon,
                lat: candidate.lat,
                precision: PointPrecision::Point,
            }),
            estimated_number: None,
            context: context.clone(),
            evidence: Evidence {
                context_record_ids: context_record_ids.clone(),
                ..Evidence::default()
            },
        }))
    }

    fn area(
        &self,
        layer: Layer,
        options: GeocodeOptions,
        context: &mut Context,
        context_record_ids: &mut Vec<RowIndex>,
    ) -> Result<Option<GeocodeResult>> {
        self.fill_context(options, context, context_record_ids)?;
        for &record_id in context_record_ids.iter() {
            let Some(record) = self.pack.context_record(record_id)? else {
                continue;
            };
            if record.layer != layer.as_str() {
                continue;
            }
            return Ok(Some(GeocodeResult {
                match_kind: MatchKind::ContextOnly,
                label: compose_label(&record.name, context),
                primary_record_id: Some(record_id),
                id: Some(record.id),
                layer: Some(record.layer),
                distance_m: None,
                point: record.point.map(context_point),
                estimated_number: None,
                context: context.clone(),
                evidence: Evidence {
                    context_record_ids: context_record_ids.clone(),
                    ..Evidence::default()
                },
            }));
        }
        Ok(None)
    }

    fn context_only(
        &self,
        options: GeocodeOptions,
        context: &mut Context,
        context_record_ids: &mut Vec<RowIndex>,
        atom_areas: Option<&[runtime::Hit; PlaceLayer::ALL.len()]>,
    ) -> Result<Option<GeocodeResult>> {
        self.fill_context(options, context, context_record_ids)?;
        let mut primary: Option<(usize, RowIndex, ContextRecord)> = None;
        for &record_id in context_record_ids.iter() {
            let Some(record) = self.pack.context_record(record_id)? else {
                continue;
            };
            let atom_layer = atom_areas.and_then(|hits| {
                PlaceLayer::ALL
                    .into_iter()
                    .zip(hits)
                    .rev()
                    .find_map(|(layer, hit)| (hit.row == Some(record_id)).then_some(layer))
            });
            let layer = match atom_layer {
                Some(layer) => layer.as_str(),
                None => record.layer.as_str(),
            };
            let Some(rank) = LABEL_TIERS.iter().position(|tier| *tier == layer) else {
                continue;
            };
            if primary.as_ref().is_none_or(|(best, ..)| rank < *best) {
                primary = Some((rank, record_id, record));
            }
        }
        let Some((_, primary_record_id, record)) = primary else {
            return Ok(None);
        };
        let label = context_only_label(context).unwrap_or_else(|| record.label.clone());

        Ok(Some(GeocodeResult {
            match_kind: MatchKind::ContextOnly,
            label,
            primary_record_id: Some(primary_record_id),
            id: Some(record.id),
            layer: Some(record.layer),
            distance_m: None,
            point: record.point.map(context_point),
            estimated_number: None,
            context: context.clone(),
            evidence: Evidence {
                context_record_ids: context_record_ids.clone(),
                ..Evidence::default()
            },
        }))
    }

    fn fill_context(
        &self,
        options: GeocodeOptions,
        context: &mut Context,
        context_record_ids: &mut Vec<RowIndex>,
    ) -> Result<()> {
        if self.atoms.is_some() && context.postcode.is_some() {
            return Ok(());
        }
        let mut seen = context_record_ids.iter().copied().collect::<BTreeSet<_>>();
        for candidate in self.spatial.context_candidates(
            options.lon,
            options.lat,
            CONTEXT_RADIUS_M,
            CANDIDATE_LIMIT,
        )? {
            crate::stop::check()?;
            if !seen.insert(candidate.record_id) {
                continue;
            }
            if let Some(record) = self.pack.context_record(candidate.record_id)?
                && (self.atoms.is_none() || record.layer == "postcode")
                && apply_context_record(context, &record)
            {
                context_record_ids.push(candidate.record_id);
                if self.atoms.is_some() {
                    break;
                }
            }
        }
        Ok(())
    }

    fn enrich_record_context(
        &self,
        record_id: RowIndex,
        context: &mut Context,
        context_record_ids: &mut Vec<RowIndex>,
    ) -> Result<()> {
        if self.atoms.is_some() {
            return Ok(());
        }
        let Some(boundary_context) = self.pack.boundary_context(record_id)? else {
            return Ok(());
        };
        let mut seen = context_record_ids.iter().copied().collect::<BTreeSet<_>>();
        for context_record_id in boundary_context.admin_context.parent_record_ids() {
            if !seen.insert(context_record_id) {
                continue;
            }
            if let Some(record) = self.pack.context_record(context_record_id)?
                && apply_context_record(context, &record)
            {
                context_record_ids.push(context_record_id);
            }
        }
        Ok(())
    }
}

fn apply_address_context(context: &mut Context, address: &AddressComponents, legacy: bool) {
    set_option_if_missing(&mut context.street, address.street.clone());
    set_option_if_missing(&mut context.postcode, address.postcode.clone());
    if legacy {
        set_option_if_missing(&mut context.place, address.place.clone());
        set_option_if_missing(&mut context.locality, address.locality.clone());
        set_option_if_missing(&mut context.region, address.region.clone());
        set_option_if_missing(&mut context.country, address.country.clone());
    }
}

fn apply_interpolation_context(
    context: &mut Context,
    address: &InterpolationAddressComponents,
    legacy: bool,
) {
    set_option_if_missing(&mut context.street, address.street.clone());
    set_option_if_missing(&mut context.postcode, address.postcode.clone());
    if legacy {
        set_option_if_missing(&mut context.place, address.place.clone());
        set_option_if_missing(&mut context.locality, address.locality.clone());
        set_option_if_missing(&mut context.region, address.region.clone());
        set_option_if_missing(&mut context.country, address.country.clone());
    }
}

fn apply_context_record(context: &mut Context, record: &ContextRecord) -> bool {
    match record.layer.as_str() {
        "postcode" => set_option_if_missing(&mut context.postcode, record.postcode.clone()),
        "neighbourhood" => set_if_missing(&mut context.neighbourhood, record.name.clone()),
        "locality" => set_if_missing(&mut context.locality, record.name.clone()),
        "district" => set_if_missing(&mut context.district, record.name.clone()),
        "region" => set_if_missing(&mut context.region, record.name.clone()),
        "country" => set_if_missing(&mut context.country, record.name.clone()),
        "place" => set_if_missing(&mut context.place, record.name.clone()),
        _ => false,
    }
}

fn label_parts(context: &Context) -> impl Iterator<Item = &str> {
    [
        context.place.as_deref(),
        context.subneighbourhood.as_deref(),
        context.neighbourhood.as_deref(),
        context.sublocality.as_deref(),
        context.locality.as_deref(),
        context.subdistrict.as_deref(),
        context.district.as_deref(),
        context.subregion.as_deref(),
        context.region.as_deref(),
        context.postcode.as_deref(),
        context.country.as_deref(),
    ]
    .into_iter()
    .flatten()
}

fn compose_label(primary: &str, context: &Context) -> String {
    let mut parts = vec![primary.to_string()];
    for part in label_parts(context) {
        if !parts.iter().any(|existing| same_text(existing, part)) {
            parts.push(part.to_string());
        }
    }
    parts.join(", ")
}

const LABEL_TIERS: [&str; 11] = [
    "place",
    "subneighbourhood",
    "neighbourhood",
    "sublocality",
    "locality",
    "subdistrict",
    "district",
    "subregion",
    "region",
    "postcode",
    "country",
];

fn context_only_label(context: &Context) -> Option<String> {
    label_parts(context)
        .next()
        .map(|primary| compose_label(primary, context))
}

fn context_point(point: crate::pack::Point) -> Point {
    Point {
        lon: point.lon,
        lat: point.lat,
        precision: PointPrecision::Context,
    }
}

fn set_option_if_missing(target: &mut Option<String>, value: Option<String>) -> bool {
    value.is_some_and(|value| set_if_missing(target, value))
}

fn set_if_missing(target: &mut Option<String>, value: String) -> bool {
    let fill = target.is_none() && !value.trim().is_empty();
    if fill {
        *target = Some(value);
    }
    fill
}

fn same_text(left: &str, right: &str) -> bool {
    left.trim().eq_ignore_ascii_case(right.trim())
}

#[cfg(test)]
pub(crate) mod tests {
    use crate::pack::fixture::PackFixture;

    use std::sync::LazyLock;

    use geojson::{Geometry, GeometryValue};

    use crate::geo::point_geometry;
    use crate::{
        pack::RecordContext,
        record::context::AdminContextTuple,
        record::{
            InterpolationRange, LocationPrecision, ObjectType, PlaceLayer, PlaceRecord, PoiRecord,
            SourceProvenance, StreetRecord,
        },
        test_support::TempDir,
    };

    use super::*;

    pub(crate) struct ReverseSpots {
        pub(crate) dir: TempDir,
        interpolation: RowIndex,
        street: RowIndex,
        boundary_locality: RowIndex,
        layer_locality: RowIndex,
    }

    const EXPLICIT: f64 = -79.0;
    const INTERPOLATION: f64 = -69.0;
    const STREET: f64 = -59.0;
    const BOUNDARY: f64 = -49.0;
    const POI: f64 = -39.0;
    const LAYER: f64 = -29.0;
    pub(crate) const BUENOS_AIRES: [f64; 2] = [-58.38, -34.6];

    pub(crate) static REVERSE_SPOTS: LazyLock<ReverseSpots> = LazyLock::new(|| {
        let dir = TempDir::new("reverse-spots");
        let mut writer = PackFixture::create(&dir).expect("writer");

        writer
            .add(&street_record(EXPLICIT, 1030).into(), None)
            .expect("street");
        writer
            .add(&address_record(EXPLICIT, 1010).into(), None)
            .expect("address");

        for (id, longitude, number, zip) in [
            (100, -77.0, "10", "20001"),
            (101, -77.00002, "11", "20001-1111"),
            (102, -77.00003, "10", "20002"),
            (103, -77.00010, "10", "20002-4214"),
        ] {
            let mut record = address_record(longitude, id);
            record.address.number = number.into();
            record.address.locality = Some("Washington".into());
            record.address.region = Some("DC".into());
            record.address.country = Some("US".into());
            record.address.postcode = Some(zip.into());
            record.geometry = point_geometry(longitude, 38.9);
            writer.add(&record.into(), None).expect("address");
        }

        let interpolation = writer
            .add(&interpolation_record(INTERPOLATION, 2020).into(), None)
            .expect("interpolation");

        let street = writer
            .add(&street_record(STREET, 3030).into(), None)
            .expect("street");

        let boundary_locality = writer
            .add(
                &Record::Place(PlaceLayer::Locality, place_record(BOUNDARY, 4099)),
                None,
            )
            .expect("place");
        let mut address = address_record(BOUNDARY, 4010);
        address.address.locality = Some("North York".to_string());
        writer
            .add(
                &address.into(),
                Some(RecordContext {
                    admin_context: AdminContextTuple::from_tiers([(
                        PlaceLayer::Locality,
                        boundary_locality,
                    )]),
                    flags: 0,
                    ..Default::default()
                }),
            )
            .expect("address");

        writer
            .add(&street_record(POI, 5030).into(), None)
            .expect("street");
        writer
            .add(
                &PoiRecord {
                    alt_names: Vec::new(),
                    name: "Corner Bench Park".to_string(),
                    category: "leisure:park".to_string(),
                    address: None,
                    geometry: point_geometry(POI, 43.0),
                    location_precision: LocationPrecision::Point,
                    source: SourceProvenance::osm(ObjectType::Node, 5040),
                    prominence: Default::default(),
                    wikidata: None,
                    brand: None,
                    details: None,
                    gers_aliases: Vec::new(),
                    aliases: Vec::new(),
                }
                .into(),
                None,
            )
            .expect("park");
        writer
            .add(
                &PoiRecord {
                    alt_names: Vec::new(),
                    name: "Queen Bakery".to_string(),
                    category: "shop:bakery".to_string(),
                    address: Some(address_record(POI, 5010).address),
                    geometry: point_geometry(POI, 43.00005),
                    location_precision: LocationPrecision::Centroid,
                    source: SourceProvenance::osm(ObjectType::Way, 5041),
                    prominence: Default::default(),
                    wikidata: None,
                    brand: None,
                    details: None,
                    gers_aliases: Vec::new(),
                    aliases: Vec::new(),
                }
                .into(),
                None,
            )
            .expect("bakery");
        let mut address = address_record(POI, 5010);
        address.geometry = point_geometry(POI, 43.00005);
        address.location_precision = LocationPrecision::Centroid;
        address.source = SourceProvenance::osm(ObjectType::Way, 5041);
        writer.add(&address.into(), None).expect("address");

        let layer_locality = writer
            .add(
                &Record::Place(PlaceLayer::Locality, place_record(LAYER, 6099)),
                None,
            )
            .expect("place");
        writer
            .add(&street_record(LAYER, 6030).into(), None)
            .expect("street");
        writer
            .add(
                &PoiRecord {
                    alt_names: Vec::new(),
                    name: "Queen Bakery".to_string(),
                    category: "shop:bakery".to_string(),
                    address: Some(address_record(LAYER, 6010).address),
                    geometry: point_geometry(LAYER, 43.0),
                    location_precision: LocationPrecision::Point,
                    source: SourceProvenance::osm(ObjectType::Node, 6041),
                    prominence: Default::default(),
                    wikidata: None,
                    brand: None,
                    details: None,
                    gers_aliases: Vec::new(),
                    aliases: Vec::new(),
                }
                .into(),
                None,
            )
            .expect("bakery");
        let mut address = address_record(LAYER, 6010);
        address.geometry = point_geometry(LAYER, 43.00005);
        writer.add(&address.into(), None).expect("address");

        let [lon, lat] = BUENOS_AIRES;
        let mut imported = address_record(lon, 7);
        imported.address = AddressComponents {
            block_number_len: None,
            areas: Vec::new(),
            number: "1".to_string(),
            street: Some("Avenida de Mayo".to_string()),
            place: None,
            unit: None,
            locality: None,
            region: None,
            postcode: None,
            country: None,
        };
        imported.geometry = point_geometry(lon, lat);
        imported.source = SourceProvenance::imported("openaddresses:ar/c/city_of_buenos_aires", 7);
        writer.add(&imported.into(), None).expect("address");

        writer.finish().expect("finish");
        ReverseSpots {
            dir,
            interpolation,
            street,
            boundary_locality,
            layer_locality,
        }
    });

    fn geocoder() -> PackReverseGeocoder {
        PackReverseGeocoder::open(&REVERSE_SPOTS.dir).expect("geocoder")
    }

    #[test]
    fn reverse_prefers_explicit_address() {
        let response = geocoder()
            .reverse(GeocodeOptions::at(EXPLICIT, 43.0))
            .expect("reverse");
        let result = response.result.expect("result");

        assert_eq!(result.match_kind, MatchKind::ExplicitAddress);
        assert_eq!(result.id.as_deref(), Some("osm:node:1010"));
    }

    #[test]
    fn reverse_uses_a_zip_corroborated_by_a_separate_zip_plus_four() {
        let result = geocoder()
            .reverse(GeocodeOptions::at(-77.0, 38.9))
            .expect("reverse")
            .result
            .expect("result");
        assert_eq!(result.id.as_deref(), Some("osm:node:102"));
        assert_eq!(result.context.postcode.as_deref(), Some("20002"));
    }

    #[test]
    fn reverse_estimates_address_from_interpolation() {
        let response = geocoder()
            .reverse(GeocodeOptions::at(INTERPOLATION - 0.00001, 43.0005))
            .expect("reverse");
        let result = response.result.expect("result");

        assert_eq!(result.match_kind, MatchKind::EstimatedAddress);
        assert!(result.label.starts_with("50 Queen Street"));
        assert_eq!(
            result.evidence.interpolation_record_id,
            Some(REVERSE_SPOTS.interpolation)
        );
    }

    #[test]
    fn reverse_falls_back_to_street() {
        let response = geocoder()
            .reverse(GeocodeOptions::at(STREET - 0.00001, 43.0005))
            .expect("reverse");
        let result = response.result.expect("result");

        assert_eq!(result.match_kind, MatchKind::NearestStreet);
        assert!(result.label.starts_with("Queen Street"));
        assert_eq!(result.evidence.street_record_id, Some(REVERSE_SPOTS.street));
    }

    #[test]
    fn reverse_prefers_materialized_boundary_context_over_source_locality() {
        let response = geocoder()
            .reverse(GeocodeOptions::at(BOUNDARY, 43.0))
            .expect("reverse");
        let result = response.result.expect("result");

        assert_eq!(result.context.locality.as_deref(), Some("Toronto"));
        assert_eq!(
            result.evidence.context_record_ids,
            vec![REVERSE_SPOTS.boundary_locality]
        );
    }

    #[test]
    fn reverse_answers_with_the_address_beside_a_poi_not_the_poi() {
        let result = geocoder()
            .reverse(GeocodeOptions::at(POI, 43.0))
            .expect("reverse")
            .result
            .expect("result");

        assert_eq!(result.match_kind, MatchKind::ExplicitAddress);
        assert_eq!(result.id.as_deref(), Some("osm:way:5041"));
        assert_eq!(result.layer.as_deref(), Some("address"));
        assert_eq!(result.label, "10 Queen Street, Toronto, Ontario, Canada");
    }

    #[test]
    fn a_layer_answers_with_its_nearest_record_and_lists_no_other_area() {
        let geocoder = geocoder();
        let at = |layer| {
            geocoder
                .reverse(GeocodeOptions {
                    layer: Some(layer),
                    ..GeocodeOptions::at(LAYER, 43.0)
                })
                .expect("reverse")
                .result
        };

        let street = at(Layer::Street).expect("street");
        assert_eq!(street.match_kind, MatchKind::NearestStreet);
        assert_eq!(street.id.as_deref(), Some("osm:way:6030"));
        assert!(street.evidence.context_record_ids.is_empty());

        let address = at(Layer::Address).expect("address");
        assert_eq!(address.id.as_deref(), Some("osm:node:6010"));
        assert_eq!(address.layer.as_deref(), Some("address"));

        let poi = at(Layer::Poi).expect("poi");
        assert_eq!(poi.match_kind, MatchKind::Poi);
        assert_eq!(poi.id.as_deref(), Some("osm:node:6041"));
        assert!(poi.label.starts_with("Queen Bakery, "), "{}", poi.label);

        let locality = at(Layer::Locality).expect("locality");
        assert_eq!(
            locality.primary_record_id,
            Some(REVERSE_SPOTS.layer_locality)
        );
        assert_eq!(locality.layer.as_deref(), Some("locality"));

        assert!(at(Layer::Interpolation).is_none());
        assert!(at(Layer::Country).is_none());
    }

    fn address_record(lon: f64, id: i64) -> AddressRecord {
        AddressRecord {
            building: None,
            access: Vec::new(),
            disputed: false,
            street_postcodes: Vec::new(),
            address: AddressComponents {
                block_number_len: None,
                areas: Vec::new(),
                number: "10".to_string(),
                street: Some("Queen Street".to_string()),
                place: None,
                unit: None,
                locality: Some("Toronto".to_string()),
                region: Some("Ontario".to_string()),
                postcode: None,
                country: Some("Canada".to_string()),
            },
            geometry: point_geometry(lon, 43.0),
            location_precision: LocationPrecision::Point,
            source: SourceProvenance::osm(ObjectType::Node, id),
        }
    }

    fn place_record(lon: f64, id: i64) -> PlaceRecord {
        PlaceRecord {
            alt_names: Vec::new(),
            name: "Toronto".to_string(),
            place_type: "admin_level:8".to_string(),
            geometry: point_geometry(lon, 43.0),
            source: SourceProvenance::osm(ObjectType::Relation, id),
            prominence: Default::default(),
            wikidata: None,
        }
    }

    fn interpolation_record(lon: f64, id: i64) -> crate::record::InterpolationRecord {
        crate::record::InterpolationRecord {
            address: InterpolationAddressComponents {
                street: Some("Queen Street".to_string()),
                place: None,
                locality: Some("Toronto".to_string()),
                region: Some("Ontario".to_string()),
                postcode: None,
                country: Some("Canada".to_string()),
            },
            interpolation: InterpolationRange {
                kind: "even".to_string(),
                start: 2,
                end: 98,
                step: 2,
            },
            anchor_node_ids: [2, 98],
            geometry: line_geometry(lon),
            representative_point: [lon, 43.0005],
            source: SourceProvenance::osm(ObjectType::Way, id),
        }
    }

    fn street_record(lon: f64, id: i64) -> StreetRecord {
        StreetRecord {
            other_ways: Default::default(),
            road_class: crate::record::RoadClass::Residential,
            alt_names: Vec::new(),
            locality: None,
            name: "Queen Street".to_string(),
            geometry: line_geometry(lon),
            representative_point: [lon, 43.0005],
            source: SourceProvenance::osm(ObjectType::Way, id),
        }
    }

    fn line_geometry(lon: f64) -> Geometry {
        Geometry::new(GeometryValue::LineString {
            coordinates: vec![vec![lon, 43.0].into(), vec![lon, 43.001].into()],
        })
    }
}

#[cfg(test)]
pub(crate) mod atom_tests {
    use std::sync::LazyLock;

    use crate::{
        builder::{
            BuildOsmOptions,
            osm::{
                areas::pack_tests::build_with_test_areas,
                test_pbf::{node, way, write_pbf},
            },
        },
        test_support::TempDir,
    };

    use super::*;

    static BORDER: LazyLock<(TempDir, PackReverseGeocoder)> = LazyLock::new(|| {
        let temp = TempDir::new("reverse-atoms-border");
        let input = temp.join("border.osm.pbf");
        let pack = temp.join("pack");
        let rows = [
            (10, -0.03, 0.03, -0.03, 0.03, "Testland", "2"),
            (20, -0.02, 0.0, -0.02, 0.02, "West Town", "8"),
            (30, 0.0, 0.02, -0.02, 0.02, "East Town", "8"),
            (40, 0.001, 0.003, 0.002, 0.004, "Garden Quarter", "10"),
        ];
        let mut nodes = vec![
            node(
                1,
                0.001,
                -0.00005,
                &[("addr:housenumber", "8"), ("addr:street", "Border Road")],
            ),
            node(
                2,
                0.001,
                -0.0005,
                &[("addr:housenumber", "10"), ("addr:street", "Border Road")],
            ),
        ];
        let mut ways = Vec::new();
        for (id, west, east, south, north, name, level) in rows {
            nodes.extend([
                node(id, south, west, &[]),
                node(id + 1, south, east, &[]),
                node(id + 2, north, east, &[]),
                node(id + 3, north, west, &[]),
            ]);
            let mut tags = vec![
                ("name", name),
                ("boundary", "administrative"),
                ("admin_level", level),
            ];
            if level == "2" {
                tags.push(("ISO3166-1:alpha2", "NL"));
            }
            ways.push(way(id, &[id, id + 1, id + 2, id + 3, id], &tags));
        }
        nodes.extend([
            node(50, 0.0, 0.00001, &[]),
            node(51, 0.0, 0.00018, &[]),
            node(52, 0.002, 0.00018, &[]),
            node(53, 0.002, 0.00001, &[]),
        ]);
        ways.push(way(
            50,
            &[50, 51, 52, 53, 50],
            &[("name", "Garden Estate"), ("place", "locality")],
        ));
        nodes.extend([
            node(
                60,
                0.07193,
                0.01,
                &[("addr:housenumber", "50"), ("addr:street", "Seam Road")],
            ),
            node(61, 0.069, 0.009, &[]),
            node(62, 0.069, 0.011, &[]),
            node(63, 0.07199, 0.011, &[]),
            node(64, 0.07199, 0.009, &[]),
        ]);
        ways.push(way(
            60,
            &[61, 62, 63, 64, 61],
            &[("name", "Seam Village"), ("place", "village")],
        ));
        nodes.extend([
            node(70, 0.010, 0.010, &[]),
            node(71, 0.010, 0.012, &[]),
            node(72, 0.012, 0.012, &[]),
            node(73, 0.012, 0.010, &[]),
        ]);
        ways.push(way(
            70,
            &[70, 71, 72, 73, 70],
            &[("name", "Garden Village"), ("place", "village")],
        ));
        write_pbf(&input, &[nodes, ways]);
        build_with_test_areas(&BuildOsmOptions {
            inputs: vec![input],
            pack: pack.clone(),
            ..BuildOsmOptions::default()
        })
        .expect("build with offline producer asset");
        let reader = PackReverseGeocoder::open(pack).expect("open atom Pack");
        (temp, reader)
    });

    pub(crate) fn border_pack() -> &'static std::path::Path {
        BORDER.1.pack.path()
    }

    fn point_response(lon: f64, lat: f64, accuracy: Option<f64>) -> serde_json::Value {
        let reader = &BORDER.1;
        let response = reader
            .reverse_with_accuracy(GeocodeOptions::at(lon, lat), accuracy)
            .expect("reverse with areas from the query point");
        serde_json::to_value(
            crate::response::reverse_collection(&reader.pack, &response).expect("render answer"),
        )
        .expect("serialize answer")
    }

    #[test]
    fn an_address_across_the_border_does_not_supply_the_town() {
        let response = point_response(0.0002, 0.001, None);
        let first = &response["features"][0]["properties"];
        assert_eq!(first["layer"], "address");
        assert_eq!(first["address"]["housenumber"], "8");
        assert_eq!(first["context"]["locality"]["name"], "East Town");
    }

    #[test]
    fn a_named_unpopulated_outline_keeps_the_municipality() {
        let response = point_response(0.000045, 0.001, None);
        let first = &response["features"][0]["properties"];
        assert_eq!(first["context"]["locality"]["name"], "East Town");
        assert_eq!(first["context"]["place"]["name"], "Garden Estate");
    }

    #[test]
    fn the_smaller_settlement_outline_wins_a_mixed_tier() {
        let response = point_response(0.011, 0.011, None);
        let first = &response["features"][0]["properties"];
        assert_eq!(first["context"]["locality"]["name"], "Garden Village");
    }

    #[test]
    fn open_land_without_records_has_the_atom_chain() {
        let response = point_response(0.002, 0.003, None);
        let first = &response["features"][0]["properties"];
        assert_eq!(first["context"]["country"]["name"], "Testland");
        assert_eq!(first["context"]["locality"]["name"], "East Town");
        assert_eq!(first["area_evidence"]["locality"]["source"], "atom");
        assert!(first["distance_m"].is_null());
    }

    #[test]
    fn a_context_only_result_uses_the_more_specific_atom_tier_as_its_primary() {
        let temp = TempDir::new("reverse-atom-primary-tier");
        let input = temp.join("nested.osm.pbf");
        let pack = temp.join("pack");
        let mut nodes = Vec::new();
        let mut ways = Vec::new();
        for (id, low, high, name, level) in [
            (10, 0.001, 0.040, "Testland", "2"),
            (20, 0.003, 0.036, "Outer Town", "8"),
            (30, 0.012, 0.024, "Inner Ward", "9"),
        ] {
            nodes.extend([
                node(id, low, low, &[]),
                node(id + 1, low, high, &[]),
                node(id + 2, high, high, &[]),
                node(id + 3, high, low, &[]),
            ]);
            let mut tags = vec![
                ("name", name),
                ("boundary", "administrative"),
                ("admin_level", level),
            ];
            if level == "2" {
                tags.push(("ISO3166-1:alpha2", "ZZ"));
            }
            ways.push(way(id, &[id, id + 1, id + 2, id + 3, id], &tags));
        }
        write_pbf(&input, &[nodes, ways]);
        build_with_test_areas(&BuildOsmOptions {
            inputs: vec![input],
            pack: pack.clone(),
            ..BuildOsmOptions::default()
        })
        .expect("build nested area Pack");
        let reader = PackReverseGeocoder::open(pack).expect("open nested area Pack");
        let options = GeocodeOptions::at(0.016, 0.016);
        let response = reader.reverse(options).expect("reverse the nested areas");
        let collection = crate::response::reverse_collection(&reader.pack, &response)
            .expect("render the nested areas");
        let feature = &collection.features[0];
        assert_eq!(feature.properties.common.id, "osm:way:30");
        assert_eq!(feature.properties.common.name, "Inner Ward");
        assert_eq!(
            feature.properties.common.label,
            "Inner Ward, Outer Town, Testland"
        );
        assert_eq!(feature.geometry.coordinates, [0.018, 0.018]);

        let explicit = reader
            .reverse(GeocodeOptions {
                layer: Some(Layer::Locality),
                ..options
            })
            .expect("reverse with an explicit locality layer");
        assert_eq!(
            explicit.result.expect("locality").id.as_deref(),
            Some("osm:way:20")
        );
    }

    #[test]
    fn a_dual_role_boundary_supplies_both_reverse_tiers() {
        let temp = TempDir::new("reverse-dual-role-boundary");
        let input = temp.join("dual-role.osm.pbf");
        let pack = temp.join("pack");
        let mut nodes = Vec::new();
        let mut ways = Vec::new();
        for (id, min, max, name, level, extra) in [
            (
                10,
                0.001,
                0.040,
                "Testland",
                "2",
                ("ISO3166-1:alpha2", "ZZ"),
            ),
            (20, 0.012, 0.024, "City State", "4", ("place", "city")),
        ] {
            nodes.extend([
                node(id, min, min, &[]),
                node(id + 1, min, max, &[]),
                node(id + 2, max, max, &[]),
                node(id + 3, max, min, &[]),
            ]);
            ways.push(way(
                id,
                &[id, id + 1, id + 2, id + 3, id],
                &[
                    ("name", name),
                    ("boundary", "administrative"),
                    ("admin_level", level),
                    extra,
                ],
            ));
        }
        write_pbf(&input, &[nodes, ways]);
        build_with_test_areas(&BuildOsmOptions {
            inputs: vec![input],
            pack: pack.clone(),
            ..BuildOsmOptions::default()
        })
        .expect("build dual-role area Pack");
        let reader = PackReverseGeocoder::open(pack).expect("open the Pack");
        let response = reader
            .reverse(GeocodeOptions::at(0.016, 0.016))
            .expect("reverse the dual-role area");
        let collection =
            crate::response::reverse_collection(&reader.pack, &response).expect("render reverse");
        let context = &collection.features[0].properties.common.context;
        assert_eq!(context.region.as_ref().expect("region").id, "osm:way:20");
        assert_eq!(
            context.locality.as_ref().expect("locality").id,
            "osm:way:20"
        );
    }

    #[test]
    fn a_margin_uses_the_edge_that_changes_the_level() {
        let response = point_response(0.0001, -0.001, None);
        let evidence = &response["features"][0]["properties"]["area_evidence"];
        let margin = evidence["locality"]["margin_m"]
            .as_f64()
            .expect("town margin");
        let expected = crate::util::geo::haversine_m(0.0001, -0.001, 0.0, -0.001);
        assert!(
            (margin - expected).abs() < 0.01,
            "{margin}m versus {expected}m"
        );
        assert!(evidence["country"]["margin_m"].is_null());
    }

    #[test]
    fn only_a_circle_that_reaches_the_border_offers_the_other_town() {
        let answer = |accuracy| point_response(0.0001, -0.001, Some(accuracy));
        let wide = answer(20.0);
        let evidence = &wide["features"][0]["properties"]["area_evidence"];
        assert_eq!(evidence["locality"]["ambiguous"], true);
        assert_eq!(evidence["locality"]["alternatives"][0]["name"], "West Town");
        assert_eq!(evidence["country"]["ambiguous"], false);
        let narrow = answer(5.0);
        assert_eq!(
            narrow["features"][0]["properties"]["area_evidence"]["locality"]["ambiguous"],
            false
        );
    }

    #[test]
    fn a_polar_circle_keeps_the_far_edge_on_its_longitude_segment() {
        let dir = TempDir::new("reverse-atom-polar-circle");
        let input = dir.join("world.osm.pbf");
        let pack = dir.join("pack");
        write_pbf(
            &input,
            &[
                vec![
                    node(
                        1,
                        89.99995,
                        -20.0,
                        &[("addr:housenumber", "1"), ("addr:street", "Polar Road")],
                    ),
                    node(2, 89.9988, 140.0, &[]),
                    node(3, 89.9988, 178.0, &[]),
                    node(4, 89.999, 178.0, &[]),
                    node(5, 89.999, 140.0, &[]),
                ],
                vec![way(
                    10,
                    &[2, 3, 4, 5, 2],
                    &[("name", "Polar Village"), ("place", "village")],
                )],
            ],
        );
        build_with_test_areas(&BuildOsmOptions {
            inputs: vec![input],
            pack: pack.clone(),
            ..BuildOsmOptions::default()
        })
        .expect("build polar Pack");
        let reader = PackReverseGeocoder::open(pack).expect("open polar Pack");
        let evidence = |radius| {
            let response = reader
                .reverse_with_accuracy(GeocodeOptions::at(-20.0, 89.99995), Some(radius))
                .expect("reverse at the pole");
            let rendered = crate::response::reverse_collection(&reader.pack, &response)
                .expect("render polar answer");
            let output = serde_json::to_value(rendered).expect("serialize polar answer");
            output["features"][0]["properties"]["area_evidence"]["locality"].clone()
        };
        assert!(evidence(110.0).is_null());
        assert_eq!(evidence(120.0)["alternatives"][0]["name"], "Polar Village");
    }
}
