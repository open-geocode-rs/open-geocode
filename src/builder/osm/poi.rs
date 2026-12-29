use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::OnceLock,
};

use geo::MultiPolygon;
use rstar::{
    AABB, RTree,
    primitives::{GeomWithData, Rectangle},
};
use serde::Deserialize;

use crate::geo::Entrance;
use crate::geo::point_geometry;
use crate::{
    builder::places::{Identity, Place, normalized_phone, normalized_website},
    record::{
        AddressComponents, AddressRecord, Brand, Contact, LocationPrecision, ObjectType,
        PoiDetails, PoiRecord, Record, SourceProvenance,
    },
    util::fold::search_key,
};

use super::{
    address::address_components,
    containment,
    emitted::Emitted,
    tags::{OsmTags, add_alt_names, alternate_names, item, name_tags, prominence},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Drawn {
    Point,
    Area,
}

impl Drawn {
    pub(crate) const fn of(object_type: ObjectType) -> Self {
        match object_type {
            ObjectType::Node => Self::Point,
            _ => Self::Area,
        }
    }
}

#[derive(Debug, Deserialize)]
struct Catalog {
    keys: Vec<String>,
    presets: BTreeMap<String, CatalogPreset>,
}

#[derive(Debug, Deserialize)]
struct CatalogPreset {
    tags: BTreeMap<String, String>,
    geometry: Vec<String>,
    #[serde(default = "default_match_score")]
    match_score: f64,
    #[serde(default)]
    needs_wikidata: bool,
    #[serde(default)]
    never: bool,
    #[serde(default)]
    nameless: bool,
}

const fn default_match_score() -> f64 {
    1.0
}

#[derive(Debug)]
struct Preset {
    key: String,
    tags: Vec<(String, String)>,
    point: bool,
    area: bool,
    match_score: f64,
    needs_wikidata: bool,
    never: bool,
    nameless: bool,
}

impl Preset {
    const fn is_counted(&self) -> bool {
        !self.never || self.nameless
    }
}

const ANY: &str = "*";

#[derive(Debug)]
struct Presets {
    all: Vec<Preset>,
    by_tag: HashMap<(String, String), Vec<usize>>,
    keys: HashSet<String>,
    apart: HashSet<String>,
    kinds: HashSet<String>,
    nameless: HashMap<String, HashSet<String>>,
}

fn presets() -> &'static Presets {
    static PRESETS: OnceLock<Presets> = OnceLock::new();
    PRESETS.get_or_init(|| {
        let catalog: Catalog = serde_json::from_str(include_str!("../../../catalog/places.json"))
            .expect("catalog/places.json is a place catalog");
        let mut presets = Presets {
            all: Vec::new(),
            by_tag: HashMap::new(),
            keys: HashSet::new(),
            apart: HashSet::new(),
            kinds: catalog.keys.iter().cloned().collect(),
            nameless: HashMap::new(),
        };
        for (id, preset) in catalog.presets {
            let index = presets.all.len();
            let own = id.split('/').next().unwrap_or_default();
            if let Some(value) = preset.tags.get(own).filter(|_| preset.nameless) {
                presets
                    .nameless
                    .entry(own.to_string())
                    .or_default()
                    .insert(value.clone());
            }
            for (key, value) in &preset.tags {
                presets.keys.insert(key.clone());
                if key != own && !presets.kinds.contains(key) && value != ANY {
                    presets.apart.insert(key.clone());
                }
                presets
                    .by_tag
                    .entry((key.clone(), value.clone()))
                    .or_default()
                    .push(index);
            }
            let has = |drawing: &str| preset.geometry.iter().any(|kind| kind == drawing);
            presets.all.push(Preset {
                key: own.to_string(),
                tags: preset.tags.into_iter().collect(),
                point: has("point") || has("vertex"),
                area: has("area") || has("line"),
                match_score: preset.match_score,
                needs_wikidata: preset.needs_wikidata,
                never: preset.never,
                nameless: preset.nameless,
            });
        }
        presets
    })
}

pub(crate) fn is_place_key(key: &str) -> bool {
    presets().keys.contains(key)
}

pub(crate) fn needs_no_name(key: &str, value: &str) -> bool {
    presets()
        .nameless
        .get(key)
        .is_some_and(|values| values.contains(value.trim()))
}

#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
struct PresetRank {
    stated: usize,
    tags: usize,
    match_score: f64,
    counted: bool,
}

impl PresetRank {
    fn of(preset: &Preset) -> Self {
        Self {
            stated: preset.tags.iter().filter(|(_, value)| value != ANY).count(),
            tags: preset.tags.len(),
            match_score: preset.match_score,
            counted: preset.is_counted(),
        }
    }
}

fn place_preset(tags: &BTreeMap<String, String>, drawn: Drawn) -> Option<&'static Preset> {
    let presets = presets();
    let linked = tags.contains_key("wikidata");
    let mut best: Option<(PresetRank, usize)> = None;
    for (key, value) in tags {
        let candidates = [
            presets.by_tag.get(&(key.clone(), value.clone())),
            presets.by_tag.get(&(key.clone(), ANY.to_string())),
        ];
        for &index in candidates.into_iter().flatten().flatten() {
            let preset = &presets.all[index];
            let drawn_so = match drawn {
                Drawn::Point => preset.point,
                Drawn::Area => preset.area,
            };
            let tagged = preset.tags.iter().all(|(key, wanted)| {
                tags.get(key).is_some_and(|value| match wanted.as_str() {
                    ANY => value != "no",
                    wanted => value == wanted,
                })
            });
            if !drawn_so || !tagged || (preset.needs_wikidata && !linked) {
                continue;
            }
            let rank = PresetRank::of(preset);
            let better = best.is_none_or(|(best_rank, best_index)| {
                rank > best_rank || (rank == best_rank && index < best_index)
            });
            if better {
                best = Some((rank, index));
            }
        }
    }
    let (_, index) = best?;
    let preset = &presets.all[index];
    preset.is_counted().then_some(preset)
}

const PHONE_KEYS: &[&str] = &["phone", "contact:phone"];
const WEBSITE_KEYS: &[&str] = &["website", "contact:website"];
const EMAIL_KEYS: &[&str] = &["email", "contact:email"];
const FAX_KEYS: &[&str] = &["contact:fax", "fax"];

fn category_of(preset: &Preset, tags: &BTreeMap<String, String>) -> Option<String> {
    Some(format!("{}:{}", preset.key, tags.get(&preset.key)?))
}

fn poi_category(tags: &BTreeMap<String, String>, drawn: Drawn) -> Option<String> {
    category_of(place_preset(tags, drawn)?, tags)
}

