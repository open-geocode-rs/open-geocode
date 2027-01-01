use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    sync::Arc,
};

use geo::{
    Area, BoundingRect, Centroid, Contains, Coord, InteriorPoint, Intersects, LineString,
    MultiPolygon, Polygon, PreparedGeometry, Rect, Relate,
};
use rayon::prelude::*;
use rstar::{AABB, RTree, RTreeObject};

use crate::geo::Entrance;
use crate::geo::Extent;
use crate::geo::point_geometry;
use crate::{
    builder::report::BuilderReport,
    country::CountryCode,
    enclosing::AreaTags,
    error::{Error, Result},
    extsort::{Scratch, ScratchFile, Spill, Spool, SpoolFile},
    memory::MemoryBudget,
    pack::RowIndex,
    record::chain::{ChainArea, name_chain},
    record::context::{AdminContextTuple, RecordContext},
    record::{
        ADMIN_LEVEL, Layer, LocationPrecision, ObjectType, PlaceLayer, PlaceRecord, Prominence,
        Record, SourceProvenance, place_rank,
    },
    util::{
        fold::search_key,
        geo::{EARTH_RADIUS_M, point_lon_lat},
        text::normalize_for_compare,
    },
};

use super::{
    areas::AtomIndex,
    checkpoint::TownVote,
    containment::{
        SHAPES_LABEL, ShapeRef, ShapeWriter, Shapes, encode_shape, ground, narrowest_extent,
    },
    place::place_layer,
    poi::{PoiCandidate, outline},
    street::is_settlement,
    tags::{OsmTags, alternate_names, item, language_names, prominence},
    timezone::Timezones,
};