fn name_and_category(tags: &BTreeMap<String, String>, drawn: Drawn) -> Option<(String, String)> {
    let named = poi_name(tags);
    let open = || {
        tags.get("access").is_none_or(|access| {
            matches!(
                access.as_str(),
                "yes" | "public" | "permissive" | "designated"
            )
        })
    };
    let preset = place_preset(tags, drawn)?;
    let name = named
        .filter(|_| !preset.never)
        .or_else(|| (preset.nameless && open()).then(String::new))?;
    Some((name, category_of(preset, tags)?))
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PoiCandidate {
    pub object_type: ObjectType,
    pub object_id: i64,
    pub lat: f64,
    pub lon: f64,
    pub location_precision: LocationPrecision,
    pub tags: BTreeMap<String, String>,
    pub outline: Option<Vec<u8>>,
    pub nodes: Vec<i64>,
    pub entrances: Vec<Entrance>,
}

pub(crate) fn is_poi(tags: &BTreeMap<String, String>, drawn: Drawn) -> bool {
    name_and_category(tags, drawn).is_some()
}

pub(crate) fn count_left_out(tags: &BTreeMap<String, String>, drawn: Drawn, out: &mut Emitted) {
    if poi_name(tags).is_none() || poi_category(tags, drawn).is_some() {
        return;
    }
    let kinds = &presets().kinds;
    if let Some((key, value)) = tags.iter().find(|(key, _)| kinds.contains(key.as_str())) {
        out.report.leave_out_place(key, value);
    }
}

pub(crate) fn outline(geometry: &MultiPolygon<f64>) -> Option<Vec<u8>> {
    let mut block = Vec::new();
    containment::encode_shape(geometry, &mut block)?;
    Some(block)
}

#[cfg(test)]
pub(crate) fn resolve(places: Vec<Place>) -> Vec<PoiRecord> {
    resolve_group(places)
        .into_iter()
        .map(|place| place.record)
        .collect()
}

pub(super) fn resolve_group(mut places: Vec<Place>) -> Vec<Place> {
    if places.len() < 2 {
        return places;
    }
    let drawn = |place: &PoiRecord| match place.source.object_type {
        ObjectType::Relation => 2,
        ObjectType::Way => 1,
        ObjectType::Node | ObjectType::Row => 0,
    };
    places.sort_by(|left, right| {
        let (left, right) = (&left.record, &right.record);
        right
            .prominence
            .cmp(&left.prominence)
            .then(drawn(right).cmp(&drawn(left)))
            .then(left.source.object_type.cmp(&right.source.object_type))
            .then(left.source.object_id.cmp(&right.source.object_id))
    });
    let mut leaders: Vec<Place> = Vec::new();
    let mut addresses = HashMap::<(String, AddressKey), Vec<usize>>::new();
    let mut nodes = HashMap::<i64, Vec<usize>>::new();
    let mut outlines = RTree::<GeomWithData<Rectangle<[f64; 2]>, usize>>::new();
    let mut points = RTree::<GeomWithData<[f64; 2], usize>>::new();
    for place in places {
        let Some(point) = point_of(&place.record) else {
            leaders.push(place);
            continue;
        };
        let address = place.record.address.as_ref().and_then(address_key);
        let extent = place.identity.outline.as_deref().map(containment::extent);
        let mut near = address
            .as_ref()
            .and_then(|key| addresses.get(&(place.record.category.clone(), key.clone())))
            .into_iter()
            .flatten()
            .chain(
                place
                    .identity
                    .nodes
                    .iter()
                    .filter_map(|node| nodes.get(node))
                    .flatten(),
            )
            .copied()
            .chain(
                outlines
                    .locate_all_at_point(point)
                    .map(|leader| leader.data),
            )
            .chain(extent.into_iter().flat_map(|[west, south, east, north]| {
                points
                    .locate_in_envelope(AABB::from_corners([west, south], [east, north]))
                    .map(|leader| leader.data)
            }))
            .collect::<Vec<_>>();
        near.sort_unstable();
        near.dedup();
        if let Some(at) = near
            .into_iter()
            .find(|&leader| one_place(&leaders[leader], &place, point))
        {
            let leader = &mut leaders[at];
            let unaddressed = leader.record.address.is_none();
            if !unaddressed && matching_postcode(leader).is_none() {
                leader.identity.inherited_postcode = matching_postcode(&place);
            }
            for (own, theirs) in [
                (&mut leader.identity.websites, place.identity.websites),
                (&mut leader.identity.phones, place.identity.phones),
                (&mut leader.identity.refs, place.identity.refs),
            ] {
                if own.is_empty() {
                    *own = theirs;
                }
            }
            merge(&mut leader.record, place.record);
            if unaddressed && let Some(key) = leader.record.address.as_ref().and_then(address_key) {
                addresses
                    .entry((leader.record.category.clone(), key))
                    .or_default()
                    .push(at);
            }
        } else {
            let index = leaders.len();
            if let Some(key) = address {
                addresses
                    .entry((place.record.category.clone(), key))
                    .or_default()
                    .push(index);
            }
            for &node in &place.identity.nodes {
                nodes.entry(node).or_default().push(index);
            }
            if let Some([west, south, east, north]) = extent {
                outlines.insert(GeomWithData::new(
                    Rectangle::from_corners([west, south], [east, north]),
                    index,
                ));
            }
            points.insert(GeomWithData::new(point, index));
            leaders.push(place);
        }
    }
    leaders
}

fn one_place(leader: &Place, member: &Place, point: [f64; 2]) -> bool {
    if conflict(leader, member) {
        return false;
    }
    let (own, theirs) = (&leader.record, &member.record);
    let kind = own.category == theirs.category;
    let item = own.wikidata.is_some() && own.wikidata == theirs.wikidata;
    let covers = |outline: &Option<Vec<u8>>, [lon, lat]: [f64; 2]| {
        outline
            .as_deref()
            .is_some_and(|block| containment::covers(block, lon, lat))
    };
    let within = || {
        covers(&leader.identity.outline, point)
            || point_of(own).is_some_and(|at| covers(&member.identity.outline, at))
    };
    let addressed = || {
        let key = own.address.as_ref().and_then(address_key);
        key.is_some() && key == theirs.address.as_ref().and_then(address_key)
    };
    let touch = || {
        member
            .identity
            .nodes
            .iter()
            .any(|node| leader.identity.nodes.binary_search(node).is_ok())
    };
    ((kind || item) && within()) || (kind && (addressed() || touch()))
}

pub(super) const OVERTURE_MATCH_RADIUS_M: f64 = 75.0;

pub(in crate::builder) fn same_imported_place(
    leader: &Place,
    member: &Place,
    [lon, lat]: [f64; 2],
) -> bool {
    let (own, theirs) = (&leader.record, &member.record);
    if own.source.gers().is_some() && own.source.gers() == theirs.source.gers() {
        return true;
    }
    if own.category != theirs.category || conflicting_identifiers(leader, member) {
        return false;
    }
    let Some(distance) = point_of(own)
        .map(|[own_lon, own_lat]| crate::util::geo::haversine_m(own_lon, own_lat, lon, lat))
        .filter(|distance| *distance <= OVERTURE_MATCH_RADIUS_M)
    else {
        return false;
    };
    let folded = crate::util::fold::search_key;
    let shared_brand = own
        .brand
        .as_ref()
        .zip(theirs.brand.as_ref())
        .is_some_and(|(a, b)| match (a.wikidata, b.wikidata) {
            (Some(a), Some(b)) => a == b,
            _ => folded(&a.name).is_some_and(|brand| folded(&b.name).as_ref() == Some(&brand)),
        });
    let different_branch = own
        .address
        .as_ref()
        .zip(theirs.address.as_ref())
        .is_some_and(|(a, b)| {
            !a.number.eq_ignore_ascii_case(&b.number)
                || a.unit
                    .as_deref()
                    .zip(b.unit.as_deref())
                    .is_some_and(|(a, b)| !a.eq_ignore_ascii_case(b))
        });
    if different_branch {
        return false;
    }
    let same_name = folded(&own.name).is_some_and(|name| {
        std::iter::once(&theirs.name)
            .chain(&theirs.alt_names)
            .any(|other| folded(other).as_ref() == Some(&name))
    }) || folded(&theirs.name).is_some_and(|name| {
        own.alt_names
            .iter()
            .any(|other| folded(other).as_ref() == Some(&name))
    });
    if same_name && shared_brand && distance <= 15.0 {
        return true;
    }
    let address_match = own
        .address
        .as_ref()
        .zip(theirs.address.as_ref())
        .and_then(|(a, b)| branch_addresses_agree(a, b));
    if address_match == Some(false) {
        return false;
    }
    if same_name
        && leader
            .identity
            .outline
            .as_deref()
            .is_some_and(|outline| containment::covers(outline, lon, lat))
    {
        return true;
    }
    let same_phone = leader
        .identity
        .phones
        .iter()
        .any(|phone| phone.len() >= 7 && member.identity.phones.contains(phone));
    let shared_address = address_match == Some(true);
    ((same_phone || shared_address) && (same_name || shared_brand))
        || (same_phone && shared_address)
}

fn conflict(leader: &Place, member: &Place) -> bool {
    conflicting_addresses(&leader.record, &member.record) || conflicting_identifiers(leader, member)
}

fn conflicting_addresses(own: &PoiRecord, theirs: &PoiRecord) -> bool {
    own.address
        .as_ref()
        .zip(theirs.address.as_ref())
        .is_some_and(|(own, theirs)| !same_address(own, theirs))
}

fn conflicting_identifiers(leader: &Place, member: &Place) -> bool {
    let (own, theirs) = (&leader.record, &member.record);
    let items = own.wikidata.zip(theirs.wikidata);
    let disjoint = |own: &[String], theirs: &[String]| {
        !own.is_empty() && !theirs.is_empty() && !own.iter().any(|value| theirs.contains(value))
    };
    items.is_some_and(|(own, theirs)| own != theirs)
        || matching_postcode(leader)
            .zip(matching_postcode(member))
            .is_some_and(|(own, theirs)| own != theirs)
        || disjoint(&leader.identity.websites, &member.identity.websites)
        || disjoint(&leader.identity.phones, &member.identity.phones)
        || disjoint(&leader.identity.refs, &member.identity.refs)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct AddressKey {
    number: String,
    street: Option<String>,
    place: Option<String>,
    unit: Option<String>,
    areas: Vec<String>,
}

fn address_key(address: &AddressComponents) -> Option<AddressKey> {
    let key = |value: &Option<String>| value.as_deref().and_then(search_key);
    let (street, place) = (key(&address.street), key(&address.place));
    let areas = match (&street, &place) {
        (None, None) => address
            .areas
            .iter()
            .filter_map(|area| search_key(area))
            .collect(),
        _ => Vec::new(),
    };
    if street.is_none() && place.is_none() && areas.is_empty() {
        return None;
    }
    Some(AddressKey {
        number: search_key(&address.number)?.replace(' ', ""),
        street,
        place,
        unit: key(&address.unit),
        areas,
    })
}

fn same_address(own: &AddressComponents, theirs: &AddressComponents) -> bool {
    address_key(own) == address_key(theirs) && localities_agree(own, theirs)
}

fn branch_addresses_agree(own: &AddressComponents, theirs: &AddressComponents) -> Option<bool> {
    let (mut a, mut b) = (address_key(own)?, address_key(theirs)?);
    if a.unit.is_none() || b.unit.is_none() {
        a.unit = None;
        b.unit = None;
    }
    Some(a == b && localities_agree(own, theirs))
}

fn locality_key(value: &str) -> Option<String> {
    search_key(value).map(|value| value.replace(' ', ""))
}

fn localities_agree(own: &AddressComponents, theirs: &AddressComponents) -> bool {
    own.locality
        .as_deref()
        .and_then(locality_key)
        .zip(theirs.locality.as_deref().and_then(locality_key))
        .is_none_or(|(a, b)| a == b)
}

fn matching_postcode(place: &Place) -> Option<String> {
    place
        .record
        .address
        .as_ref()
        .and_then(|address| address.postcode.as_deref())
        .and_then(locality_key)
        .or_else(|| place.identity.inherited_postcode.clone())
}

pub(super) fn point_of(place: &PoiRecord) -> Option<[f64; 2]> {
    crate::util::geo::point_lon_lat(&place.geometry)
}

fn merge(leader: &mut PoiRecord, member: PoiRecord) {
    if member.source.object_type != ObjectType::Row {
        leader
            .aliases
            .push((member.source.object_type, member.source.object_id));
    }
    leader.aliases.extend(member.aliases);
    if leader.address.is_none() {
        leader.address = member.address;
    }
    if leader.wikidata.is_none() {
        leader.wikidata = member.wikidata;
    }
    if leader.brand.is_none() {
        leader.brand = member.brand;
    }
    let unboxed = |details: Option<Box<PoiDetails>>| details.map(|details| *details);
    let (own, theirs) = (
        unboxed(leader.details.take()).unwrap_or_default(),
        unboxed(member.details).unwrap_or_default(),
    );
    let (ours, other) = (
        own.contact.unwrap_or_default(),
        theirs.contact.unwrap_or_default(),
    );
    leader.details = PoiDetails {
        contact: Contact::with_fax(
            ours.phone.or(other.phone),
            ours.website.or(other.website),
            ours.email.or(other.email),
            ours.fax.or(other.fax),
        ),
        opening_hours: own.opening_hours.or(theirs.opening_hours),
        extent: own.extent.or(theirs.extent),
        access: if own.access.is_empty() {
            theirs.access
        } else {
            own.access
        },
        tags: with_unstated(own.tags, theirs.tags),
    }
    .kept();
    leader.prominence = leader.prominence.max(member.prominence);
    add_alt_names(
        &leader.name,
        &mut leader.alt_names,
        std::iter::once(member.name).chain(member.alt_names),
    );
}

fn first_stated(
    tags: &BTreeMap<String, String>,
    keys: &[&str],
    states: impl Fn(&str) -> bool,
) -> Option<String> {
    keys.iter()
        .filter_map(|key| tags.get(*key))
        .flat_map(|value| value.split(';'))
        .map(str::trim)
        .find(|value| states(value))
        .map(str::to_string)
}

fn contact(tags: &BTreeMap<String, String>) -> Option<Contact> {
    Contact::with_fax(
        first_stated(tags, PHONE_KEYS, could_be_phone_number),
        first_stated(tags, WEBSITE_KEYS, could_be_website),
        first_stated(tags, EMAIL_KEYS, could_be_email),
        first_stated(tags, FAX_KEYS, could_be_phone_number),
    )
}

fn could_be_phone_number(value: &str) -> bool {
    value.chars().any(char::is_numeric)
}

fn could_be_website(value: &str) -> bool {
    !has_whitespace(value)
        && value
            .split_once('.')
            .is_some_and(|(host, rest)| !host.is_empty() && !rest.is_empty())
}

fn could_be_email(value: &str) -> bool {
    !has_whitespace(value)
        && value
            .split_once('@')
            .is_some_and(|(name, host)| !name.is_empty() && !host.is_empty())
}

fn has_whitespace(value: &str) -> bool {
    value.chars().any(char::is_whitespace)
}

fn brand(tags: &BTreeMap<String, String>) -> Option<Brand> {
    Some(Brand {
        name: tags.cleaned("brand")?,
        wikidata: item(tags, "brand:wikidata"),
    })
}

pub(crate) fn poi_tags(
    tags: &BTreeMap<String, String>,
    address_tags: Option<&BTreeMap<String, String>>,
) -> BTreeMap<String, String> {
    tags.iter()
        .filter(|(key, _)| {
            matches!(
                key.as_str(),
                "access"
                    | "brand"
                    | "brand:wikidata"
                    | "opening_hours"
                    | "ref"
                    | "wikidata"
                    | "wikipedia"
            ) || [PHONE_KEYS, WEBSITE_KEYS, EMAIL_KEYS, FAX_KEYS]
                .iter()
                .any(|keys| keys.contains(&key.as_str()))
                || is_place_key(key)
                || crate::categories::states_by(key)
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .chain(name_tags(tags))
        .chain(
            address_tags
                .into_iter()
                .flatten()
                .map(|(key, value)| (key.clone(), value.clone())),
        )
        .collect()
}

fn with_unstated(mut own: Vec<String>, theirs: Vec<String>) -> Vec<String> {
    let key = |tag: &str| tag.split('=').next().map(str::to_string);
    let stated = own
        .iter()
        .filter_map(|tag| key(tag))
        .collect::<BTreeSet<_>>();
    own.extend(
        theirs
            .into_iter()
            .filter(|tag| key(tag).is_some_and(|key| !stated.contains(&key))),
    );
    own
}

fn kind_tags(tags: &BTreeMap<String, String>, category: &str) -> Vec<String> {
    let presets = presets();
    let mut kinds = Vec::<String>::new();
    for (key, values) in tags {
        for value in values.split(';') {
            let value = value.trim().to_lowercase();
            let tag = format!("{key}={value}");
            let stated = presets.by_tag.contains_key(&(key.clone(), value.clone()))
                || crate::categories::states(&tag);
            let named = presets.apart.contains(key) && !matches!(value.as_str(), "yes" | "no");
            if !value.is_empty()
                && (stated || named)
                && category.split_once(':') != Some((key, &value))
                && !kinds.contains(&tag)
            {
                kinds.push(tag);
            }
        }
    }
    kinds
}

pub(crate) fn emit_poi(candidate: &PoiCandidate, out: &mut Emitted) {
    let tags = &candidate.tags;
    let drawn = Drawn::of(candidate.object_type);
    let Some((name, category)) = name_and_category(tags, drawn) else {
        return;
    };
    let kind_tags = kind_tags(tags, &category);
    let address = address_components(tags).ok();
    let source = SourceProvenance::osm(candidate.object_type, candidate.object_id);
    let geometry = point_geometry(candidate.lon, candidate.lat);
    if let Some(address) = &address {
        let record = AddressRecord {
            building: super::address::building_of(tags),
            disputed: false,
            street_postcodes: Vec::new(),
            address: address.clone(),
            geometry: geometry.clone(),
            location_precision: candidate.location_precision,
            source: source.clone(),
            access: candidate.entrances.clone(),
        };
        out.report.accept_address_with_tags(&record, Some(tags));
        out.records.push(Record::Address(record));
    }
    let nameless = name.is_empty();
    let record = PoiRecord {
        alt_names: if nameless {
            Vec::new()
        } else {
            alternate_names(tags, &name)
        },
        name,
        category,
        address,
        geometry,
        location_precision: candidate.location_precision,
        source,
        prominence: prominence(tags),
        wikidata: item(tags, "wikidata"),
        brand: brand(tags),
        details: PoiDetails {
            contact: contact(tags),
            opening_hours: tags
                .get("opening_hours")
                .map(|hours| hours.trim())
                .filter(|hours| !hours.is_empty())
                .map(str::to_string),
            extent: candidate
                .outline
                .as_deref()
                .and_then(containment::narrowest_extent),
            access: candidate.entrances.clone(),
            tags: kind_tags,
        }
        .kept(),
        gers_aliases: Vec::new(),
        aliases: Vec::new(),
    };
    out.report.accept_poi(&record);
    if nameless {
        out.records.push(Record::Poi(record));
        return;
    }
    out.places.push(Place {
        record,
        identity: Identity {
            outline: candidate.outline.clone(),
            nodes: {
                let mut nodes = candidate.nodes.clone();
                nodes.sort_unstable();
                nodes.dedup();
                nodes
            },
            websites: values(tags, WEBSITE_KEYS, normalized_website),
            phones: values(tags, PHONE_KEYS, normalized_phone),
            refs: values(tags, &["ref"], search_key),
            inherited_postcode: None,
        },
    });
}

fn values(
    tags: &BTreeMap<String, String>,
    keys: &[&str],
    spelled: impl Fn(&str) -> Option<String>,
) -> Vec<String> {
    let mut values = keys
        .iter()
        .filter_map(|key| tags.get(*key))
        .flat_map(|value| value.split(';'))
        .filter_map(|value| spelled(value.trim()))
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>();
    values.sort_unstable();
    values.dedup();
    values
}

fn poi_name(tags: &BTreeMap<String, String>) -> Option<String> {
    ["name", "brand"].into_iter().find_map(|key| {
        tags.cleaned(key)
            .filter(|name| name.chars().any(char::is_alphabetic))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builder::osm::{scan::may_matter, test_pbf::tag_map};

    fn emit(pairs: &[(&str, &str)]) -> Emitted {
        let mut out = Emitted::default();
        emit_poi(
            &PoiCandidate {
                entrances: Vec::new(),
                object_type: ObjectType::Node,
                object_id: 7,
                lat: 43.65,
                lon: -79.38,
                location_precision: LocationPrecision::Point,
                tags: poi_tags(&tag_map(pairs), None),
                outline: None,
                nodes: vec![7],
            },
            &mut out,
        );
        out
    }

    const LAT: f64 = 53.2;

    fn east(m: f64) -> f64 {
        6.56 + m / 66_660.0
    }

    fn place(id: i64, category: &str, lon: f64) -> Place {
        Place {
            record: PoiRecord {
                alt_names: Vec::new(),
                name: "De Pindol".to_string(),
                category: category.to_string(),
                address: None,
                geometry: point_geometry(lon, LAT),
                location_precision: LocationPrecision::Point,
                source: SourceProvenance::osm(ObjectType::Node, id),
                prominence: Default::default(),
                wikidata: None,
                brand: None,
                details: None,
                gers_aliases: Vec::new(),
                aliases: Vec::new(),
            },
            identity: Identity {
                nodes: vec![id],
                ..Identity::default()
            },
        }
    }

    fn outlined(mut place: Place, half: f64) -> Place {
        let [lon, lat] = point_of(&place.record).expect("a point");
        let (dx, dy) = (half / 66_660.0, half / crate::util::geo::METRES_PER_DEGREE);
        let ring = vec![
            (lon - dx, lat - dy),
            (lon + dx, lat - dy),
            (lon + dx, lat + dy),
            (lon - dx, lat + dy),
            (lon - dx, lat - dy),
        ];
        let id = place.record.source.object_id;
        place.record.source = SourceProvenance::osm(ObjectType::Way, id);
        place.record.location_precision = LocationPrecision::Centroid;
        place.identity.outline = outline(&MultiPolygon::new(vec![geo::Polygon::new(
            ring.into(),
            Vec::new(),
        )]));
        place.identity.nodes = (0..4).map(|node| id * 10 + node).collect();
        place
    }

    fn at(mut place: Place, number: &str, street: &str) -> Place {
        place.record.address = Some(AddressComponents {
            block_number_len: None,
            number: number.to_string(),
            street: Some(street.to_string()),
            place: None,
            unit: None,
            locality: None,
            areas: Vec::new(),
            region: None,
            postcode: None,
            country: None,
        });
        place
    }

    fn postcode(mut place: Place, postcode: &str) -> Place {
        if let Some(address) = &mut place.record.address {
            address.postcode = Some(postcode.to_string());
        }
        place
    }

    fn item(mut place: Place, item: u32) -> Place {
        place.record.wikidata = Some(item);
        place
    }

    fn ids(resolved: Vec<PoiRecord>) -> Vec<(i64, Vec<(ObjectType, i64)>)> {
        let mut ids = resolved
            .into_iter()
            .map(|place| (place.source.object_id, place.aliases))
            .collect::<Vec<_>>();
        ids.sort();
        ids
    }

    #[track_caller]
    fn assert_apart(places: Vec<Place>) {
        let mut apart = places
            .iter()
            .map(|place| (place.record.source.object_id, Vec::new()))
            .collect::<Vec<_>>();
        apart.sort();
        assert_eq!(ids(resolve(places)), apart);
    }

    #[test]
    fn near_copies_of_one_name_with_nothing_shared_stay_apart() {
        let chalets = vec![
            at(place(1, "tourism:chalet", east(0.0)), "9B", "Hoofdweg"),
            at(place(2, "tourism:chalet", east(25.0)), "9D", "Hoofdweg"),
        ];
        assert_apart(chalets);
        let stops = vec![
            place(1, "highway:bus_stop", east(0.0)),
            place(2, "highway:bus_stop", east(5.0)),
        ];
        assert_apart(stops);
    }

    #[test]
    fn one_kind_at_one_address_is_one_place_however_far_apart() {
        let atm = |id: i64, lon: f64| at(place(id, "amenity:atm", lon), "26", "Vismarkt");
        assert_eq!(
            ids(resolve(vec![atm(1, east(0.0)), atm(2, east(1_000.0))])),
            [(1, vec![(ObjectType::Node, 2)])]
        );
        assert_eq!(
            ids(resolve(vec![
                atm(1, east(0.0)),
                at(place(2, "amenity:atm", east(3.0)), "26 ", "VISMARKT"),
            ])),
            [(1, vec![(ObjectType::Node, 2)])]
        );
        assert_eq!(
            ids(resolve(vec![
                postcode(atm(1, east(0.0)), "9711 KT"),
                atm(2, east(3.0)),
            ])),
            [(1, vec![(ObjectType::Node, 2)])]
        );
        let towns = vec![
            postcode(atm(1, east(0.0)), "9711 KT"),
            postcode(atm(2, east(3.0)), "9401 AA"),
        ];
        assert_apart(towns);
        let kinds = vec![
            atm(1, east(0.0)),
            at(place(2, "amenity:bank", east(3.0)), "26", "Vismarkt"),
        ];
        assert_apart(kinds);
        let numbers = vec![
            atm(1, east(0.0)),
            at(place(2, "amenity:atm", east(3.0)), "28", "Vismarkt"),
        ];
        assert_apart(numbers);
    }

    #[test]
    fn an_organisations_item_on_each_of_its_offices_keeps_them_apart() {
        let offices = vec![
            item(
                at(place(1, "office:government", east(0.0)), "1", "Guyotplein"),
                7,
            ),
            item(
                at(
                    place(2, "office:government", east(400.0)),
                    "4",
                    "Zuiderpark",
                ),
                7,
            ),
            item(place(3, "office:government", east(900.0)), 7),
        ];
        assert_apart(offices);
    }

    #[test]
    fn a_point_inside_an_outline_of_its_name_is_that_place() {
        let synagogue = |id| place(id, "amenity:place_of_worship", east(0.0));
        let building = outlined(synagogue(10), 20.0);
        assert_eq!(
            ids(resolve(vec![synagogue(1), building.clone()])),
            [(10, vec![(ObjectType::Node, 1)])]
        );
        let mut known = item(synagogue(1), 5);
        known.record.prominence.linked = true;
        assert_eq!(
            ids(resolve(vec![known, building.clone()])),
            [(1, vec![(ObjectType::Way, 10)])]
        );
        assert_apart(vec![
            place(1, "amenity:place_of_worship", east(25.0)),
            building,
        ]);
        let restaurant = vec![
            place(1, "amenity:restaurant", east(5.0)),
            outlined(place(10, "tourism:hotel", east(0.0)), 20.0),
        ];
        assert_apart(restaurant);
        assert_eq!(
            ids(resolve(vec![
                item(place(1, "amenity:university", east(5.0)), 7),
                item(
                    outlined(place(10, "building:university", east(0.0)), 20.0),
                    7
                ),
            ])),
            [(10, vec![(ObjectType::Node, 1)])]
        );
        let tokyo = |mut place: Place, lon: f64| {
            place.record.geometry = point_geometry(lon, 35.68);
            place
        };
        assert_eq!(
            ids(resolve(vec![
                outlined(tokyo(synagogue(10), 139.7), 20.0),
                tokyo(synagogue(1), 139.700_2),
            ])),
            [(10, vec![(ObjectType::Node, 1)])]
        );
    }

    #[test]
    fn pieces_of_one_line_that_meet_are_one_place() {
        let piece = |id: i64, lon: f64, nodes: Vec<i64>| {
            let mut piece = place(id, "waterway:canal", lon);
            piece.record.source = SourceProvenance::osm(ObjectType::Way, id);
            piece.identity.nodes = nodes;
            piece
        };
        assert_eq!(
            ids(resolve(vec![
                piece(1, east(0.0), vec![100, 101, 102]),
                piece(2, east(800.0), vec![102, 103]),
            ])),
            [(1, vec![(ObjectType::Way, 2)])]
        );
        let apart_pieces = vec![
            piece(1, east(0.0), vec![100, 101]),
            piece(2, east(800.0), vec![102, 103]),
        ];
        assert_apart(apart_pieces);
    }

    #[test]
    fn copies_stating_different_websites_or_refs_stay_apart() {
        let station = |id: i64, website: &str| {
            let mut station = at(place(id, "amenity:fuel", east(id as f64)), "2", "Peizerweg");
            station.identity.websites = vec![website.to_string()];
            station
        };
        let stations = vec![station(1, "shell.nl/a"), station(2, "shell.nl/b")];
        assert_apart(stations);
        assert_eq!(
            ids(resolve(vec![
                station(1, "shell.nl/a"),
                station(2, "shell.nl/a")
            ])),
            [(1, vec![(ObjectType::Node, 2)])]
        );
        let reffed = |id: i64, reference: &str| {
            let mut copy = place(id, "amenity:fuel", east(0.0));
            copy.identity.refs = vec![reference.to_string()];
            copy
        };
        let building = outlined(reffed(10, "7"), 20.0);
        let refs = vec![reffed(1, "8"), building];
        assert_apart(refs);
        let items = vec![
            item(place(1, "amenity:fuel", east(0.0)), 1),
            item(outlined(place(10, "amenity:fuel", east(0.0)), 20.0), 2),
        ];
        assert_apart(items);
    }

    #[test]
    fn an_address_a_leader_takes_from_a_copy_is_its_own() {
        let cafe = |id, lon| place(id, "amenity:cafe", lon);
        assert_eq!(
            ids(resolve(vec![
                outlined(cafe(10, east(0.0)), 20.0),
                at(cafe(1, east(0.0)), "82", "Dorpstraat"),
                at(cafe(2, east(1_000.0)), "82", "Dorpstraat"),
            ])),
            [(10, vec![(ObjectType::Node, 1), (ObjectType::Node, 2)])]
        );
    }

    #[test]
    fn a_place_resolves_alone_and_without_a_point_stays() {
        assert_eq!(ids(resolve(Vec::new())), []);
        let mut lost = place(1, "amenity:cafe", east(0.0));
        lost.record.geometry = geojson::Geometry::new(geojson::GeometryValue::LineString {
            coordinates: Vec::new(),
        });
        assert_eq!(
            ids(resolve(vec![
                lost,
                at(place(2, "amenity:cafe", east(0.0)), "1", "A")
            ])),
            [(1, Vec::new()), (2, Vec::new())]
        );
    }

    #[test]
    fn categorizes_by_the_preset_its_tags_match_best() {
        let point = |pairs: &[(&str, &str)]| poi_category(&tag_map(pairs), Drawn::Point);
        let area = |pairs: &[(&str, &str)]| poi_category(&tag_map(pairs), Drawn::Area);
        assert_eq!(
            area(&[("building", "school"), ("amenity", "school")]).as_deref(),
            Some("amenity:school")
        );
        assert_eq!(
            point(&[("man_made", "lighthouse")]).as_deref(),
            Some("man_made:lighthouse")
        );
        assert_eq!(
            point(&[("highway", "bus_stop")]).as_deref(),
            Some("highway:bus_stop")
        );
        assert_eq!(
            point(&[("natural", "peak")]).as_deref(),
            Some("natural:peak")
        );
        assert_eq!(point(&[("natural", "water"), ("water", "lake")]), None);
        assert_eq!(
            area(&[("natural", "water"), ("water", "lake")]).as_deref(),
            Some("natural:water")
        );
    }

    #[test]
    fn whatever_is_a_place_is_read_whichever_tags_say_so() {
        for preset in &presets().all {
            let tags = preset
                .tags
                .iter()
                .map(|(key, value)| (key.clone(), value.replace(ANY, "other")))
                .collect::<BTreeMap<_, _>>();
            for named in ["", "name", "brand", "name:en", "operator"] {
                for wikidata in ["", "Q1"] {
                    let mut tags = tags.clone();
                    tags.extend(
                        [(named, "Example"), ("wikidata", wikidata)]
                            .into_iter()
                            .filter(|(key, value)| !key.is_empty() && !value.is_empty())
                            .map(|(key, value)| (key.to_string(), value.to_string())),
                    );
                    let read = may_matter(
                        tags.iter()
                            .map(|(key, value)| (key.as_str(), value.as_str())),
                    );
                    for drawn in [Drawn::Point, Drawn::Area] {
                        assert!(read || !is_poi(&tags, drawn), "{drawn:?} {tags:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn only_what_people_go_to_whichever_it_is_needs_no_name() {
        for preset in &presets().all {
            let drawn = if preset.point {
                Drawn::Point
            } else {
                Drawn::Area
            };
            let mut tags = preset
                .tags
                .iter()
                .map(|(key, value)| (key.clone(), value.replace(ANY, "other")))
                .collect::<BTreeMap<_, _>>();
            if preset.needs_wikidata {
                tags.insert("wikidata".to_string(), "Q1".to_string());
            }
            let kept = place_preset(&tags, drawn);
            assert!(kept.is_some() || !preset.is_counted(), "{tags:?}");
            let Some(kept) = kept.filter(|kept| category_of(kept, &tags).is_some()) else {
                continue;
            };
            let said = |tags: &BTreeMap<String, String>| {
                name_and_category(tags, drawn).map(|(name, _)| name)
            };
            assert_eq!(
                said(&tags),
                kept.nameless.then(String::new),
                "without a name: {tags:?}"
            );
            for (access, open) in [
                ("yes", true),
                ("permissive", true),
                ("private", false),
                ("no", false),
                ("customers", false),
            ] {
                let mut tags = tags.clone();
                tags.insert("access".to_string(), access.to_string());
                assert_eq!(said(&tags).is_some(), kept.nameless && open, "{tags:?}");
            }
            tags.insert("name".to_string(), "Example".to_string());
            let own = if kept.never { "" } else { "Example" };
            assert_eq!(said(&tags).as_deref(), Some(own), "with a name: {tags:?}");
        }
    }

    #[test]
    fn a_place_without_a_name_is_a_record_that_joins_no_other() {
        let out = emit(&[("amenity", "toilets"), ("name", "WC 3"), ("access", "yes")]);
        let [Record::Poi(toilet)] = out.records.as_slice() else {
            panic!("a toilet, got {:?}", out.records);
        };
        assert!(out.places.is_empty());
        assert_eq!(
            (toilet.name.as_str(), toilet.category.as_str()),
            ("", "amenity:toilets")
        );
        assert!(toilet.alt_names.is_empty());
    }

    #[test]
    fn excludes_noise_unnamed_and_unlisted_objects() {
        let drawn_named = |pairs: &[(&str, &str)], drawn| {
            let mut tags = tag_map(pairs);
            tags.insert("name".to_string(), "Example".to_string());
            is_poi(&tags, drawn)
        };
        let named = |pairs: &[(&str, &str)]| drawn_named(pairs, Drawn::Point);
        assert!(named(&[("amenity", "cafe")]));
        assert!(!named(&[("amenity", "bench")]));
        assert!(!named(&[("amenity", "waste_basket")]));
        assert!(!named(&[("amenity", "clock")]));
        assert!(!named(&[("shop", "vacant")]));
        assert!(!named(&[("aeroway", "runway")]));
        assert!(!named(&[("railway", "level_crossing")]));
        assert!(named(&[("railway", "station")]));
        assert!(named(&[("railway", "halt")]));
        assert!(!named(&[
            ("tourism", "information"),
            ("information", "board")
        ]));
        assert!(named(&[
            ("tourism", "information"),
            ("information", "office")
        ]));
        assert!(!named(&[("highway", "residential")]));
        assert!(!named(&[("landuse", "residential")]));
        assert!(named(&[("amenity", "bench"), ("shop", "bakery")]));
        assert!(!drawn_named(&[("building", "yes")], Drawn::Area));
        assert!(drawn_named(
            &[("building", "yes"), ("wikidata", "Q1")],
            Drawn::Area
        ));

        assert!(
            !is_poi(&tag_map(&[("amenity", "cafe")]), Drawn::Point),
            "unnamed"
        );
        assert!(!is_poi(
            &tag_map(&[("amenity", "cafe"), ("name", "  ")]),
            Drawn::Point
        ));
        assert!(!is_poi(
            &tag_map(&[("amenity", "cafe"), ("name", "12")]),
            Drawn::Point
        ));
    }

    #[test]
    fn keeps_only_poi_and_valid_address_tags() {
        let source = tag_map(&[
            ("name", "Tim Hortons"),
            ("amenity", "cafe"),
            ("cuisine", "coffee_shop"),
            ("addr:housenumber", "123"),
        ]);
        let address = tag_map(&[
            ("addr:housenumber", "123"),
            ("addr:street", "King Street West"),
        ]);
        assert_eq!(
            poi_tags(&source, None),
            tag_map(&[
                ("name", "Tim Hortons"),
                ("amenity", "cafe"),
                ("cuisine", "coffee_shop")
            ])
        );
        assert_eq!(poi_tags(&source, Some(&address)).len(), 5);
    }

    #[test]
    fn emits_its_address_as_an_address_and_itself_as_a_poi() {
        let mut out = Emitted::default();
        let source = tag_map(&[("name", " Tim  Hortons "), ("amenity", "cafe")]);
        let address = tag_map(&[
            ("addr:housenumber", "123"),
            ("addr:street", "King Street West"),
            ("addr:postcode", "M5V 1A1"),
        ]);
        emit_poi(
            &PoiCandidate {
                entrances: Vec::new(),
                object_type: ObjectType::Way,
                object_id: 9,
                lat: 43.65,
                lon: -79.38,
                location_precision: LocationPrecision::Centroid,
                tags: poi_tags(&source, Some(&address)),
                outline: None,
                nodes: vec![90, 91],
            },
            &mut out,
        );
        let ([Record::Address(address)], [Place { record, identity }]) =
            (out.records.as_slice(), out.places.as_slice())
        else {
            panic!(
                "an address and a POI, got {:?} {:?}",
                out.records, out.places
            );
        };
        assert_eq!(address.id(), "osm:way:9");
        assert_eq!(address.address.number, "123");
        assert_eq!(address.location_precision, LocationPrecision::Centroid);
        assert_eq!(record.id(), "osm:way:9");
        assert_eq!(record.name, "Tim Hortons");
        assert_eq!(record.category, "amenity:cafe");
        assert_eq!(record.label(), "Tim Hortons, 123 King Street West, M5V 1A1");
        assert_eq!(out.report.accepted.by_layer.get("poi"), Some(&1));
        assert_eq!(out.report.accepted.by_layer.get("address"), Some(&1));
        assert_eq!(out.report.accepted.pois_with_address, 1);
        assert_eq!(
            identity,
            &Identity {
                nodes: vec![90, 91],
                ..Identity::default()
            }
        );

        let plain = emit(&[("name", "Riverdale Farm"), ("tourism", "attraction")]);
        let [Place { record, .. }] = plain.places.as_slice() else {
            panic!("one POI record");
        };
        assert_eq!(record.address, None);
        assert_eq!(record.prominence, crate::record::Prominence::default());
    }

    #[test]
    fn keeps_what_tells_a_place_from_another_of_its_name() {
        let out = emit(&[
            ("name", "Shell"),
            ("amenity", "fuel"),
            (
                "website",
                "https://www.Shell.nl/stations/;http://shell.nl/stations",
            ),
            ("contact:website", "shell.nl/peize"),
            ("phone", "+31 50 123 4567"),
            ("contact:phone", "050-1234567"),
            ("ref", " A12 "),
        ]);
        let [Place { identity, .. }] = out.places.as_slice() else {
            panic!("one POI record");
        };
        assert_eq!(
            identity,
            &Identity {
                outline: None,
                nodes: vec![7],
                websites: vec!["shell.nl/peize".into(), "shell.nl/stations".into()],
                phones: vec!["501234567".into()],
                refs: vec!["a12".into()],
                inherited_postcode: None,
            }
        );
        let plain = emit(&[("name", "Shell"), ("amenity", "fuel"), ("phone", "n/a")]);
        assert_eq!(plain.places[0].identity.phones, Vec::<String>::new());
    }

    fn details(pairs: &[(&str, &str)]) -> Option<PoiDetails> {
        let mut pairs = pairs.to_vec();
        pairs.extend([("name", "Shell"), ("amenity", "fuel")]);
        let out = emit(&pairs);
        let [Place { record, .. }] = out.places.as_slice() else {
            panic!("one POI record");
        };
        record.details.as_deref().cloned()
    }

    fn reached(phone: Option<&str>, website: Option<&str>, email: Option<&str>) -> PoiDetails {
        PoiDetails {
            contact: Some(Contact {
                fax: None,
                phone: phone.map(str::to_string),
                website: website.map(str::to_string),
                email: email.map(str::to_string),
            }),
            ..PoiDetails::default()
        }
    }

    #[test]
    fn a_place_mapped_as_any_preset_is_built_as_that_kind() {
        let kinds = crate::categories::every_kind().collect::<Vec<_>>();
        let mut built = 0;
        for preset in presets().all.iter().filter(|preset| !preset.never) {
            let tags = preset
                .tags
                .iter()
                .map(|(key, value)| (key.as_str(), if value == ANY { "yes" } else { value }))
                .chain([("name", "Somewhere"), ("wikidata", "Q1")])
                .collect::<Vec<_>>();
            for drawn in [Drawn::Point, Drawn::Area] {
                let mapped = poi_tags(&tag_map(&tags), None);
                let Some(category) = poi_category(&mapped, drawn) else {
                    continue;
                };
                let stated = kind_tags(&mapped, &category);
                let named = kinds
                    .iter()
                    .filter(|kind| {
                        kind.terms().all(|term| match term.split_once('=') {
                            Some((key, value)) => preset
                                .tags
                                .iter()
                                .any(|(own, stated)| own == key && stated == value),
                            None => preset.tags.iter().any(|(own, _)| *own == term),
                        })
                    })
                    .copied();
                for kind in named {
                    assert!(
                        kind.tags.is_empty() && !kind.category.contains(' ')
                            || kind.is_of(&category, &stated),
                        "{kind:?} is mapped as {tags:?}, built as {category} {stated:?}"
                    );
                    built += 1;
                }
            }
        }
        assert!(built > 900, "{built}");
    }

    #[test]
    fn a_place_keeps_every_tag_that_some_word_asks_for() {
        let mut asked = 0;
        for kind in crate::categories::every_kind() {
            let Some((key, value)) = kind.category.split_once(' ') else {
                continue;
            };
            let tags = [("name", "Somewhere"), ("amenity", "restaurant")];
            if tags.iter().any(|(own, _)| *own == key) || presets().kinds.contains(key) {
                continue;
            }
            let mapped = poi_tags(&tag_map(&[&tags[..], &[(key, value)]].concat()), None);
            let stated = kind_tags(&mapped, "amenity:restaurant");
            assert!(kind.is_of("amenity:restaurant", &stated), "{kind:?}");
            asked += 1;
        }
        assert!(asked > 150, "{asked}");
    }

    #[test]
    fn a_merged_place_takes_only_what_its_own_map_object_leaves_unsaid() {
        let tags = |tags: &[&str]| {
            tags.iter()
                .map(|tag| (*tag).to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            with_unstated(
                tags(&["cuisine=thai", "building=retail"]),
                tags(&["cuisine=asian", "sport=tennis"])
            ),
            tags(&["cuisine=thai", "building=retail", "sport=tennis"])
        );
    }

    #[test]
    fn a_poi_keeps_the_kinds_of_food_its_cuisine_lists() {
        assert_eq!(
            details(&[("cuisine", " Pizza;italian ; pizza;; ")]),
            Some(PoiDetails {
                tags: vec!["cuisine=pizza".to_string(), "cuisine=italian".to_string()],
                ..PoiDetails::default()
            })
        );
        assert_eq!(details(&[("cuisine", " ; ")]), None);
    }

    #[test]
    fn a_poi_keeps_its_contact_and_opening_hours_as_written() {
        assert_eq!(
            details(&[
                ("phone", " +31 (0)50 123-4567 "),
                ("website", "HTTP://www.Shell.nl/Stations/"),
                ("email", "Peize@Shell.nl"),
                ("opening_hours", " Mo-Fr 08:00-18:00;  Sa 09:00-13:00 "),
            ]),
            Some(PoiDetails {
                access: Vec::new(),
                contact: Some(Contact {
                    fax: None,
                    phone: Some("+31 (0)50 123-4567".into()),
                    website: Some("HTTP://www.Shell.nl/Stations/".into()),
                    email: Some("Peize@Shell.nl".into()),
                }),
                opening_hours: Some("Mo-Fr 08:00-18:00;  Sa 09:00-13:00".into()),
                extent: None,
                tags: Vec::new(),
            })
        );
        assert_eq!(
            details(&[
                ("contact:phone", "050-1234567"),
                ("contact:website", "shell.nl/peize"),
                ("contact:email", "peize@shell.nl"),
            ]),
            Some(reached(
                Some("050-1234567"),
                Some("shell.nl/peize"),
                Some("peize@shell.nl")
            ))
        );
    }

    #[test]
    fn a_poi_keeps_the_first_value_of_each_contact_the_plain_key_first() {
        assert_eq!(
            details(&[
                ("phone", "+31 50 123 4567; +31 50 765 4321"),
                ("contact:phone", "050-0000000"),
                ("website", "https://shell.nl/a;https://shell.nl/b"),
                ("contact:website", "shell.nl/c"),
                ("email", "a@shell.nl;b@shell.nl"),
                ("contact:email", "c@shell.nl"),
            ]),
            Some(reached(
                Some("+31 50 123 4567"),
                Some("https://shell.nl/a"),
                Some("a@shell.nl")
            ))
        );
        assert_eq!(
            details(&[("phone", "n/a; ;050-1234567")]),
            Some(reached(Some("050-1234567"), None, None))
        );
        assert_eq!(
            details(&[("phone", "none"), ("contact:phone", "050-1234567")]),
            Some(reached(Some("050-1234567"), None, None))
        );
    }

    #[test]
    fn a_poi_stating_no_contact_or_hours_has_none() {
        assert_eq!(details(&[]), None);
        assert_eq!(
            details(&[
                ("phone", "n/a"),
                ("contact:phone", " ; "),
                ("website", "none"),
                ("contact:website", "shell nl"),
                ("email", "shell.nl"),
                ("contact:email", "@"),
                ("opening_hours", "  "),
            ]),
            None
        );
        assert_eq!(
            details(&[("opening_hours", "24/7")]),
            Some(PoiDetails {
                access: Vec::new(),
                contact: None,
                opening_hours: Some("24/7".into()),
                extent: None,
                tags: Vec::new(),
            })
        );
        assert_eq!(
            details(&[("email", "peize@shell.nl")]),
            Some(reached(None, None, Some("peize@shell.nl")))
        );
    }

    #[test]
    fn an_object_closed_for_good_is_no_poi() {
        for prefix in ["disused", "abandoned", "was", "demolished", "razed"] {
            let closed = tag_map(&[("name", "De Pindol"), (&format!("{prefix}:amenity"), "pub")]);
            assert!(!is_poi(&closed, Drawn::Point), "{prefix}");
            assert!(!is_poi(&closed, Drawn::Area), "{prefix}");
        }
    }

    #[test]
    fn a_merged_place_takes_the_contact_and_hours_its_leader_lacks() {
        let stating = |id: i64, details: PoiDetails| {
            let mut place = place(id, "amenity:pub", east(0.0));
            place.record.details = Some(Box::new(details));
            place
        };
        let hours = |hours: &str, details: PoiDetails| PoiDetails {
            opening_hours: Some(hours.to_string()),
            ..details
        };
        let merged = resolve(vec![
            outlined(stating(1, reached(Some("050-1234567"), None, None)), 20.0),
            stating(
                2,
                hours(
                    "Mo-Su 16:00-01:00",
                    reached(Some("050-7654321"), Some("pindol.nl"), None),
                ),
            ),
        ]);
        let [record] = merged.as_slice() else {
            panic!("one place");
        };
        assert_eq!(
            record.details.as_deref(),
            Some(&hours(
                "Mo-Su 16:00-01:00",
                reached(Some("050-1234567"), Some("pindol.nl"), None)
            ))
        );
        let bare = resolve(vec![
            outlined(place(1, "amenity:pub", east(0.0)), 20.0),
            place(2, "amenity:pub", east(0.0)),
        ]);
        assert_eq!(bare.len(), 1);
        assert_eq!(bare[0].details, None);
    }

    #[test]
    fn keeps_what_shows_how_widely_a_poi_is_known() {
        let known = emit(&[
            ("name", "Royal Ontario Museum"),
            ("name:fr", "Musee royal de l'Ontario"),
            ("name:zh", "皇家安大略博物馆"),
            ("tourism", "museum"),
            ("wikidata", "Q1347123"),
        ]);
        let [Place { record, .. }] = known.places.as_slice() else {
            panic!("one POI record");
        };
        assert_eq!(
            record.prominence,
            crate::record::Prominence {
                linked: true,
                languages: 2,
                importance: 0,
            }
        );
    }

    #[test]
    fn a_key_any_preset_takes_every_value_but_no() {
        let point = |pairs: &[(&str, &str)]| poi_category(&tag_map(pairs), Drawn::Point);
        assert_eq!(point(&[("craft", "yes")]).as_deref(), Some("craft:yes"));
        assert_eq!(point(&[("craft", "no")]), None);
    }
}