mod levels;
mod links;
mod tiers;
mod town;
use links::TownLinks;
pub(super) use links::{LinkedTown, is_part_of_a_town, link_towns};
pub(super) use tiers::assign_tiers;
use town::{AreaTown, Names, Shown, Spot, Statement, Votes};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PolygonRelation {
    pub object_id: i64,
    pub members: Vec<BoundaryRelationMember>,
    pub label: Option<i64>,
    pub tags: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BoundaryRelationMember {
    pub way_id: i64,
    pub role: BoundaryMemberRole,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BoundaryMemberRole {
    Outer,
    Inner,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Vertex {
    pub node_id: i64,
    pub lat: f64,
    pub lon: f64,
}

#[derive(Debug)]
pub(crate) struct BoundaryIndex {
    boundaries: Vec<AcceptedBoundary>,
    atoms: AtomIndex<Option<usize>>,
    dots: RTree<TownDot>,
    by_record: HashMap<RowIndex, usize>,
    votes: Votes,
}

#[derive(Debug, Clone)]
pub(crate) struct TownDot {
    pub(crate) record_id: RowIndex,
    pub(crate) point: [f64; 2],
    pub(crate) name: String,
    names: Names,
    pub(crate) settlement: Settlement,
    pub(crate) reach_m: f64,
    country: Option<RowIndex>,
}

impl TownDot {
    pub(crate) fn new(
        record_id: RowIndex,
        point: [f64; 2],
        name: String,
        alt_names: &[String],
        settlement: Settlement,
    ) -> Self {
        Self {
            record_id,
            point,
            names: Names::new(&name, alt_names),
            name,
            settlement,
            reach_m: 0.0,
            country: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Settlement {
    pub(crate) rank: u8,
    pub(crate) prominence: Prominence,
}

impl Settlement {
    fn max(self, other: Self) -> Self {
        if other.cmp_importance(self).is_lt() {
            other
        } else {
            self
        }
    }

    fn cmp_importance(self, other: Self) -> Ordering {
        self.rank
            .cmp(&other.rank)
            .then(other.prominence.cmp(&self.prominence))
    }
}

const ENVELOPE_SLACK: f64 = 1.000_001;

const NO_AREA_TAGS: &str = "tags describe neither an administrative boundary nor a place area";
const NO_INTERIOR: &str = "no interior remained after repairing the rings";

impl RTreeObject for TownDot {
    type Envelope = AABB<[f64; 2]>;

    fn envelope(&self) -> Self::Envelope {
        let [lon, lat] = self.point;
        let angle = self.reach_m / EARTH_RADIUS_M * ENVELOPE_SLACK;
        let tall = angle.to_degrees();
        let (south, north) = ((lat - tall).max(-90.0), (lat + tall).min(90.0));
        if lat.abs() + tall >= 90.0 {
            return AABB::from_corners([-180.0, south], [180.0, north]);
        }
        let wide = (angle.sin() / lat.to_radians().cos()).asin().to_degrees();
        AABB::from_corners([lon - wide, south], [lon + wide, north])
    }
}

#[derive(Debug)]
struct AcceptedBoundary {
    record_id: RowIndex,
    layer: PlaceLayer,
    label: PlaceLayer,
    known: AreaTown,
    admin_level: Option<u8>,
    inferred_country_record_id: Option<RowIndex>,
    source_object_type: ObjectType,
    source_object_id: i64,
    bounds: Rect<f64>,
    area: f64,
    interior_point: Option<[f64; 2]>,
    town: Option<Settlement>,
}

impl AcceptedBoundary {
    fn chain_area(&self) -> ChainArea<RowIndex> {
        ChainArea {
            key: self.record_id,
            label: self.label,
            admin_level: self.admin_level,
            size: self.area,
        }
    }
}

#[derive(Clone)]
struct BuiltBoundary {
    layer: PlaceLayer,
    label: PlaceLayer,
    links: TownLinks,
    designation: Option<String>,
    admin_level: Option<u8>,
    place_type: Option<String>,
    name: String,
    alt_names: Vec<String>,
    language_names: Vec<(String, String)>,
    prominence: Prominence,
    wikidata: Option<u32>,
    inferred_country_code: Option<String>,
    subdivision_code: Option<String>,
    area_tags: AreaTags,
    plate_code: Option<String>,
    default_language: Option<String>,
    shape: ShapeRef,
    bounds: Rect<f64>,
    extent: Extent,
    area: f64,
    representative_point: [f64; 2],
    interior_point: Option<[f64; 2]>,
    rings_closed: bool,
    settled: bool,
    town: Option<u8>,
    point_names: Vec<String>,
}

impl BuiltBoundary {
    fn town_rank(&self) -> Option<u8> {
        [
            self.town,
            self.place_type.as_deref().and_then(town_rank),
            self.area_tags.place.as_deref().and_then(town_rank),
        ]
        .into_iter()
        .flatten()
        .min()
    }
}

#[derive(Clone)]
pub(crate) struct BoundaryCandidate {
    source_object_type: ObjectType,
    source_object_id: i64,
    label: Option<i64>,
    boundary: BuiltBoundary,
}

impl BoundaryCandidate {
    pub(crate) fn own_iso_point(&self) -> Option<(&str, [f64; 2])> {
        let code = if self.boundary.layer == PlaceLayer::Country {
            self.boundary.inferred_country_code.as_deref()
        } else {
            self.boundary.subdivision_code.as_deref()
        };
        Some((code?, self.boundary.interior_point?))
    }

    pub(crate) fn iso_codes(&self) -> impl Iterator<Item = &str> {
        [
            self.boundary.subdivision_code.as_deref(),
            self.boundary.inferred_country_code.as_deref(),
        ]
        .into_iter()
        .flatten()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ContextOrigin {
    Boundary(u32),
    DerivedCountry(String),
}

pub(crate) struct BoundarySet {
    candidates: Vec<BoundaryCandidate>,
    derived_countries: Vec<(String, PlaceRecord)>,
    atoms: AtomIndex,
}

struct Draft {
    candidate: BoundaryCandidate,
    block: Vec<u8>,
}

pub(crate) struct BoundaryBuilder {
    candidates: Vec<BoundaryCandidate>,
    shapes: ShapeWriter,
}

#[derive(Default)]
pub(super) struct AssetIssues {
    pub(super) repairs: BTreeMap<String, Vec<String>>,
    pub(super) rejected: BTreeMap<String, String>,
}

impl BoundaryBuilder {
    pub(crate) fn new(scratch: &Arc<Scratch>) -> Result<Self> {
        Ok(Self {
            candidates: Vec::new(),
            shapes: ShapeWriter::create(scratch, SHAPES_LABEL)?,
        })
    }

    pub(super) fn add_asset_outlines(
        &mut self,
        outlines: Vec<AssetOutline>,
        issues: &mut AssetIssues,
    ) -> Result<()> {
        let results = outlines
            .into_par_iter()
            .map(|outline| {
                let AssetOutline {
                    kind,
                    id,
                    label,
                    tags,
                    geometry,
                } = outline;
                let mut repairs = Vec::new();
                let Some(parts) = area_parts(&tags) else {
                    return (kind, id, repairs, Err(NO_AREA_TAGS));
                };
                let draft = (|| {
                    let geometry = match geometry {
                        AssetGeometry::Rings { outer, inner } => {
                            asset_geometry(outer, inner, &mut repairs)?
                        }
                        AssetGeometry::Union(polygons) => {
                            let polygons = polygons
                                .into_iter()
                                .filter_map(|AssetPolygon { shell, holes }| {
                                    asset_geometry(vec![shell], holes, &mut repairs)
                                })
                                .flat_map(|geometry| geometry.0)
                                .collect::<Vec<_>>();
                            if polygons.is_empty() {
                                return None;
                            }
                            MultiPolygon(polygons)
                        }
                    };
                    let (mut boundary, block) = built(parts, &tags, &geometry, true)?;
                    let point = super::containment::repaired_interior_point(&block)?;
                    boundary.representative_point = point;
                    boundary.interior_point = Some(point);
                    Some(Draft {
                        candidate: BoundaryCandidate {
                            source_object_type: kind,
                            source_object_id: id,
                            label,
                            boundary,
                        },
                        block,
                    })
                })()
                .ok_or(NO_INTERIOR);
                (kind, id, repairs, draft)
            })
            .collect::<Vec<_>>();
        let mut drafts = Vec::new();
        for (kind, id, repairs, draft) in results {
            if !repairs.is_empty() {
                issues
                    .repairs
                    .entry(object_key((kind, id)))
                    .or_default()
                    .extend(repairs);
            }
            match draft {
                Ok(draft) => drafts.push(draft),
                Err(reason) => {
                    issues
                        .rejected
                        .insert(object_key((kind, id)), reason.to_owned());
                }
            }
        }
        self.write(drafts)
    }

    fn write(&mut self, drafts: Vec<Draft>) -> Result<()> {
        for Draft {
            mut candidate,
            block,
        } in drafts
        {
            candidate.boundary.shape = self.shapes.write(&block)?;
            self.candidates.push(candidate);
        }
        Ok(())
    }

    pub(super) fn into_parts(self) -> Result<(Vec<BoundaryCandidate>, Shapes)> {
        Ok((self.candidates, self.shapes.finish()?))
    }
}

pub(super) struct AssetOutline {
    pub(super) kind: ObjectType,
    pub(super) id: i64,
    pub(super) label: Option<i64>,
    pub(super) tags: BTreeMap<String, String>,
    pub(super) geometry: AssetGeometry,
}

pub(super) enum AssetGeometry {
    Rings {
        outer: Vec<Vec<Vertex>>,
        inner: Vec<Vec<Vertex>>,
    },
    Union(Vec<AssetPolygon>),
}

#[derive(Clone)]
pub(super) struct AssetPolygon {
    pub(super) shell: Vec<Vertex>,
    pub(super) holes: Vec<Vec<Vertex>>,
}

impl BoundarySet {
    pub(super) fn from_atoms(candidates: Vec<BoundaryCandidate>, atoms: AtomIndex) -> Self {
        Self {
            derived_countries: derived_country_records(&candidates),
            candidates,
            atoms,
        }
    }
}

impl BoundaryCandidate {
    pub(super) fn representative(&self) -> [f64; 2] {
        self.boundary.representative_point
    }

    pub(super) fn layer(&self) -> PlaceLayer {
        self.boundary.layer
    }

    pub(super) fn admin_level(&self) -> Option<u8> {
        self.boundary.admin_level
    }

    pub(super) fn is_administrative(&self) -> bool {
        self.admin_level().is_some()
    }

    pub(super) fn keep_informal_places_out_of_the_tiers(&mut self) {
        let boundary = &mut self.boundary;
        let informal = boundary.place_type.as_deref().is_some_and(|place| {
            matches!(
                normalize_for_compare(place).as_str(),
                "locality" | "country" | "region" | "state" | "province"
            )
        });
        if informal {
            boundary.layer = PlaceLayer::Place;
            boundary.label = PlaceLayer::Place;
        }
    }

    #[cfg(test)]
    pub(super) fn linked_town_names(&self) -> Vec<&str> {
        let linked = self.boundary.links.linked.iter();
        linked.map(|town| town.name.as_str()).collect()
    }

    pub(super) fn atom_source(&self) -> (u8, i64) {
        (
            object_type_code(self.source_object_type),
            self.source_object_id,
        )
    }

    pub(super) fn chain_area(&self) -> ChainArea<u64> {
        let (kind, id) = self.atom_source();
        let boundary = &self.boundary;
        ChainArea {
            key: (u64::from(kind) << 62) | id.unsigned_abs(),
            label: boundary.label,
            admin_level: boundary.admin_level,
            size: boundary.area,
        }
    }

    pub(super) fn atom_source_name(&self) -> String {
        object_key((self.source_object_type, self.source_object_id))
    }

    pub(super) fn atom_names(&self) -> (&str, &[String]) {
        (&self.boundary.name, &self.boundary.alt_names)
    }

    pub(super) fn atom_shape<'a>(&self, shapes: &'a Shapes) -> Result<&'a [u8]> {
        shapes
            .block(self.boundary.shape)
            .ok_or(Error::Decode("an admin area's shape is missing"))
    }

    pub(super) fn encode_atom_row(&self, output: &mut Vec<u8>) {
        let mut row = self.clone();
        row.boundary.shape = ShapeRef::default();
        SetItem::Candidate(Box::new(row)).encode(output);
    }

    pub(super) fn decode_atom_row(input: &mut &[u8]) -> Result<Self> {
        match SetItem::decode(input)? {
            SetItem::Candidate(candidate) if candidate.boundary.shape == ShapeRef::default() => {
                Ok(*candidate)
            }
            _ => Err(Error::Decode("invalid atom area row")),
        }
    }

    pub(super) fn subdivision_code(&self) -> Option<&str> {
        self.boundary.subdivision_code.as_deref()
    }

    pub(super) fn bounds(&self) -> Rect<f64> {
        self.boundary.bounds
    }

    pub(super) fn heap_bytes(&self) -> usize {
        let boundary = &self.boundary;
        let text = |value: &Option<String>| value.as_ref().map_or(0, String::capacity);
        std::mem::size_of::<Self>()
            + boundary.name.capacity()
            + boundary.alt_names.capacity() * std::mem::size_of::<String>()
            + boundary
                .alt_names
                .iter()
                .map(String::capacity)
                .sum::<usize>()
            + boundary.point_names.capacity() * std::mem::size_of::<String>()
            + boundary
                .point_names
                .iter()
                .map(String::capacity)
                .sum::<usize>()
            + text(&boundary.place_type)
            + text(&boundary.inferred_country_code)
            + text(&boundary.subdivision_code)
            + text(&boundary.area_tags.boundary)
            + text(&boundary.area_tags.place)
            + text(&boundary.plate_code)
            + text(&boundary.designation)
            + boundary.links.heap_bytes()
            + text(&boundary.default_language)
            + boundary.language_names.capacity() * std::mem::size_of::<(String, String)>()
            + boundary
                .language_names
                .iter()
                .map(|(code, name)| code.capacity() + name.capacity())
                .sum::<usize>()
    }
}

impl BoundarySet {
    pub(crate) fn heap_bytes(&self) -> usize {
        self.candidates
            .iter()
            .map(BoundaryCandidate::heap_bytes)
            .sum()
    }

    pub(crate) fn len(&self) -> usize {
        self.candidates.len()
    }

    pub(crate) fn place_records(&self, report: &mut BuilderReport) -> Vec<(ContextOrigin, Record)> {
        let mut records = Vec::new();
        for (code, record) in &self.derived_countries {
            report.accept_place(PlaceLayer::Country);
            records.push((
                ContextOrigin::DerivedCountry(code.clone()),
                Record::Place(PlaceLayer::Country, record.clone()),
            ));
        }
        for (index, candidate) in self.candidates.iter().enumerate() {
            let boundary = &candidate.boundary;
            if boundary.admin_level.is_some() {
                report.accept_place(boundary.layer);
            } else {
                report.accept_place_area(boundary.layer);
            }
            records.push((
                ContextOrigin::Boundary(index as u32),
                Record::Place(
                    boundary.layer,
                    PlaceRecord {
                        name: boundary.name.clone(),
                        alt_names: boundary
                            .alt_names
                            .iter()
                            .chain(&boundary.point_names)
                            .cloned()
                            .collect(),
                        place_type: match (boundary.admin_level, &boundary.place_type) {
                            (Some(level), _) => format!("{ADMIN_LEVEL}{level}"),
                            (None, Some(place)) => place.clone(),
                            (None, None) => "area".to_string(),
                        },
                        geometry: point_geometry(
                            boundary.representative_point[0],
                            boundary.representative_point[1],
                        ),
                        source: SourceProvenance::osm(
                            candidate.source_object_type,
                            candidate.source_object_id,
                        ),
                        prominence: boundary.prominence,
                        wikidata: boundary.wikidata,
                    },
                ),
            ));
        }
        records
    }

    pub(crate) fn place_links(&mut self) -> PlaceLinks {
        let mut links = PlaceLinks {
            labels: HashMap::new(),
            items: HashMap::new(),
            names: HashMap::new(),
            matched: HashMap::new(),
            brought: HashMap::new(),
            waiting: Vec::new(),
            strongest: vec![None; self.candidates.len()],
            lookup_bytes: 0,
            brought_list_bytes: 0,
        };
        for (index, candidate) in self.candidates.iter_mut().enumerate() {
            let layer = candidate.layer();
            if let Some(label) = candidate.label.take() {
                links.labels.entry((label, layer)).or_insert(index);
            }
            if let Some(item) = candidate.boundary.wikidata {
                links.items.entry((item, layer)).or_default().push(index);
            }
            links
                .names
                .entry((normalize_for_compare(&candidate.boundary.name), layer))
                .or_default()
                .push(index);
        }
        links.lookup_bytes = links.measure_lookups();
        links
    }

    pub(crate) fn match_place_point(
        &self,
        links: &mut PlaceLinks,
        at: u64,
        layer: PlaceLayer,
        place: &PlaceRecord,
    ) {
        let found = links.find(
            layer,
            place,
            |index, point| self.holds(index, point),
            |index, point| self.contains(index, point),
        );
        match (found, place.wikidata) {
            (Some((index, link)), item) => {
                links.matched.insert(at, (index, link));
                if let Some(item) = item {
                    let list = links.brought.entry((item, layer)).or_default();
                    let capacity = list.capacity();
                    list.push(index);
                    links.brought_list_bytes +=
                        (list.capacity() - capacity) * std::mem::size_of::<usize>();
                }
            }
            (None, Some(item)) => {
                if let Some(point) = point_lon_lat(&place.geometry) {
                    links.waiting.push((at, item, layer, point));
                }
            }
            (None, None) => {}
        }
    }

    pub(crate) fn group_place_points(&self, links: &mut PlaceLinks) {
        for (at, item, layer, point) in std::mem::take(&mut links.waiting) {
            let held = links.brought.get(&(item, layer)).and_then(|boundaries| {
                boundaries
                    .iter()
                    .filter(|&&index| self.holds(index, point))
                    .min()
                    .copied()
            });
            if let Some(index) = held {
                links.matched.insert(at, (index, PlaceLink::Item));
            }
        }
    }

    pub(crate) fn merge_place_point(
        &mut self,
        links: &mut PlaceLinks,
        at: u64,
        place: &PlaceRecord,
    ) -> bool {
        let Some(&(index, link)) = links.matched.get(&at) else {
            return false;
        };
        let boundary = &mut self.candidates[index].boundary;
        if links.strongest[index].is_none_or(|held| held.link < link)
            && let Some(point) = point_lon_lat(&place.geometry)
        {
            links.strongest[index] = Some(Strongest {
                link,
                point,
                item: place.wikidata,
            });
        }
        for name in std::iter::once(&place.name).chain(&place.alt_names) {
            let folded = name.to_lowercase();
            let known = std::iter::once(&boundary.name)
                .chain(&boundary.alt_names)
                .chain(&boundary.point_names)
                .any(|known| known.to_lowercase() == folded);
            if !known {
                boundary.point_names.push(name.clone());
            }
        }
        boundary.prominence = boundary.prominence.max(place.prominence);
        boundary.settled |= is_settlement(&place.place_type);
        if let Some(rank) = town_rank(&place.place_type) {
            boundary.town = Some(boundary.town.map_or(rank, |held| held.min(rank)));
        }
        true
    }

    pub(crate) fn finish_place_merges(&mut self, links: PlaceLinks) {
        for (candidate, strongest) in self.candidates.iter_mut().zip(links.strongest) {
            if let Some(Strongest { point, item, .. }) = strongest {
                candidate.boundary.representative_point = point;
                candidate.boundary.wikidata = candidate.boundary.wikidata.or(item);
            }
        }
    }

    fn holds(&self, index: usize, [lon, lat]: [f64; 2]) -> bool {
        self.candidates[index]
            .bounds()
            .intersects(&Coord { x: lon, y: lat })
    }

    fn contains(&self, index: usize, point: [f64; 2]) -> bool {
        let id = self.candidates[index].atom_source();
        self.atoms.at(point, |mut rows| {
            Iterator::any(&mut rows, |row| row.atom_source() == id)
        }) == Some(true)
    }

    pub(crate) fn is_settled(&self, index: usize) -> bool {
        self.candidates[index].boundary.settled
    }

    pub(crate) fn context_names(
        &self,
        boundary_record_ids: &[RowIndex],
        country_record_ids: &HashMap<String, RowIndex>,
    ) -> HashMap<RowIndex, Vec<String>> {
        let names = |name: &String, alt_names: &[String]| {
            std::iter::once(name)
                .chain(alt_names)
                .cloned()
                .collect::<Vec<_>>()
        };
        let boundaries =
            self.candidates
                .iter()
                .zip(boundary_record_ids)
                .map(|(candidate, record_id)| {
                    let boundary = &candidate.boundary;
                    (*record_id, names(&boundary.name, &boundary.alt_names))
                });
        let countries = self.derived_countries.iter().filter_map(|(code, record)| {
            Some((
                *country_record_ids.get(code)?,
                names(&record.name, &record.alt_names),
            ))
        });
        boundaries.chain(countries).collect()
    }

    pub(crate) fn area_tags(
        &self,
        boundary_record_ids: &[RowIndex],
    ) -> BTreeMap<RowIndex, AreaTags> {
        self.per_boundary(boundary_record_ids, |boundary| {
            Some(boundary.area_tags.clone())
        })
    }

    fn per_boundary<T, C: FromIterator<(RowIndex, T)>>(
        &self,
        boundary_record_ids: &[RowIndex],
        value: impl Fn(&BuiltBoundary) -> Option<T>,
    ) -> C {
        self.candidates
            .iter()
            .zip(boundary_record_ids)
            .filter_map(|(candidate, record_id)| Some((*record_id, value(&candidate.boundary)?)))
            .collect()
    }

    pub(crate) fn areas<'a>(
        &'a self,
        codes: impl IntoIterator<Item = &'a str>,
    ) -> BTreeMap<&'a str, Option<impl Fn([f64; 2]) -> bool + 'a>> {
        let mut closed = BTreeMap::<String, bool>::new();
        for row in self.atoms.rows() {
            let boundary = &row.boundary;
            for code in [
                boundary.subdivision_code.as_deref(),
                boundary.inferred_country_code.as_deref(),
            ]
            .into_iter()
            .flatten()
            {
                *closed.entry(code.to_ascii_uppercase()).or_insert(true) &= boundary.rings_closed;
            }
        }
        codes
            .into_iter()
            .map(|code| {
                let whole = closed.get(&code.to_ascii_uppercase()) == Some(&true);
                (code, whole.then(|| self.area(code)))
            })
            .collect()
    }

    fn area<'a>(&'a self, code: &'a str) -> impl Fn([f64; 2]) -> bool + 'a {
        let subdivision = code.contains('-');
        let matches = move |candidate: &BoundaryCandidate| {
            let boundary = &candidate.boundary;
            let held = if subdivision {
                boundary.subdivision_code.as_deref()
            } else {
                boundary.inferred_country_code.as_deref()
            };
            held.is_some_and(|held| held.eq_ignore_ascii_case(code))
        };
        move |point| {
            self.atoms
                .at(point, |mut rows| Iterator::any(&mut rows, matches))
                == Some(true)
        }
    }

    pub(crate) fn country_codes(
        &self,
        boundary_record_ids: &[RowIndex],
        country_record_ids: &HashMap<String, RowIndex>,
    ) -> HashMap<RowIndex, CountryCode> {
        let boundaries = self
            .candidates
            .iter()
            .zip(boundary_record_ids)
            .filter(|(candidate, _)| candidate.boundary.layer == PlaceLayer::Country)
            .filter_map(|(candidate, record_id)| {
                let code = candidate.boundary.inferred_country_code.as_deref()?;
                Some((*record_id, CountryCode::parse(code)?))
            });
        let derived = country_record_ids
            .iter()
            .filter_map(|(code, record_id)| Some((*record_id, CountryCode::parse(code)?)));
        boundaries.chain(derived).collect()
    }

    pub(crate) fn language_names(
        &self,
        boundary_record_ids: &[RowIndex],
    ) -> HashMap<RowIndex, crate::pack::LanguageNames> {
        self.per_boundary(boundary_record_ids, |boundary| {
            (!boundary.language_names.is_empty()).then(|| boundary.language_names.clone())
        })
    }

    pub(crate) fn settlement_names(
        &self,
        boundary_record_ids: &[RowIndex],
    ) -> HashMap<RowIndex, crate::pack::LanguageNames> {
        self.per_boundary(boundary_record_ids, |boundary| {
            let town = boundary.links.settlement()?;
            (search_key(&town.name) != search_key(&boundary.name)).then(|| {
                let own = (String::new(), town.name.clone());
                std::iter::once(own)
                    .chain(town.language_names.iter().cloned())
                    .collect()
            })
        })
    }

    pub(crate) fn subdivision_codes(
        &self,
        boundary_record_ids: &[RowIndex],
    ) -> HashMap<RowIndex, String> {
        self.per_boundary(boundary_record_ids, |boundary| {
            boundary.subdivision_code.clone()
        })
    }

    pub(crate) fn plate_codes(
        &self,
        boundary_record_ids: &[RowIndex],
    ) -> HashMap<RowIndex, String> {
        self.per_boundary(boundary_record_ids, |boundary| boundary.plate_code.clone())
    }

    pub(crate) fn default_languages(
        &self,
        boundary_record_ids: &[RowIndex],
    ) -> HashMap<RowIndex, String> {
        self.per_boundary(boundary_record_ids, |boundary| {
            boundary.default_language.clone()
        })
    }

    pub(crate) fn town_ranks(&self, boundary_record_ids: &[RowIndex]) -> Vec<(RowIndex, u8)> {
        self.per_boundary(boundary_record_ids, BuiltBoundary::town_rank)
    }

    pub(crate) fn extents(&self, boundary_record_ids: &[RowIndex]) -> Vec<(RowIndex, Extent)> {
        self.per_boundary(boundary_record_ids, |boundary| Some(boundary.extent))
    }

    pub(crate) fn region_groups(
        &self,
        boundary_record_ids: &[RowIndex],
    ) -> HashMap<RowIndex, Vec<RowIndex>> {
        let regions = self
            .candidates
            .iter()
            .zip(boundary_record_ids)
            .filter(|(candidate, _)| pairs_by_tier_group(&candidate.boundary))
            .map(|(candidate, id)| (candidate.atom_source(), *id))
            .collect::<HashMap<_, _>>();
        self.candidates
            .par_iter()
            .filter_map(|candidate| {
                let id = *regions.get(&candidate.atom_source())?;
                let region = &candidate.boundary;
                let groups = self.atoms.at(region.interior_point?, |rows| {
                    rows.filter_map(|group| {
                        let id = *regions.get(&group.atom_source())?;
                        (group.boundary.area > region.area
                            && !same_text(&group.boundary.name, &region.name))
                        .then_some(id)
                    })
                    .collect::<Vec<_>>()
                })?;
                (!groups.is_empty()).then_some((id, groups))
            })
            .collect()
    }

    pub(crate) fn into_index(
        self,
        boundary_record_ids: &[RowIndex],
        country_record_ids: &HashMap<String, RowIndex>,
    ) -> BoundaryIndex {
        let accepted = self
            .candidates
            .into_iter()
            .zip(boundary_record_ids)
            .map(|(candidate, record_id)| {
                let boundary = candidate.boundary;
                AcceptedBoundary {
                    record_id: *record_id,
                    layer: boundary.layer,
                    label: boundary.label,
                    known: AreaTown::new(&boundary.name, &boundary.alt_names, &boundary.links),
                    area: boundary.area,
                    interior_point: boundary.interior_point,
                    bounds: boundary.bounds,
                    inferred_country_record_id: boundary
                        .inferred_country_code
                        .as_deref()
                        .and_then(|code| country_record_ids.get(code).copied()),
                    town: boundary.town_rank().map(|rank| Settlement {
                        rank,
                        prominence: boundary.prominence,
                    }),
                    admin_level: boundary.admin_level,
                    source_object_type: candidate.source_object_type,
                    source_object_id: candidate.source_object_id,
                }
            })
            .collect();
        BoundaryIndex::new(accepted, self.atoms)
    }
}

pub(crate) fn record_context(
    index: &BoundaryIndex,
    record: &Record,
    own: Option<OwnArea>,
) -> Option<RecordContext> {
    let [lon, lat] = record.display_point()?;
    let own_name = match record {
        Record::Place(_, place) => Some(place.name.as_str()),
        _ => None,
    };
    Some(index.context_around([lon, lat], own_name, stated_town(record), own))
}

fn is_from_osm(source: &SourceProvenance) -> bool {
    source.object_type != ObjectType::Row
}

fn stated_town(record: &Record) -> Option<Statement<'_>> {
    let (town, is_a_vote) = match record {
        Record::Address(record) => (&record.address.locality, is_from_osm(&record.source)),
        Record::Poi(record) => {
            let address = record.address.as_ref()?;
            let has_a_number = !address.number.is_empty();
            (
                &address.locality,
                has_a_number && is_from_osm(&record.source),
            )
        }
        Record::Interpolation(record) => (&record.address.locality, false),
        _ => return None,
    };
    Some(Statement {
        town: town.as_deref()?,
        is_a_vote,
    })
}

impl BoundaryIndex {
    pub(super) fn write_reverse_atoms(
        &self,
        scratch: &Arc<Scratch>,
        memory: &Arc<MemoryBudget>,
        forced: bool,
        files: &super::areas::AtomFiles,
        cache: &std::path::Path,
        check: impl Fn() -> Result<()>,
    ) -> Result<ScratchFile> {
        let areas = self
            .boundaries
            .iter()
            .map(|area| {
                let source = (
                    object_type_code(area.source_object_type),
                    area.source_object_id,
                );
                (source, area.chain_area())
            })
            .collect();
        let town = |rows: &[RowIndex]| {
            let areas = rows.iter().filter_map(|row| self.by_record.get(row));
            let spot = Spot {
                areas: areas.map(|&at| &self.boundaries[at]).collect(),
                reaching: Vec::new(),
            };
            let Shown { town, basis } = spot.town(None, &self.votes)?;
            Some((town.record_id(), basis))
        };
        let named = super::areas::runtime::AreasAndTowns { areas, town };
        super::areas::runtime::write(scratch, memory, forced, files, cache, named, check)
    }

    pub(super) fn census_codes(
        &self,
        subdivisions: &HashMap<RowIndex, String>,
        area_names: &HashMap<RowIndex, Vec<String>>,
        gazetteer: &super::tiger::Gazetteer,
    ) -> HashMap<RowIndex, String> {
        let mut codes: HashMap<_, _> = subdivisions
            .iter()
            .filter_map(|(&id, iso)| Some((id, gazetteer.states.get(iso)?.clone())))
            .collect();
        for county in &gazetteer.counties {
            let context = self.context_for_point(county.lon, county.lat);
            let tuple = &context.admin_context;
            let Some(state) = tuple
                .get(PlaceLayer::Region)
                .and_then(|id| subdivisions.get(&id))
            else {
                continue;
            };
            if state.strip_prefix("US-") != Some(county.state.as_str()) {
                continue;
            }
            for tier in [PlaceLayer::District, PlaceLayer::SubRegion] {
                let Some(id) = tuple.get(tier) else {
                    continue;
                };
                if area_names.get(&id).is_some_and(|names| {
                    names
                        .iter()
                        .any(|name| name.eq_ignore_ascii_case(&county.name))
                }) {
                    codes.insert(id, county.code.clone());
                }
            }
        }
        codes
    }

    pub(crate) fn timezones(&self, zones: &Timezones) -> (Vec<(RowIndex, u16)>, u64) {
        let zoned = self
            .boundaries
            .par_iter()
            .filter_map(|boundary| Some((boundary.record_id, zones.of_bounds(boundary.bounds)?)))
            .collect();
        (zoned, self.boundaries.len() as u64)
    }

    fn new(boundaries: Vec<AcceptedBoundary>, atoms: AtomIndex) -> Self {
        let by_record = boundaries
            .iter()
            .enumerate()
            .map(|(at, boundary)| (boundary.record_id, at))
            .collect();
        let by_source = boundaries
            .iter()
            .enumerate()
            .map(|(at, boundary)| {
                (
                    (
                        object_type_code(boundary.source_object_type),
                        boundary.source_object_id,
                    ),
                    at,
                )
            })
            .collect::<HashMap<_, _>>();
        Self {
            boundaries,
            atoms: atoms.map_rows(|candidate| by_source.get(&candidate.atom_source()).copied()),
            dots: RTree::new(),
            by_record,
            votes: Votes::default(),
        }
    }

    pub(crate) fn add_towns(
        &mut self,
        named: impl IntoIterator<Item = (RowIndex, Settlement)>,
        dots: Vec<TownDot>,
    ) {
        for (record_id, settlement) in named {
            if let Some(&at) = self.by_record.get(&record_id) {
                let town = &mut self.boundaries[at].town;
                *town = Some(town.map_or(settlement, |held| held.max(settlement)));
            }
        }
        let dots = dots
            .into_iter()
            .map(|mut dot| {
                let [lon, lat] = dot.point;
                dot.country = self.country_of(&self.covered(lon, lat));
                dot
            })
            .collect();
        self.dots = RTree::bulk_load(dots);
        self.votes = Votes::known(&self.boundaries, self.dots.iter());
    }

    pub(crate) fn count_town_votes(
        &mut self,
        votes: impl Iterator<Item = Result<TownVote>>,
    ) -> Result<()> {
        let mut counted = std::mem::take(&mut self.votes);
        let mut votes = votes
            .filter(|vote| vote.as_ref().map_or(true, |vote| vote.counts))
            .peekable();
        while votes.peek().is_some() {
            let mut batch = votes
                .by_ref()
                .take(TOWN_VOTE_BATCH)
                .collect::<Result<Vec<_>>>()?;
            batch.par_sort_by_cached_key(|vote| AtomIndex::cache_order(vote.town.point));
            counted.count(batch.into_par_iter().map(|vote| {
                let spot = self.spot(vote.town.point, None);
                (spot, vote.town.name)
            }));
        }
        self.votes = counted;
        Ok(())
    }

    pub(crate) fn settlement_areas(&self) -> impl Iterator<Item = (RowIndex, u8, [f64; 2])> + '_ {
        self.boundaries.iter().filter_map(|boundary| {
            Some((
                boundary.record_id,
                boundary.town?.rank,
                boundary.interior_point?,
            ))
        })
    }

    pub(crate) fn areas_at(&self, lon: f64, lat: f64) -> impl Iterator<Item = RowIndex> + '_ {
        self.covered(lon, lat)
            .into_iter()
            .filter(|boundary| boundary.layer > PlaceLayer::Country)
            .map(|boundary| boundary.record_id)
    }

    pub(crate) fn smallest_area_at(
        &self,
        lon: f64,
        lat: f64,
        holds: impl Fn(RowIndex) -> bool,
    ) -> Option<RowIndex> {
        self.covered(lon, lat)
            .into_iter()
            .filter(|boundary| boundary.layer > PlaceLayer::Country && holds(boundary.record_id))
            .min_by(|left, right| left.area.total_cmp(&right.area))
            .map(|boundary| boundary.record_id)
    }

    pub(crate) fn area_context(&self, own: OwnArea, located: RecordContext) -> RecordContext {
        let is_around = |area: &AcceptedBoundary| area.area > own.area;
        let covered = own
            .point
            .map_or_else(Vec::new, |[lon, lat]| self.covered(lon, lat));
        let around = Spot {
            areas: covered
                .iter()
                .copied()
                .filter(|area| is_around(area))
                .collect(),
            reaching: Vec::new(),
        };
        let inside = Spot {
            areas: covered,
            reaching: Vec::new(),
        };
        let of_its_houses = inside.town(None, &self.votes);
        let shown = of_its_houses
            .filter(|shown| shown.town.area().is_some_and(is_around))
            .or_else(|| around.town(None, &self.votes));
        let mut admin_context = self.named(&inside.areas, shown.or(of_its_houses)).tuple;
        admin_context.retain(|entry| {
            self.by_record
                .get(&entry.record_id)
                .is_none_or(|&at| is_around(&self.boundaries[at]))
        });
        RecordContext {
            town: shown.map(|shown| shown.basis),
            admin_context,
            outer_only: true,
            ..located
        }
    }

    pub(crate) fn context_for_point(&self, lon: f64, lat: f64) -> RecordContext {
        self.context_around([lon, lat], None, None, None)
    }

    pub(crate) fn own_area(&self, origin: u32) -> Option<OwnArea> {
        self.boundaries
            .get(usize::try_from(origin).ok()?)
            .map(|boundary| OwnArea {
                area: boundary.area,
                point: boundary.interior_point,
            })
    }

    fn context_around(
        &self,
        point: [f64; 2],
        own_name: Option<&str>,
        said: Option<Statement<'_>>,
        own: Option<OwnArea>,
    ) -> RecordContext {
        let [lon, lat] = point;
        if (self.boundaries.is_empty() && self.dots.size() == 0)
            || !lon.is_finite()
            || !lat.is_finite()
        {
            return RecordContext::default();
        }

        let spot = self.spot(point, own_name);
        let shown = spot.town(said, &self.votes);
        let at = self.named(&spot.areas, shown);
        let around = own
            .and_then(|own| own.point)
            .filter(|inner| *inner != point)
            .map(|[lon, lat]| self.covered(lon, lat));
        let (covered, derived_country) = match around {
            Some(around) => {
                let derived_country = self.named(&around, None).derived_country;
                (around, derived_country)
            }
            None => (spot.areas, at.derived_country),
        };
        RecordContext {
            admin_context: at.tuple,
            town: shown.map(|shown| shown.basis),
            outer_only: false,
            enclosing: enclosing(covered, derived_country, own.map(|own| own.area)),
            zone: None,
        }
    }

    fn spot(&self, [lon, lat]: [f64; 2], own_name: Option<&str>) -> Spot<'_> {
        let areas = self.covered(lon, lat);
        let mut reaching = self
            .dots_reaching(lon, lat, self.country_of(&areas))
            .collect::<Vec<_>>();
        let is_itself =
            |dot: &TownDot| dot.point == [lon, lat] && own_name == Some(dot.name.as_str());
        if reaching.iter().any(|(dot, _)| is_itself(dot)) {
            reaching.clear();
        }
        Spot { areas, reaching }
    }

    fn covered(&self, lon: f64, lat: f64) -> Vec<&AcceptedBoundary> {
        self.atoms
            .at([lon, lat], |rows| {
                rows.filter_map(|&area| area.map(|at| &self.boundaries[at]))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn country_of(&self, covered: &[&AcceptedBoundary]) -> Option<RowIndex> {
        self.named(covered, None).tuple.country_record_id()
    }

    fn named(&self, covered: &[&AcceptedBoundary], town: Option<Shown<'_>>) -> Named {
        let mut tuple = AdminContextTuple::of_chain(&name_chain(
            covered.iter().map(|boundary| boundary.chain_area()),
            town.map(|shown| shown.town.in_chain()),
        ));
        let derived_country = match tuple.country_record_id() {
            Some(_) => None,
            None => tuple
                .region_record_id()
                .and_then(|region| self.by_record.get(&region))
                .and_then(|&at| self.boundaries[at].inferred_country_record_id),
        };
        if let Some(country) = derived_country {
            tuple.set(PlaceLayer::Country, country);
        }
        Named {
            tuple,
            derived_country,
        }
    }

    fn dots_reaching(
        &self,
        lon: f64,
        lat: f64,
        country: Option<RowIndex>,
    ) -> impl Iterator<Item = (&TownDot, f64)> {
        [lon, lon + 360.0, lon - 360.0]
            .into_iter()
            .flat_map(move |turned| {
                self.dots
                    .locate_in_envelope_intersecting(AABB::from_point([turned, lat]))
            })
            .filter(move |dot| dot.country == country)
            .filter_map(move |dot| {
                let distance = crate::util::geo::haversine_m(lon, lat, dot.point[0], dot.point[1]);
                let share = distance / dot.reach_m;
                (share <= 1.0).then_some((dot, share))
            })
    }
}

pub(crate) fn town_rank(place_type: &str) -> Option<u8> {
    TOWN_KINDS
        .contains(&place_type)
        .then(|| place_rank(place_type))
        .flatten()
}

const TOWN_VOTE_BATCH: usize = 1 << 20;

const TOWN_KINDS: [&str; 4] = ["city", "town", "village", "hamlet"];

#[derive(Debug, Clone, Copy)]
pub(crate) struct OwnArea {
    area: f64,
    point: Option<[f64; 2]>,
}

struct Named {
    tuple: AdminContextTuple,
    derived_country: Option<RowIndex>,
}

fn enclosing(
    mut covered: Vec<&AcceptedBoundary>,
    derived_country: Option<RowIndex>,
    larger_than: Option<f64>,
) -> Vec<RowIndex> {
    covered.sort_by(|left, right| ChainArea::outside_in(&right.chain_area(), &left.chain_area()));
    covered.retain(|boundary| larger_than.is_none_or(|own| boundary.area > own));
    covered
        .iter()
        .map(|boundary| boundary.record_id)
        .chain(derived_country)
        .collect()
}

pub(super) fn area_census(tags: &BTreeMap<String, String>) -> Option<(PlaceLayer, bool)> {
    area_parts(tags).map(|parts| (parts.layer, parts.admin_level.is_some()))
}

pub(crate) fn has_area_tags(tags: &BTreeMap<String, String>) -> bool {
    area_parts(tags).is_some()
}

pub(crate) fn relation_member_role(value: &str) -> Option<BoundaryMemberRole> {
    match normalize_for_compare(value).as_str() {
        "" | "outer" => Some(BoundaryMemberRole::Outer),
        "inner" => Some(BoundaryMemberRole::Inner),
        _ => None,
    }
}

pub(crate) fn is_label_role(value: &str) -> bool {
    normalize_for_compare(value) == "label"
}

pub(crate) fn relation_way_ids(relations: &[PolygonRelation]) -> HashSet<i64> {
    relations
        .iter()
        .flat_map(|relation| relation.members.iter().map(|member| member.way_id))
        .collect()
}

fn derived_country_records(candidates: &[BoundaryCandidate]) -> Vec<(String, PlaceRecord)> {
    let actual_country_codes = candidates
        .iter()
        .filter(|candidate| candidate.boundary.layer == PlaceLayer::Country)
        .filter_map(|candidate| candidate.boundary.inferred_country_code.clone())
        .collect::<HashSet<_>>();

    let mut sources = BTreeMap::new();
    for candidate in candidates {
        if candidate.boundary.layer != PlaceLayer::Region
            || candidate.boundary.admin_level.is_none()
        {
            continue;
        }
        let Some(code) = &candidate.boundary.inferred_country_code else {
            continue;
        };
        if actual_country_codes.contains(code) || sources.contains_key(code) {
            continue;
        }
        sources.insert(
            code.clone(),
            PlaceRecord {
                name: country_name_from_code(code).to_string(),
                alt_names: Vec::new(),
                place_type: format!("derived_country:{code}"),
                geometry: point_geometry(
                    candidate.boundary.representative_point[0],
                    candidate.boundary.representative_point[1],
                ),
                source: SourceProvenance::osm(
                    candidate.source_object_type,
                    candidate.source_object_id,
                ),
                prominence: Prominence::default(),
                wikidata: None,
            },
        );
    }
    sources.into_iter().collect()
}

pub(crate) fn place_relations(
    relations: &[PolygonRelation],
    member_line: impl Fn(i64) -> Result<Option<Vec<Vertex>>> + Sync,
    entrances: &HashMap<i64, String>,
) -> Result<Vec<PoiCandidate>> {
    relations
        .par_iter()
        .filter(|stub| area_parts(&stub.tags).is_none())
        .map(|stub| {
            let Some(lines) = member_lines(stub, &member_line)? else {
                return Ok(None);
            };
            let nodes = lines
                .outer
                .iter()
                .chain(&lines.inner)
                .flatten()
                .map(|vertex| vertex.node_id)
                .collect();
            let mut seen = HashSet::new();
            let entrances = lines
                .outer
                .iter()
                .chain(&lines.inner)
                .flatten()
                .filter(|vertex| seen.insert(vertex.node_id))
                .filter_map(|vertex| {
                    let kind = entrances.get(&vertex.node_id)?;
                    Entrance::of_tag(Some(kind), vertex.lon, vertex.lat)
                })
                .collect();
            let Some((geometry, _)) = rings_geometry(lines) else {
                return Ok(None);
            };
            let Some(point) = geometry.interior_point() else {
                return Ok(None);
            };
            Ok(Some(PoiCandidate {
                object_type: ObjectType::Relation,
                object_id: stub.object_id,
                lat: point.y(),
                lon: point.x(),
                location_precision: LocationPrecision::Centroid,
                tags: stub.tags.clone(),
                outline: outline(&geometry),
                nodes,
                entrances,
            }))
        })
        .filter_map(Result::transpose)
        .collect()
}

struct MemberLines {
    outer: Vec<Vec<Vertex>>,
    inner: Vec<Vec<Vertex>>,
}

fn member_lines(
    stub: &PolygonRelation,
    member_line: &impl Fn(i64) -> Result<Option<Vec<Vertex>>>,
) -> Result<Option<MemberLines>> {
    let mut outer_segments = Vec::new();
    let mut inner_segments = Vec::new();
    for member in &stub.members {
        let Some(line) = member_line(member.way_id)? else {
            return Ok(None);
        };
        match member.role {
            BoundaryMemberRole::Outer => outer_segments.push(line),
            BoundaryMemberRole::Inner => inner_segments.push(line),
        }
    }

    Ok(Some(MemberLines {
        outer: outer_segments,
        inner: inner_segments,
    }))
}

fn rings_geometry(lines: MemberLines) -> Option<(MultiPolygon<f64>, bool)> {
    let (outer_rings, outer_closed) = stitch_rings(lines.outer);
    if outer_rings.is_empty() {
        return None;
    }
    let (inner_rings, _) = stitch_rings(lines.inner);
    Some((
        multipolygon_from_rings(outer_rings, inner_rings)?,
        outer_closed,
    ))
}

fn built(
    parts: AreaParts,
    tags: &BTreeMap<String, String>,
    geometry: &MultiPolygon<f64>,
    rings_closed: bool,
) -> Option<(BuiltBoundary, Vec<u8>)> {
    let AreaParts {
        layer,
        admin_level,
        place_type,
        name,
        alt_names,
    } = parts;
    let representative_point = representative_point(geometry)?;
    let bounds = geometry.bounding_rect()?;
    let mut block = Vec::new();
    encode_shape(geometry, &mut block)?;
    let extent = narrowest_extent(&block)?;
    Some((
        BuiltBoundary {
            layer,
            label: layer,
            links: TownLinks::default(),
            designation: tags
                .cleaned("designation")
                .filter(|_| admin_level.is_some()),
            admin_level,
            place_type,
            name,
            alt_names,
            language_names: language_names(tags),
            prominence: prominence(tags),
            wikidata: item(tags, "wikidata"),
            inferred_country_code: country_code_from_tags(tags, layer),
            subdivision_code: subdivision_code_from_tags(tags, layer),
            area_tags: AreaTags {
                territory: territory_code_from_tags(tags, layer),
                ..AreaTags::from_osm(tags)
            },
            plate_code: tags.cleaned("license_plate_code"),
            default_language: tags.cleaned("default_language"),
            shape: ShapeRef::default(),
            bounds,
            extent,
            area: ground(&block),
            representative_point,
            interior_point: geometry
                .interior_point()
                .map(|point| [point.x(), point.y()]),
            rings_closed,
            settled: false,
            town: None,
            point_names: Vec::new(),
        },
        block,
    ))
}

fn multipolygon_from_rings(
    outer_rings: Vec<Vec<Vertex>>,
    inner_rings: Vec<Vec<Vertex>>,
) -> Option<MultiPolygon<f64>> {
    let mut outers = Vec::new();
    for ring in outer_rings {
        let polygon = Polygon::new(ring_line_string(&ring), Vec::new());
        if polygon.unsigned_area() > f64::EPSILON {
            outers.push((polygon, Vec::new()));
        }
    }
    if outers.is_empty() {
        return None;
    }

    for ring in inner_rings {
        let interior = ring_line_string(&ring);
        let Some(first) = interior.points().next() else {
            continue;
        };
        if let Some((_, interiors)) = outers.iter_mut().find(|(outer, _)| outer.contains(&first)) {
            interiors.push(interior);
        }
    }

    let polygons = outers
        .into_iter()
        .map(|(outer, interiors)| Polygon::new(outer.exterior().clone(), interiors))
        .collect::<Vec<_>>();
    Some(MultiPolygon::new(polygons))
}

fn ring_line_string(ring: &[Vertex]) -> LineString<f64> {
    LineString::from(
        ring.iter()
            .map(|vertex| (vertex.lon, vertex.lat))
            .collect::<Vec<_>>(),
    )
}

fn stitch_rings(mut segments: Vec<Vec<Vertex>>) -> (Vec<Vec<Vertex>>, bool) {
    segments.retain(|segment| segment.len() >= 2);
    let mut rings = Vec::new();
    let mut closed = true;

    while let Some(mut ring) = segments.pop() {
        loop {
            if ring.len() >= 4 && ends(&ring).is_some_and(|(first, last)| first == last) {
                rings.push(ring);
                break;
            }

            let Some(index) = segments.iter().position(|segment| can_join(&ring, segment)) else {
                closed = false;
                break;
            };
            let segment = segments.swap_remove(index);
            join_segment(&mut ring, segment);
        }
    }

    (rings, closed)
}

fn asset_geometry(
    outer: Vec<Vec<Vertex>>,
    inner: Vec<Vec<Vertex>>,
    repairs: &mut Vec<String>,
) -> Option<MultiPolygon<f64>> {
    let mut shells = outer
        .into_iter()
        .filter_map(|ring| repaired_ring(ring, true, repairs))
        .map(|ring| (Polygon::new(ring, Vec::new()), Vec::new(), None))
        .collect::<Vec<_>>();
    for ring in inner
        .into_iter()
        .filter_map(|ring| repaired_ring(ring, false, repairs))
        .collect::<Vec<_>>()
    {
        let hole = Polygon::new(ring.clone(), Vec::new());
        let bounds = hole.bounding_rect()?;
        let selected = shells
            .iter_mut()
            .enumerate()
            .filter_map(|(index, (shell, _, prepared))| {
                let shell_bounds = shell.bounding_rect()?;
                if !shell_bounds.contains(&bounds) {
                    return None;
                }
                let prepared =
                    prepared.get_or_insert_with(|| PreparedGeometry::from(shell.clone()));
                prepared
                    .relate(&hole)
                    .is_covers()
                    .then(|| (index, shell.unsigned_area()))
            })
            .min_by(|(_, a), (_, b)| a.total_cmp(b));
        if let Some((index, _)) = selected {
            shells[index].1.push(ring);
        } else {
            repairs.push("dropped an inner ring outside its shell".to_string());
        }
    }
    let polygons = shells
        .into_iter()
        .map(|(shell, holes, _)| Polygon::new(shell.exterior().clone(), holes))
        .collect::<Vec<_>>();
    (!polygons.is_empty()).then_some(MultiPolygon(polygons))
}

fn repaired_ring(
    mut vertices: Vec<Vertex>,
    exterior: bool,
    repairs: &mut Vec<String>,
) -> Option<LineString<f64>> {
    let original = vertices.len();
    vertices.dedup_by_key(|vertex| {
        [
            super::containment::fixed(vertex.lon),
            super::containment::fixed(vertex.lat),
        ]
    });
    if vertices.len() != original {
        repairs.push("removed consecutive duplicate vertices".to_string());
    }
    if vertices.len() < 3 {
        return None;
    }
    let mut ring = ring_line_string(&vertices);
    let mut fixed_ring = ring
        .0
        .iter()
        .map(|point| [point.x, point.y].map(super::containment::fixed))
        .collect::<Vec<_>>();
    if let Some(kept) = trim_retraced_segments(&fixed_ring) {
        repairs.push("removed retraced ring segments".to_string());
        if kept.len() < 3 {
            return None;
        }
        let closed = kept.iter().chain(kept.front()).copied();
        ring = LineString::new(closed.clone().map(|index| ring.0[index]).collect());
        fixed_ring = closed.map(|index| fixed_ring[index]).collect();
    }
    if super::areas::ring_self_intersects(&fixed_ring) {
        repairs.push("split a self-intersecting ring by even-odd coverage".to_string());
    }
    let signed = fixed_ring
        .windows(2)
        .map(|edge| {
            let [a, b] = edge[0].map(i128::from);
            let [c, d] = edge[1].map(i128::from);
            a * d - b * c
        })
        .sum::<i128>();
    if signed != 0 && (signed > 0) != exterior {
        ring.0.reverse();
        repairs.push("reoriented a ring".to_string());
    }
    Some(ring)
}

fn trim_retraced_segments(ring: &[[i32; 2]]) -> Option<VecDeque<usize>> {
    let (_, vertices) = ring.split_last()?;
    let last = vertices.len().checked_sub(1)?;
    let retraces = |a: usize, b: usize, c: usize| {
        let [a, b, c] = [a, b, c].map(|index| vertices[index].map(i128::from));
        let [ax, ay] = [a[0] - b[0], a[1] - b[1]];
        let [cx, cy] = [c[0] - b[0], c[1] - b[1]];
        ax * cy == ay * cx && ax * cx + ay * cy > 0
    };
    if last < 2
        || !(retraces(last - 1, last, 0)
            || retraces(last, 0, 1)
            || (1..last).any(|index| retraces(index - 1, index, index + 1)))
    {
        return None;
    }

    let mut kept = VecDeque::with_capacity(vertices.len());
    for index in 0..vertices.len() {
        while kept.len() >= 2 {
            let len = kept.len();
            if !retraces(kept[len - 2], kept[len - 1], index) {
                break;
            }
            kept.pop_back();
        }
        if kept
            .back()
            .is_none_or(|&last| vertices[last] != vertices[index])
        {
            kept.push_back(index);
        }
    }
    while kept.len() >= 3 {
        let len = kept.len();
        let (first, last) = (kept[0], kept[len - 1]);
        if vertices[first] == vertices[last] || retraces(kept[len - 2], last, first) {
            kept.pop_back();
        } else if retraces(last, first, kept[1]) {
            kept.pop_front();
        } else {
            break;
        }
    }
    Some(kept)
}

fn ends(line: &[Vertex]) -> Option<(i64, i64)> {
    Some((line.first()?.node_id, line.last()?.node_id))
}

fn can_join(ring: &[Vertex], segment: &[Vertex]) -> bool {
    let (Some((ring_first, ring_last)), Some((segment_first, segment_last))) =
        (ends(ring), ends(segment))
    else {
        return false;
    };
    ring_last == segment_first
        || ring_last == segment_last
        || ring_first == segment_last
        || ring_first == segment_first
}

fn join_segment(ring: &mut Vec<Vertex>, mut segment: Vec<Vertex>) {
    let (ring_first, ring_last) = ends(ring).expect("ring has ends");
    let (segment_first, segment_last) = ends(&segment).expect("segment has ends");

    if ring_last == segment_first {
        ring.extend(segment.into_iter().skip(1));
    } else if ring_last == segment_last {
        segment.reverse();
        ring.extend(segment.into_iter().skip(1));
    } else if ring_first == segment_last {
        segment.pop();
        segment.extend(ring.iter().copied());
        *ring = segment;
    } else if ring_first == segment_first {
        segment.reverse();
        segment.pop();
        segment.extend(ring.iter().copied());
        *ring = segment;
    }
}

struct AreaParts {
    layer: PlaceLayer,
    admin_level: Option<u8>,
    place_type: Option<String>,
    name: String,
    alt_names: Vec<String>,
}

fn area_parts(tags: &BTreeMap<String, String>) -> Option<AreaParts> {
    admin_boundary_parts(tags).or_else(|| place_area_parts(tags))
}

fn admin_boundary_parts(tags: &BTreeMap<String, String>) -> Option<AreaParts> {
    if tags.cleaned("boundary").as_deref() != Some("administrative") {
        return None;
    }
    let admin_level = tags.cleaned("admin_level")?.parse::<u8>().ok()?;
    let layer = provisional_admin_layer(admin_level)?;
    let name = tags.cleaned("name")?;
    let mut alt_names = alternate_names(tags, &name);
    let codes = [
        tags.cleaned("ISO3166-1:alpha3")
            .filter(|_| admin_level <= COUNTRY_ADMIN_LEVEL),
        tags.cleaned("ISO3166-2").and_then(|code| {
            let (_, subdivision) = code.split_once('-')?;
            subdivision
                .chars()
                .all(|character| character.is_ascii_alphabetic())
                .then(|| subdivision.to_string())
        }),
    ];
    for code in codes.into_iter().flatten() {
        if code != name && !alt_names.contains(&code) {
            alt_names.push(code);
        }
    }
    Some(AreaParts {
        layer,
        admin_level: Some(admin_level),
        place_type: None,
        alt_names,
        name,
    })
}

fn place_area_parts(tags: &BTreeMap<String, String>) -> Option<AreaParts> {
    let place = tags.cleaned("place")?;
    let layer = place_layer(&place)?;
    let name = tags.cleaned("name")?;
    Some(AreaParts {
        layer,
        admin_level: None,
        place_type: Some(place),
        alt_names: alternate_names(tags, &name),
        name,
    })
}

fn country_code_from_tags(tags: &BTreeMap<String, String>, layer: PlaceLayer) -> Option<String> {
    if layer == PlaceLayer::Country {
        return tags
            .cleaned("ISO3166-1:alpha2")
            .or_else(|| tags.cleaned("country_code"))
            .map(|value| value.to_ascii_uppercase());
    }

    if layer == PlaceLayer::Region {
        let iso = tags.cleaned("ISO3166-2")?;
        let (country, _) = iso.split_once('-')?;
        if country.len() == 2
            && country
                .chars()
                .all(|character| character.is_ascii_alphabetic())
        {
            return Some(country.to_ascii_uppercase());
        }
    }

    None
}

fn territory_code_from_tags(
    tags: &BTreeMap<String, String>,
    layer: PlaceLayer,
) -> Option<CountryCode> {
    if layer == PlaceLayer::Country {
        return None;
    }
    CountryCode::parse(tags.get("ISO3166-1:alpha2")?)
}

fn subdivision_code_from_tags(
    tags: &BTreeMap<String, String>,
    layer: PlaceLayer,
) -> Option<String> {
    (layer != PlaceLayer::Country)
        .then(|| tags.cleaned("ISO3166-2"))
        .flatten()
        .filter(|code| code.contains('-'))
        .map(|code| code.to_ascii_uppercase())
}

fn country_name_from_code(code: &str) -> &str {
    match code {
        "CA" => "Canada",
        "US" => "United States",
        _ => code,
    }
}

fn pairs_by_tier_group(boundary: &BuiltBoundary) -> bool {
    boundary.admin_level.is_some()
        && matches!(boundary.layer.record_layer(), Layer::Region | Layer::Place)
}

const RANKED_ADMIN_LEVELS: std::ops::RangeInclusive<u8> = COUNTRY_ADMIN_LEVEL..=11;

fn provisional_admin_layer(admin_level: u8) -> Option<PlaceLayer> {
    if !RANKED_ADMIN_LEVELS.contains(&admin_level) {
        return None;
    }
    Some(conventional_admin_layer(admin_level).unwrap_or(PlaceLayer::SubNeighbourhood))
}

fn contains_for_level_assignment(
    shapes: &Shapes,
    area: &BuiltBoundary,
    [lon, lat]: [f64; 2],
) -> bool {
    area.bounds.intersects(&Coord { x: lon, y: lat }) && shapes.covers(area.shape, lon, lat)
}

fn conventional_admin_layer(admin_level: u8) -> Option<PlaceLayer> {
    match admin_level {
        0..=2 => Some(PlaceLayer::Country),
        4 => Some(PlaceLayer::Region),
        6 => Some(PlaceLayer::District),
        8 => Some(PlaceLayer::Locality),
        10 => Some(PlaceLayer::Neighbourhood),
        _ => None,
    }
}

pub(super) fn country_codes_for<'a>(
    candidates: &[BoundaryCandidate],
    selected: impl IndexedParallelIterator<Item = &'a BoundaryCandidate>,
    shapes: &Shapes,
) -> Vec<Option<String>> {
    let country_boundaries = candidates
        .iter()
        .filter(|candidate| {
            candidate
                .boundary
                .admin_level
                .is_some_and(|level| level <= COUNTRY_ADMIN_LEVEL)
        })
        .filter_map(|candidate| {
            candidate
                .boundary
                .inferred_country_code
                .clone()
                .map(|code| (&candidate.boundary, code))
        })
        .collect::<Vec<_>>();

    let distinct = if country_boundaries.is_empty() {
        countries_tagged_on_boundaries(candidates)
    } else {
        country_boundaries
            .iter()
            .map(|(_, code)| code.as_str())
            .collect::<BTreeSet<_>>()
    };
    if distinct.len() <= 1 {
        let only = distinct.into_iter().next().map(str::to_string);
        return selected.map(|_| only.clone()).collect();
    }

    selected
        .map(|candidate| {
            if let Some(code) = &candidate.boundary.inferred_country_code {
                return Some(code.clone());
            }
            let point = candidate.representative();
            country_boundaries
                .iter()
                .find(|(country, _)| contains_for_level_assignment(shapes, country, point))
                .map(|(_, code)| code.clone())
        })
        .collect()
}

fn countries_tagged_on_boundaries(candidates: &[BoundaryCandidate]) -> BTreeSet<&str> {
    candidates
        .iter()
        .filter_map(|candidate| candidate.boundary.inferred_country_code.as_deref())
        .collect()
}

#[derive(Debug, Default)]
struct Countries {
    codes: Vec<String>,
}

type CountryId = Option<u16>;

impl Countries {
    fn intern(codes: Vec<Option<String>>) -> (Self, Vec<CountryId>) {
        let mut countries = Self::default();
        let mut ids = Vec::with_capacity(codes.len());
        for code in codes {
            ids.push(code.and_then(|code| countries.id_of(&code)));
        }
        (countries, ids)
    }

    fn id_of(&mut self, code: &str) -> Option<u16> {
        if let Some(at) = self.codes.iter().position(|held| held == code) {
            return u16::try_from(at).ok();
        }
        let at = u16::try_from(self.codes.len()).ok()?;
        self.codes.push(code.to_string());
        Some(at)
    }

    fn lowercased(&self) -> Vec<Option<String>> {
        self.codes
            .iter()
            .map(|code| Some(code.to_ascii_lowercase()))
            .collect()
    }
}

const COUNTRY_ADMIN_LEVEL: u8 = 2;

fn representative_point(geometry: &MultiPolygon<f64>) -> Option<[f64; 2]> {
    geometry.centroid().map(|point| [point.x(), point.y()])
}

pub(super) fn envelope_from_rect(rect: Rect<f64>) -> AABB<[f64; 2]> {
    AABB::from_corners([rect.min().x, rect.min().y], [rect.max().x, rect.max().y])
}

fn same_text(left: &str, right: &str) -> bool {
    normalize_for_compare(left) == normalize_for_compare(right)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum PlaceLink {
    Name,
    Item,
    Label,
}

pub(crate) struct PlaceLinks {
    labels: HashMap<(i64, PlaceLayer), usize>,
    items: HashMap<(u32, PlaceLayer), Vec<usize>>,
    names: HashMap<(String, PlaceLayer), Vec<usize>>,
    matched: HashMap<u64, (usize, PlaceLink)>,
    brought: HashMap<(u32, PlaceLayer), Vec<usize>>,
    waiting: Vec<(u64, u32, PlaceLayer, [f64; 2])>,
    strongest: Vec<Option<Strongest>>,
    lookup_bytes: usize,
    brought_list_bytes: usize,
}

#[derive(Debug, Clone, Copy)]
struct Strongest {
    link: PlaceLink,
    point: [f64; 2],
    item: Option<u32>,
}

fn table_bytes<K, V>(map: &HashMap<K, V>) -> usize {
    map.capacity() * 8 / 7 * (std::mem::size_of::<(K, V)>() + 1)
}

impl PlaceLinks {
    pub(crate) fn is_empty(&self) -> bool {
        self.labels.is_empty() && self.items.is_empty() && self.names.is_empty()
    }

    fn measure_lookups(&self) -> usize {
        let word = std::mem::size_of::<usize>();
        table_bytes(&self.labels)
            + table_bytes(&self.items)
            + self
                .items
                .values()
                .map(|list| list.capacity() * word)
                .sum::<usize>()
            + table_bytes(&self.names)
            + self
                .names
                .iter()
                .map(|((name, _), list)| name.capacity() + list.capacity() * word)
                .sum::<usize>()
            + self.strongest.capacity() * std::mem::size_of::<Option<Strongest>>()
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        self.lookup_bytes
            + table_bytes(&self.matched)
            + table_bytes(&self.brought)
            + self.brought_list_bytes
            + self.waiting.capacity() * std::mem::size_of::<(u64, u32, PlaceLayer, [f64; 2])>()
    }

    fn find(
        &self,
        layer: PlaceLayer,
        place: &PlaceRecord,
        holds: impl Fn(usize, [f64; 2]) -> bool,
        covers: impl Fn(usize, [f64; 2]) -> bool,
    ) -> Option<(usize, PlaceLink)> {
        let label = (place.source.object_type == ObjectType::Node)
            .then(|| self.labels.get(&(place.source.object_id, layer)))
            .flatten();
        if let Some(index) = label {
            return Some((*index, PlaceLink::Label));
        }
        let point = point_lon_lat(&place.geometry)?;
        let item = place
            .wikidata
            .and_then(|item| self.items.get(&(item, layer)))
            .and_then(|boundaries| boundaries.iter().find(|&&index| holds(index, point)));
        if let Some(&index) = item {
            return Some((index, PlaceLink::Item));
        }
        self.names
            .get(&(normalize_for_compare(&place.name), layer))?
            .iter()
            .find(|&&index| covers(index, point))
            .map(|&index| (index, PlaceLink::Name))
    }
}

pub(crate) enum SetItem {
    Candidate(Box<BoundaryCandidate>),
    DerivedCountry(String, Box<PlaceRecord>),
}

impl BoundarySet {
    pub(crate) fn save(&self, scratch: &Arc<Scratch>) -> Result<SpoolFile<SetItem>> {
        let mut spool = Spool::create(scratch, "boundaries")?;
        for candidate in &self.candidates {
            spool.write(&SetItem::Candidate(Box::new(candidate.clone())))?;
        }
        for (code, record) in &self.derived_countries {
            spool.write(&SetItem::DerivedCountry(
                code.clone(),
                Box::new(record.clone()),
            ))?;
        }
        spool.finish()
    }

    pub(crate) fn load(saved: &SpoolFile<SetItem>, atoms: AtomIndex) -> Result<Self> {
        let mut set = Self {
            candidates: Vec::new(),
            derived_countries: Vec::new(),
            atoms,
        };
        for item in saved.reader()? {
            match item? {
                SetItem::Candidate(candidate) => set.candidates.push(*candidate),
                SetItem::DerivedCountry(code, record) => {
                    set.derived_countries.push((code, *record));
                }
            }
        }
        Ok(set)
    }
}

impl Spill for SetItem {
    fn encode(&self, out: &mut Vec<u8>) {
        use super::{checkpoint::put_f64, spill::put_strs};
        use crate::util::codec::{put_extent, put_i64, put_opt_str, put_str, put_u64};
        match self {
            Self::Candidate(candidate) => {
                out.push(0);
                out.push(object_type_code(candidate.source_object_type));
                put_i64(out, candidate.source_object_id);
                match candidate.label {
                    Some(label) => {
                        out.push(1);
                        put_i64(out, label);
                    }
                    None => out.push(0),
                }
                let boundary = &candidate.boundary;
                out.push(boundary.layer as u8);
                out.push(boundary.label as u8);
                boundary.links.put(out);
                put_opt_str(out, boundary.designation.as_deref());
                out.push(
                    boundary
                        .admin_level
                        .map_or(0, |level| level.saturating_add(1)),
                );
                put_opt_str(out, boundary.place_type.as_deref());
                put_str(out, &boundary.name);
                put_strs(out, &boundary.alt_names);
                put_u64(out, boundary.language_names.len() as u64);
                for (code, name) in &boundary.language_names {
                    put_str(out, code);
                    put_str(out, name);
                }
                out.push(boundary.prominence.to_byte());
                out.push(boundary.prominence.importance);
                put_u64(out, boundary.wikidata.map_or(0, u64::from));
                put_opt_str(out, boundary.inferred_country_code.as_deref());
                put_opt_str(out, boundary.subdivision_code.as_deref());
                boundary.area_tags.put(out);
                put_opt_str(out, boundary.plate_code.as_deref());
                put_opt_str(out, boundary.default_language.as_deref());
                put_u64(out, boundary.shape.offset);
                put_u64(out, boundary.shape.bytes);
                let (min, max) = (boundary.bounds.min(), boundary.bounds.max());
                for value in [min.x, min.y, max.x, max.y, boundary.area]
                    .into_iter()
                    .chain(boundary.representative_point)
                {
                    put_f64(out, value);
                }
                put_strs(out, &boundary.point_names);
                out.push(u8::from(boundary.settled));
                out.push(boundary.town.map_or(0, |rank| rank.saturating_add(1)));
                match boundary.interior_point {
                    Some(point) => {
                        out.push(1);
                        for value in point {
                            put_f64(out, value);
                        }
                    }
                    None => out.push(0),
                }
                put_extent(out, boundary.extent);
                out.push(u8::from(boundary.rings_closed));
            }
            Self::DerivedCountry(code, record) => {
                out.push(1);
                put_str(out, code);
                super::spill::encode_record(
                    out,
                    &Record::Place(PlaceLayer::Country, (**record).clone()),
                );
            }
        }
    }

    fn decode(input: &mut &[u8]) -> Result<Self> {
        use crate::util::codec::{
            get_extent, get_i64, get_opt_string, get_string, get_u8, get_u64,
        };
        let layer = |code: u8| {
            PlaceLayer::ALL
                .get(usize::from(code))
                .copied()
                .ok_or(Error::Decode("unknown place layer"))
        };
        Ok(match get_u8(input)? {
            0 => {
                let source_object_type = object_type_of(get_u8(input)?)?;
                let source_object_id = get_i64(input)?;
                let label = match get_u8(input)? {
                    0 => None,
                    1 => Some(get_i64(input)?),
                    _ => return Err(Error::Decode("invalid saved boundary label flag")),
                };
                let boundary_layer = layer(get_u8(input)?)?;
                let boundary_label = layer(get_u8(input)?)?;
                let links = TownLinks::get(input)?;
                let designation = get_opt_string(input)?;
                let admin_level = get_u8(input)?.checked_sub(1);
                let place_type = get_opt_string(input)?;
                let name = get_string(input)?;
                let alt_names = (0..get_u64(input)?)
                    .map(|_| get_string(input))
                    .collect::<Result<Vec<_>>>()?;
                let language_names = (0..get_u64(input)?)
                    .map(|_| Ok((get_string(input)?, get_string(input)?)))
                    .collect::<Result<Vec<_>>>()?;
                let prominence = Prominence::from_byte(get_u8(input)?, get_u8(input)?);
                let wikidata = match get_u64(input)? {
                    0 => None,
                    item => Some(
                        u32::try_from(item)
                            .map_err(|_| Error::Decode("Wikidata item is out of range"))?,
                    ),
                };
                let inferred_country_code = get_opt_string(input)?;
                let subdivision_code = get_opt_string(input)?;
                let area_tags = AreaTags::get(input)?;
                let plate_code = get_opt_string(input)?;
                let default_language = get_opt_string(input)?;
                let shape = ShapeRef {
                    offset: get_u64(input)?,
                    bytes: get_u64(input)?,
                };
                let mut values = [0.0; 7];
                for value in &mut values {
                    *value = super::checkpoint::get_f64(input)?;
                }
                let [min_x, min_y, max_x, max_y, area, lon, lat] = values;
                let point_names = (0..get_u64(input)?)
                    .map(|_| get_string(input))
                    .collect::<Result<Vec<_>>>()?;
                let flag = |input: &mut &[u8], what| match get_u8(input)? {
                    0 => Ok(false),
                    1 => Ok(true),
                    _ => Err(Error::Decode(what)),
                };
                let settled = flag(input, "a saved boundary's settled flag is not 0 or 1")?;
                let town = get_u8(input)?.checked_sub(1);
                let interior_point = if flag(
                    input,
                    "a saved boundary's interior point flag is not 0 or 1",
                )? {
                    Some([
                        super::checkpoint::get_f64(input)?,
                        super::checkpoint::get_f64(input)?,
                    ])
                } else {
                    None
                };
                let extent = get_extent(input)?;
                let rings_closed = flag(input, "a saved boundary's ring flag is not 0 or 1")?;
                Self::Candidate(Box::new(BoundaryCandidate {
                    source_object_type,
                    source_object_id,
                    label,
                    boundary: BuiltBoundary {
                        layer: boundary_layer,
                        label: boundary_label,
                        links,
                        designation,
                        admin_level,
                        place_type,
                        name,
                        alt_names,
                        language_names,
                        prominence,
                        wikidata,
                        inferred_country_code,
                        subdivision_code,
                        area_tags,
                        plate_code,
                        default_language,
                        shape,
                        bounds: Rect::new((min_x, min_y), (max_x, max_y)),
                        extent,
                        area,
                        representative_point: [lon, lat],
                        interior_point,
                        rings_closed,
                        settled,
                        town,
                        point_names,
                    },
                }))
            }
            1 => {
                let code = get_string(input)?;
                match super::spill::decode_record(input)? {
                    Record::Place(_, record) => Self::DerivedCountry(code, Box::new(record)),
                    _ => return Err(Error::Decode("a saved derived country is not a place")),
                }
            }
            _ => return Err(Error::Decode("unknown saved boundary item")),
        })
    }

    fn resident_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + match self {
                Self::Candidate(candidate) => candidate.heap_bytes(),
                Self::DerivedCountry(code, record) => code.len() + record.name.len() + 256,
            }
    }
}

pub(super) fn object_key((kind, id): (ObjectType, i64)) -> String {
    format!("{}:{id}", crate::record::labels::object_type_name(kind))
}

fn object_type_code(object_type: ObjectType) -> u8 {
    match object_type {
        ObjectType::Node => 0,
        ObjectType::Way => 1,
        ObjectType::Relation => 2,
        ObjectType::Row => 3,
    }
}

fn object_type_of(code: u8) -> Result<ObjectType> {
    Ok(match code {
        0 => ObjectType::Node,
        1 => ObjectType::Way,
        2 => ObjectType::Relation,
        3 => ObjectType::Row,
        _ => return Err(Error::Decode("unknown object type")),
    })
}

#[cfg(test)]
mod level_tests;
#[cfg(test)]
mod region_tests;
#[cfg(test)]
mod tests {
    use super::super::{
        areas::pack_tests::load_fixture,
        test_pbf::{TestElement, node, relation, tag_map, way},
    };
    use super::*;
    use crate::util::random::SplitMix64;

    fn settlement(kind: &str) -> Option<Settlement> {
        Some(Settlement {
            rank: town_rank(kind)?,
            prominence: Prominence::default(),
        })
    }

    fn dot_with_reach(point: [f64; 2], reach_m: f64) -> TownDot {
        let mut dot = TownDot::new(
            1,
            point,
            "Ashby".to_string(),
            &[],
            Settlement {
                rank: 2,
                prominence: Prominence::default(),
            },
        );
        dot.reach_m = reach_m;
        dot
    }

    fn reaches(dot: TownDot, [lon, lat]: [f64; 2]) -> bool {
        let mut index = BoundaryIndex::new(Vec::new(), AtomIndex::default());
        index.add_towns([], vec![dot]);
        index.dots_reaching(lon, lat, None).count() == 1
    }

    #[test]
    fn a_town_reaches_a_point_due_north_at_its_reach() {
        assert!(reaches(dot_with_reach([0.0, 0.0], 11_120.0), [0.0, 0.1]));
    }

    #[test]
    fn a_town_near_the_pole_reaches_across_it() {
        assert!(reaches(
            dot_with_reach([0.0, 89.95], 20_000.0),
            [170.0, 89.95]
        ));
    }

    #[test]
    fn a_town_reaches_across_the_antimeridian() {
        assert!(reaches(
            dot_with_reach([179.99, 0.0], 5_000.0),
            [-179.99, 0.0]
        ));
        assert!(reaches(
            dot_with_reach([-179.99, 0.0], 5_000.0),
            [179.99, 0.0]
        ));
    }

    #[test]
    fn exact_polygon_chooses_real_boundary_after_bbox_overlap() {
        let toronto = square_boundary(1, PlaceLayer::Locality, -80.0, 43.0, -79.0, 44.0);
        let oakville = square_boundary(2, PlaceLayer::Locality, -80.0, 42.0, -79.0, 43.0);
        let index = test_index(vec![toronto, oakville], [-79.5, 43.5]);

        let assignment = index.context_for_point(-79.5, 43.5);

        assert_eq!(assignment.admin_context.locality_record_id(), Some(1));
    }

    #[test]
    fn a_point_on_a_shared_edge_names_the_same_town_in_any_order() {
        let left = || square_boundary(10, PlaceLayer::Locality, -1.0, -1.0, 0.0, 1.0);
        let right = || square_boundary(11, PlaceLayer::Locality, 0.0, -1.0, 1.0, 1.0);
        for boundaries in [vec![left(), right()], vec![right(), left()]] {
            let index = test_index(boundaries, [0.0, 0.0]);
            let assignment = index.context_for_point(0.0, 0.0);
            assert_eq!(assignment.admin_context.locality_record_id(), Some(10));
        }
    }

    #[test]
    fn the_smallest_of_nested_towns_of_one_level_is_the_town() {
        let big = square_boundary(1, PlaceLayer::Locality, -2.0, -2.0, 2.0, 2.0);
        let small = square_boundary(2, PlaceLayer::Locality, -1.0, -1.0, 1.0, 1.0);
        let mid = square_boundary(3, PlaceLayer::Locality, -1.5, -1.5, 1.5, 1.5);

        for order in [vec![big, small, mid], {
            let big = square_boundary(1, PlaceLayer::Locality, -2.0, -2.0, 2.0, 2.0);
            let small = square_boundary(2, PlaceLayer::Locality, -1.0, -1.0, 1.0, 1.0);
            let mid = square_boundary(3, PlaceLayer::Locality, -1.5, -1.5, 1.5, 1.5);
            vec![mid, small, big]
        }] {
            let index = test_index(order, [0.0, 0.0]);
            let assignment = index.context_for_point(0.0, 0.0);
            assert_eq!(
                assignment.admin_context.locality_record_id(),
                Some(2),
                "the smallest covering boundary, whatever the order"
            );
        }
    }

    struct NestedArea {
        record_id: RowIndex,
        tier: PlaceLayer,
        point: [f64; 2],
        around: Vec<RowIndex>,
    }

    fn generated_nests(random: &mut SplitMix64) -> (Vec<NestedArea>, Vec<AcceptedBoundary>) {
        const NESTS: usize = 60;
        const DEEPEST: usize = 7;
        const TIERS: [PlaceLayer; 7] = [
            PlaceLayer::Region,
            PlaceLayer::SubRegion,
            PlaceLayer::District,
            PlaceLayer::SubDistrict,
            PlaceLayer::Locality,
            PlaceLayer::SubLocality,
            PlaceLayer::Neighbourhood,
        ];
        let (mut areas, mut boundaries) = (Vec::new(), Vec::new());
        for nest in 0..NESTS {
            let [mut west, mut south] = [
                10.0 + 0.05 * (nest % 10) as f64,
                10.0 + 0.05 * (nest / 10) as f64,
            ];
            let mut side = 0.04;
            let mut tiers = (0..=random.below(DEEPEST))
                .map(|_| TIERS[random.below(TIERS.len())])
                .collect::<Vec<_>>();
            tiers.sort_unstable();
            let mut around = Vec::new();
            for (depth, tier) in tiers.into_iter().enumerate() {
                let record_id = areas.len() as RowIndex + 1;
                let point = [west + side * 0.9, south + side * 0.9];
                let mut boundary =
                    square_boundary(record_id, tier, west, south, west + side, south + side);
                boundary.admin_level = Some(2 + depth as u8);
                boundary.interior_point = Some(point);
                if tier >= PlaceLayer::District && random.coin() {
                    boundary.town = settlement(["city", "town", "village"][random.below(3)]);
                }
                boundaries.push(boundary);
                areas.push(NestedArea {
                    record_id,
                    tier,
                    point,
                    around: around.clone(),
                });
                around.push(record_id);
                let inset = side * (0.05 + 0.2 * random.below(3) as f64 / 2.0);
                (west, south) = (west + inset, south + inset);
                side *= 0.5;
            }
        }
        (areas, boundaries)
    }

    #[test]
    fn an_area_of_any_nesting_names_only_areas_around_it_by_the_rule_of_its_houses() {
        let mut random = SplitMix64(276);
        let (areas, boundaries) = generated_nests(&mut random);
        let points = areas.iter().map(|area| area.point).collect::<Vec<_>>();
        let index = test_index_over(boundaries, &points);
        let (mut in_a_town, mut in_none) = (0, 0);
        for area in &areas {
            let [lon, lat] = area.point;
            let record = Record::Place(
                area.tier,
                crate::http::test_records::place(
                    area.record_id as i64,
                    "Area",
                    "administrative",
                    area.point,
                ),
            );
            let own = index.own_area(area.record_id as u32 - 1).expect("area");
            let located = record_context(&index, &record, Some(own)).expect("located");
            let context = index.area_context(own, located).admin_context;
            let house = index.context_for_point(lon, lat).admin_context;
            let case = format!(
                "area {} {:?} around {:?}: {context:?} and its house {house:?}",
                area.record_id, area.tier, area.around
            );
            for named in [&context, &house] {
                assert!(
                    named.entries().is_sorted_by_key(|entry| entry.record_id),
                    "every coarser tier holds the finer ones: {case}"
                );
            }
            assert!(
                context
                    .entries()
                    .iter()
                    .all(|entry| area.around.contains(&entry.record_id)),
                "only areas around it, never itself: {case}"
            );
            let town_of_the_houses = house.locality_record_id();
            if town_of_the_houses != Some(area.record_id) {
                assert_eq!(context.locality_record_id(), town_of_the_houses, "{case}");
            }
            if context.locality_record_id().is_some() {
                in_a_town += 1;
            } else {
                in_none += 1;
            }
        }
        assert!(in_a_town > 30 && in_none > 30, "{in_a_town} {in_none}");
    }

    #[test]
    fn an_area_that_is_its_own_town_names_the_town_of_the_ground_beside_it() {
        let mut random = SplitMix64(312);
        let (areas, boundaries) = generated_nests(&mut random);
        let points = areas.iter().map(|area| area.point).collect::<Vec<_>>();
        let index = test_index_over(boundaries, &points);
        let town_at = |[lon, lat]: [f64; 2]| {
            let context = index.context_for_point(lon, lat);
            context.admin_context.locality_record_id()
        };
        let (mut in_a_town, mut in_none) = (0, 0);
        for area in &areas {
            if town_at(area.point) != Some(area.record_id) {
                continue;
            }
            let own = index.own_area(area.record_id as u32 - 1).expect("area");
            let context = index.area_context(own, RecordContext::default());
            let beside = area.around.last().and_then(|around| {
                let around = areas.iter().find(|area| area.record_id == *around);
                town_at(around.expect("area around").point)
            });
            assert_eq!(
                context.admin_context.locality_record_id(),
                beside,
                "area {} {:?} around {:?}: {context:?}",
                area.record_id,
                area.tier,
                area.around
            );
            assert_eq!(context.town.is_some(), beside.is_some());
            *(if beside.is_some() {
                &mut in_a_town
            } else {
                &mut in_none
            }) += 1;
        }
        assert!(in_a_town > 5 && in_none > 5, "{in_a_town} {in_none}");
    }

    #[test]
    fn a_dual_role_boundary_carries_both_tiers_to_a_point() {
        let germany = square_boundary(1, PlaceLayer::Country, -9.0, -9.0, 9.0, 9.0);
        let mut berlin = square_boundary(2, PlaceLayer::Region, -1.0, -1.0, 1.0, 1.0);
        berlin.town = settlement("city");
        let index = test_index(vec![germany, berlin], [0.0, 0.0]);

        let assignment = index.context_for_point(0.0, 0.0);

        let tuple = &assignment.admin_context;
        assert_eq!(tuple.get(PlaceLayer::Region), Some(2), "Berlin the state");
        assert_eq!(tuple.get(PlaceLayer::Locality), Some(2), "Berlin the city");
        assert_eq!(tuple.get(PlaceLayer::Country), Some(1));
        assert_eq!(tuple.entries().len(), 2, "one entry for Berlin: {tuple:?}");
    }

    #[test]
    fn a_tag_makes_an_area_a_town_only_when_it_names_a_settlement() {
        let rank = |place: &str| {
            let mut area = test_boundary(PlaceLayer::Region);
            area.area_tags.place = Some(place.to_string());
            area.town_rank()
        };
        assert_eq!(rank("city"), town_rank("city"));
        assert!(rank("city") < rank("village"));
        assert_eq!(rank("suburb"), None);
        assert_eq!(rank("state"), None);
        assert_eq!(rank("island"), None);
    }

    #[test]
    fn a_saved_boundary_keeps_whether_its_rings_closed() {
        for rings_closed in [false, true] {
            let mut boundary = test_boundary(PlaceLayer::Region);
            boundary.rings_closed = rings_closed;
            boundary.settled = !rings_closed;
            boundary.point_names = vec!["Emerald City".to_string()];
            boundary.interior_point = rings_closed.then_some([0.5, -0.25]);
            let interior_point = boundary.interior_point;
            let mut bytes = Vec::new();
            SetItem::Candidate(Box::new(BoundaryCandidate {
                source_object_type: ObjectType::Relation,
                source_object_id: 60189,
                label: None,
                boundary,
            }))
            .encode(&mut bytes);
            let SetItem::Candidate(read) = SetItem::decode(&mut bytes.as_slice()).expect("decode")
            else {
                panic!("not a candidate");
            };
            assert_eq!(read.boundary.rings_closed, rings_closed);
            assert_eq!(read.boundary.settled, !rings_closed);
            assert_eq!(read.boundary.point_names, ["Emerald City"]);
            assert_eq!(read.boundary.interior_point, interior_point);
            assert_eq!(
                read.boundary.extent,
                Extent::from_sides([-10_000_000, -10_000_000, 10_000_000, 10_000_000])
            );
        }
        let mut bytes = Vec::new();
        SetItem::Candidate(Box::new(BoundaryCandidate {
            source_object_type: ObjectType::Relation,
            source_object_id: 60189,
            label: None,
            boundary: test_boundary(PlaceLayer::Region),
        }))
        .encode(&mut bytes);
        *bytes.last_mut().expect("flag") = 2;
        assert_eq!(
            SetItem::decode(&mut bytes.as_slice())
                .err()
                .map(|error| error.to_string()),
            Some(Error::Decode("a saved boundary's ring flag is not 0 or 1").to_string())
        );
    }

    #[test]
    fn a_merged_points_names_are_the_records_not_the_areas() {
        let (mut nodes, way) = square_way(1, [0.0, 0.0], [1.0, 1.0], &[]);
        nodes.push(node(
            100,
            0.2,
            0.3,
            &[("place", "city"), ("name", "Seattle")],
        ));
        let mut area = relation(
            900,
            &[(1, "outer")],
            &[
                ("boundary", "administrative"),
                ("admin_level", "8"),
                ("name", "Seattle"),
            ],
        );
        if let TestElement::Relation { nodes, .. } = &mut area {
            nodes.push((10, "label"));
        }
        let mut set = load_fixture(&[nodes, vec![way], vec![area]], &[[0.3, 0.2]]);
        let mut links = set.place_links();
        let point = PlaceRecord {
            name: "Seattle".to_string(),
            alt_names: vec!["Emerald City".to_string()],
            place_type: "city".to_string(),
            geometry: point_geometry(0.3, 0.2),
            source: SourceProvenance::osm(ObjectType::Node, 10),
            prominence: Prominence::default(),
            wikidata: None,
        };
        set.match_place_point(&mut links, 0, PlaceLayer::Locality, &point);
        set.group_place_points(&mut links);
        assert!(set.merge_place_point(&mut links, 0, &point));
        set.finish_place_merges(links);

        let places = set.place_records(&mut BuilderReport::default());
        let Record::Place(_, seattle) = &places[0].1 else {
            panic!("a boundary is a place");
        };
        assert_eq!(seattle.alt_names, ["Emerald City"]);
        assert_eq!(
            set.context_names(&[7], &HashMap::new()),
            HashMap::from([(7, vec!["Seattle".to_string()])])
        );
    }

    fn test_boundary(layer: PlaceLayer) -> BuiltBoundary {
        let ring = LineString::from(vec![
            (-1.0, -1.0),
            (1.0, -1.0),
            (1.0, 1.0),
            (-1.0, 1.0),
            (-1.0, -1.0),
        ]);
        let geometry = MultiPolygon::new(vec![Polygon::new(ring, Vec::new())]);
        BuiltBoundary {
            layer,
            label: layer,
            links: TownLinks::default(),
            designation: None,
            admin_level: Some(4),
            place_type: None,
            name: "Test".to_string(),
            alt_names: Vec::new(),
            language_names: Vec::new(),
            inferred_country_code: None,
            subdivision_code: None,
            area_tags: AreaTags::default(),
            plate_code: None,
            default_language: None,
            representative_point: representative_point(&geometry).expect("point"),
            interior_point: None,
            shape: ShapeRef::default(),
            bounds: geometry.bounding_rect().expect("bounds"),
            extent: Extent::from_sides([-10_000_000, -10_000_000, 10_000_000, 10_000_000]),
            area: geometry.unsigned_area(),
            prominence: Default::default(),
            wikidata: None,
            rings_closed: true,
            settled: false,
            town: None,
            point_names: Vec::new(),
        }
    }

    #[test]
    fn a_point_carries_every_tier_it_lies_in() {
        let district = square_boundary(1, PlaceLayer::Locality, -1.0, -1.0, 1.0, 1.0);
        let suburb = square_boundary(2, PlaceLayer::SubLocality, -0.5, -0.5, 0.5, 0.5);
        let index = test_index(vec![district, suburb], [0.0, 0.0]);

        let assignment = index.context_for_point(0.0, 0.0);

        let tuple = &assignment.admin_context;
        assert_eq!(tuple.get(PlaceLayer::Locality), Some(1), "the district");
        assert_eq!(tuple.get(PlaceLayer::SubLocality), Some(2), "the suburb");
        assert_eq!(tuple.entries().len(), 2, "both, not one: {tuple:?}");
    }

    #[test]
    fn overlapping_areas_inside_a_town_are_named_from_the_larger_to_the_smaller() {
        let layer = PlaceLayer::Locality;
        let mut town = square_boundary(1, layer, -3.0, -3.0, 3.0, 3.0);
        town.town = settlement("town");
        let smaller = square_boundary(2, layer, -1.9, -1.9, 0.3, 0.3);
        let larger = square_boundary(3, layer, -0.3, -0.3, 2.4, 2.4);
        let index = test_index(vec![town, smaller, larger], [0.0, 0.0]);

        let tuple = index.context_for_point(0.0, 0.0).admin_context;
        assert_eq!(tuple.get(layer), Some(1));
        assert_eq!(tuple.get(PlaceLayer::SubLocality), Some(3));
        assert_eq!(tuple.get(PlaceLayer::Neighbourhood), Some(2));
    }

    #[test]
    fn a_union_of_countries_is_no_area() {
        let tags = |level: &str| {
            tag_map(&[
                ("boundary", "administrative"),
                ("admin_level", level),
                ("name", "European Union"),
            ])
        };
        assert!(area_parts(&tags("1")).is_none());
        assert!(area_parts(&tags("0")).is_none());
        assert_eq!(
            area_parts(&tags("2")).map(|parts| parts.layer),
            Some(PlaceLayer::Country)
        );
    }

    #[test]
    fn areas_on_the_same_ground_inside_a_town_take_one_tier() {
        let (set, record_ids) = dutch_shared_tier_boundaries();
        assert_eq!(
            set.country_codes(&record_ids, &HashMap::new())
                .get(&2_323_309),
            CountryCode::parse("NL").as_ref()
        );
        let index = set.into_index(&record_ids, &HashMap::new());
        let tuple = index.context_for_point(0.0, 0.0).admin_context;
        assert_eq!(tuple.get(PlaceLayer::Country), Some(2_323_309));
        assert_eq!(tuple.get(PlaceLayer::Region), Some(47654));
        assert_eq!(tuple.get(PlaceLayer::Locality), Some(47811));
        assert_eq!(tuple.get(PlaceLayer::SubLocality), Some(1_411_101));
        assert_eq!(tuple.get(PlaceLayer::Neighbourhood), None);
    }

    #[test]
    fn an_area_of_the_same_level_inside_another_takes_the_next_tier() {
        let (set, record_ids) = dutch_shared_tier_boundaries();
        let index = set.into_index(&record_ids, &HashMap::new());
        let tuple = index.context_for_point(0.01, 0.0).admin_context;
        assert_eq!(tuple.get(PlaceLayer::SubLocality), Some(1_411_101));
        assert_eq!(tuple.get(PlaceLayer::Neighbourhood), Some(9_010_001));
    }

    fn dutch_shared_tier_boundaries() -> (BoundarySet, Vec<RowIndex>) {
        let mut inputs = [
            (2_323_309, "2", "Kingdom", 0.08, 0.0),
            (47796, "3", "Nederland", 0.06, 0.0),
            (47654, "4", "Noord-Holland", 0.05, 0.0),
            (47811, "8", "Amsterdam", 0.04, 0.0),
            (271_110, "10", "Amsterdam core", 0.03, 0.0),
            (1_411_101, "10", "Peer with higher id", 0.03, 0.0),
            (9_010_001, "10", "Neighbourhood", 0.0025, 0.01),
        ];
        inputs.sort_unstable_by_key(|&(id, ..)| id);
        let mut nodes = Vec::new();
        let mut ways = Vec::new();
        let mut relations = Vec::new();
        for (way_id, (id, level, name, span, center)) in (1..).zip(inputs) {
            let (corners, outline) =
                square_way(way_id, [center - span, -span], [center + span, span], &[]);
            nodes.extend(corners);
            ways.push(outline);
            let mut tags = vec![
                ("boundary", "administrative"),
                ("admin_level", level),
                ("name", name),
            ];
            if level == "2" {
                tags.push(("ISO3166-1:alpha2", "NL"));
            }
            if name == "Amsterdam" {
                tags.push(("place", "city"));
            }
            relations.push(relation(id, &[(way_id, "outer")], &tags));
        }
        let set = load_fixture(&[nodes, ways, relations], &[[0.0, 0.0], [0.01, 0.0]]);
        let record_ids = set
            .candidates
            .iter()
            .map(|candidate| candidate.source_object_id as RowIndex)
            .collect::<Vec<_>>();
        (set, record_ids)
    }

    #[test]
    fn keeps_the_subdivision_code_of_a_province_ranked_below_the_region_tier() {
        let tags = tag_map(&[("ISO3166-2", "ca-on")]);
        assert_eq!(
            subdivision_code_from_tags(&tags, PlaceLayer::SubRegion).as_deref(),
            Some("CA-ON")
        );
        assert_eq!(subdivision_code_from_tags(&tags, PlaceLayer::Country), None);
    }

    #[test]
    fn region_boundary_can_infer_country_from_iso3166_2() {
        let mut region = square_boundary(20, PlaceLayer::Region, -90.0, 40.0, -70.0, 50.0);
        region.inferred_country_record_id = Some(7);
        let index = test_index(vec![region], [-79.0, 43.0]);

        let assignment = index.context_for_point(-79.0, 43.0);

        assert_eq!(assignment.admin_context.country_record_id(), Some(7));
        assert_eq!(assignment.admin_context.region_record_id(), Some(20));
    }

    #[test]
    fn a_region_lies_in_the_larger_regions_covering_it() {
        let (nodes, ways) = [
            square_way(
                1,
                [140.0, 35.0],
                [148.0, 43.0],
                &[
                    ("boundary", "administrative"),
                    ("admin_level", "2"),
                    ("name", "日本"),
                    ("ISO3166-1:alpha2", "JP"),
                ],
            ),
            square_way(
                2,
                [140.0, 35.0],
                [144.0, 39.0],
                &[
                    ("boundary", "administrative"),
                    ("admin_level", "3"),
                    ("name", "関東地方"),
                ],
            ),
            square_way(
                3,
                [140.0, 35.0],
                [141.0, 36.0],
                &[
                    ("boundary", "administrative"),
                    ("admin_level", "4"),
                    ("name", "千葉県"),
                ],
            ),
        ]
        .into_iter()
        .unzip::<_, _, Vec<_>, Vec<_>>();
        let set = load_fixture(
            &[nodes.into_iter().flatten().collect(), ways],
            &[[140.5, 35.5]],
        );
        let groups = set.region_groups(&[100, 101, 102]);
        assert_eq!(groups, HashMap::from([(102, vec![101])]));
    }

    #[test]
    fn builds_relation_polygons_from_stitched_member_ways_and_derives_countries() {
        let tags = |name: &'static str, iso: &'static str, wiki: &'static str| {
            [
                ("boundary", "administrative"),
                ("admin_level", "4"),
                ("name", name),
                ("name:fr", name),
                ("ISO3166-2", iso),
                ("wikidata", "Q1904"),
                ("wikipedia", wiki),
                ("source", "survey"),
            ]
        };
        let set = load_fixture(
            &[
                vec![
                    node(10, 40.0, -80.0, &[]),
                    node(11, 40.0, -70.0, &[]),
                    node(12, 50.0, -70.0, &[]),
                    node(13, 50.0, -80.0, &[]),
                ],
                vec![way(1, &[10, 11, 12], &[]), way(2, &[10, 13, 12], &[])],
                vec![
                    relation(
                        100,
                        &[(1, "outer"), (2, "outer")],
                        &tags("Ontario", "CA-ON", "en:Ontario"),
                    ),
                    relation(
                        101,
                        &[(1, "outer"), (3, "outer")],
                        &tags("Broken", "CA-QC", "en:Broken"),
                    ),
                ],
            ],
            &[[-75.0, 45.0]],
        );
        assert_eq!(
            set.len(),
            1,
            "a relation with an unresolved member is skipped"
        );
        let mut report = BuilderReport::default();
        let places = set.place_records(&mut report);
        assert_eq!(places.len(), 2);
        assert_eq!(places[0].0, ContextOrigin::DerivedCountry("CA".into()));
        assert_eq!(places[0].1.label(), "Canada");
        assert_eq!(places[1].0, ContextOrigin::Boundary(0));
        assert_eq!(places[1].1.id(), "osm:relation:100");
        let Record::Place(_, ontario) = &places[1].1 else {
            panic!("a boundary is a place");
        };
        assert_eq!(ontario.wikidata, Some(1904));
        assert_eq!(
            ontario.prominence,
            Prominence {
                importance: 0,
                linked: true,
                languages: 1,
            }
        );
        assert_eq!(report.accepted.place_nodes, 2);

        let index = set.into_index(&[5], &HashMap::from([("CA".to_string(), 4)]));
        let context = index.context_for_point(-75.0, 45.0);
        assert_eq!(context.admin_context.region_record_id(), Some(5));
        assert_eq!(context.admin_context.country_record_id(), Some(4));
    }

    fn square_boundary(
        record_id: RowIndex,
        layer: PlaceLayer,
        min_x: f64,
        min_y: f64,
        max_x: f64,
        max_y: f64,
    ) -> AcceptedBoundary {
        let polygon = Polygon::new(
            LineString::from(vec![
                (min_x, min_y),
                (max_x, min_y),
                (max_x, max_y),
                (min_x, max_y),
                (min_x, min_y),
            ]),
            Vec::new(),
        );
        let geometry = MultiPolygon::new(vec![polygon]);
        AcceptedBoundary {
            record_id,
            layer,
            label: layer,
            known: AreaTown::default(),
            admin_level: Some(8),
            inferred_country_record_id: None,
            source_object_type: ObjectType::Relation,
            source_object_id: record_id as i64,
            area: geometry.unsigned_area(),
            interior_point: None,
            town: None,
            bounds: geometry.bounding_rect().expect("bounds"),
        }
    }

    fn square_way(
        id: i64,
        [west, south]: [f64; 2],
        [east, north]: [f64; 2],
        tags: &[(&'static str, &'static str)],
    ) -> (Vec<TestElement>, TestElement) {
        let first = id * 10;
        let nodes = vec![
            node(first, south, west, &[]),
            node(first + 1, south, east, &[]),
            node(first + 2, north, east, &[]),
            node(first + 3, north, west, &[]),
        ];
        (
            nodes,
            way(id, &[first, first + 1, first + 2, first + 3, first], tags),
        )
    }

    fn test_index(boundaries: Vec<AcceptedBoundary>, point: [f64; 2]) -> BoundaryIndex {
        test_index_over(boundaries, &[point])
    }

    fn test_index_over(boundaries: Vec<AcceptedBoundary>, points: &[[f64; 2]]) -> BoundaryIndex {
        let mut nodes = Vec::new();
        let mut ways = Vec::new();
        let mut relations = Vec::new();
        let mut source_order = boundaries.iter().collect::<Vec<_>>();
        source_order.sort_unstable_by_key(|boundary| boundary.source_object_id);
        for boundary in source_order {
            let id = boundary.source_object_id;
            let bounds = boundary.bounds;
            let (corners, outline) = square_way(id, bounds.min().into(), bounds.max().into(), &[]);
            nodes.extend(corners);
            ways.push(outline);
            relations.push(relation(
                id,
                &[(id, "outer")],
                &[("name", "Fixture"), ("place", "town")],
            ));
        }
        let set = load_fixture(&[nodes, ways, relations], points);
        BoundaryIndex::new(boundaries, set.atoms)
    }
}
