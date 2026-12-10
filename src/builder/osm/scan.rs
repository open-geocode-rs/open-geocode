use std::{
    cell::OnceCell,
    collections::{BTreeMap, HashSet},
    sync::Arc,
};

use osmpbf::{Element, PrimitiveBlock, RelMemberType};

use crate::geo::Entrance;
use crate::{
    builder::report::CandidateIssue,
    record::{LocationPrecision, ObjectType},
};

use super::{
    address::{
        AddressCandidate, collect_addr_tags_from_map, collect_clean_tags, emit_address,
        validate_address_tags,
    },
    boundary::{
        BoundaryRelationMember, PolygonRelation, has_area_tags, is_label_role, relation_member_role,
    },
    emitted::Emitted,
    footprint::Footprint,
    interpolation::has_interpolation_tag,
    place::{emit_place_node, has_place_tag},
    poi::{Drawn, PoiCandidate, count_left_out, emit_poi, is_place_key, is_poi, poi_tags},
    spill::{WayFeature, WayKind},
    street::{has_highway_tag, is_street, missing_street_name_issue, street_name, street_tags},
};

pub(crate) fn may_matter<'a>(keys: impl Iterator<Item = &'a str>) -> bool {
    let (mut named, mut category) = (false, false);
    for key in keys {
        match key {
            "place" | "highway" | "boundary" => return true,
            "name" | "brand" => named = true,
            key if key.starts_with("addr:") => return true,
            key if is_place_key(key) => category = true,
            _ => {}
        }
    }
    named && category
}

#[derive(Debug, Default)]
pub(crate) struct ScanOutput {
    pub emitted: Emitted,
    pub ways: Vec<(WayFeature, Vec<i64>)>,
    pub relations: Vec<PolygonRelation>,
    pub cells: HashSet<u32>,
    pub streetless_houses: Vec<HeldHouse>,
    pub streetless_buildings: Vec<HeldBuilding>,
    pub associated_streets: Vec<AssociatedStreet>,
    pub has_ways: bool,
}

type HeldTags = Box<[(Box<str>, Box<str>)]>;

fn hold_tags<'a>(tags: impl IntoIterator<Item = (&'a String, &'a String)>) -> HeldTags {
    tags.into_iter()
        .map(|(key, value)| (key.as_str().into(), value.as_str().into()))
        .collect()
}

fn held_tag_bytes(tags: &HeldTags) -> usize {
    tags.iter()
        .map(|(key, value)| std::mem::size_of::<(Box<str>, Box<str>)>() + key.len() + value.len())
        .sum()
}

fn released_tags(tags: HeldTags) -> BTreeMap<String, String> {
    tags.into_iter()
        .map(|(key, value)| (key.into_string(), value.into_string()))
        .collect()
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct HeldHouse {
    node_id: i64,
    lat: f64,
    lon: f64,
    tags: HeldTags,
    entrances: Box<[Entrance]>,
}

impl HeldHouse {
    fn new(
        node_id: i64,
        lat: f64,
        lon: f64,
        all_tags: &BTreeMap<String, String>,
        entrances: Vec<Entrance>,
    ) -> Self {
        Self {
            node_id,
            lat,
            lon,
            tags: hold_tags(all_tags),
            entrances: entrances.into_boxed_slice(),
        }
    }

    pub(crate) fn node_id(&self) -> i64 {
        self.node_id
    }

    pub(crate) fn bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + std::mem::size_of_val(self.entrances.as_ref())
            + held_tag_bytes(&self.tags)
    }

    pub(crate) fn release(self, street: Option<&str>, out: &mut Emitted) {
        let all_tags = released_tags(self.tags);
        let mut tags = collect_addr_tags_from_map(&all_tags);
        let Some(street) = street else {
            reject_streetless(ObjectType::Node, self.node_id, &all_tags, &tags, out);
            return;
        };
        tags.insert("addr:street".to_string(), street.to_string());
        emit_address(
            &AddressCandidate {
                object_type: ObjectType::Node,
                object_id: self.node_id,
                lat: self.lat,
                lon: self.lon,
                location_precision: LocationPrecision::Point,
                tags,
                entrances: self.entrances.into_vec(),
            },
            out,
        );
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HeldBuilding {
    way_id: i64,
    refs: Box<[i64]>,
    tags: HeldTags,
}

impl HeldBuilding {
    fn new(way_id: i64, refs: &[i64], all_tags: &BTreeMap<String, String>) -> Self {
        Self {
            way_id,
            refs: refs.into(),
            tags: hold_tags(all_tags),
        }
    }

    pub(crate) fn way_id(&self) -> i64 {
        self.way_id
    }

    pub(crate) fn refs(&self) -> &[i64] {
        &self.refs
    }

    pub(crate) fn bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + std::mem::size_of_val(self.refs.as_ref())
            + held_tag_bytes(&self.tags)
    }

    pub(crate) fn reject(self, out: &mut Emitted) {
        let all_tags = released_tags(self.tags);
        let tags = collect_addr_tags_from_map(&all_tags);
        reject_streetless(ObjectType::Way, self.way_id, &all_tags, &tags, out);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HouseMember {
    Node(i64),
    Way(i64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AssociatedStreet {
    pub street: Arc<str>,
    pub houses: Vec<HouseMember>,
}

fn is_associated_street<'a>(mut tags: impl Iterator<Item = (&'a str, &'a str)>) -> bool {
    tags.any(|(key, value)| key == "type" && value == "associatedStreet")
}

fn associated_street(
    tags: &BTreeMap<String, String>,
    members: impl Iterator<Item = (RelMemberType, i64, bool)>,
) -> Option<AssociatedStreet> {
    let street = street_name(tags).map(Arc::<str>::from)?;
    let houses = members
        .filter(|(_, _, street_role)| !street_role)
        .filter_map(|(member_type, id, _)| match member_type {
            RelMemberType::Node => Some(HouseMember::Node(id)),
            RelMemberType::Way => Some(HouseMember::Way(id)),
            RelMemberType::Relation => None,
        })
        .collect();
    Some(AssociatedStreet { street, houses })
}

struct ScanSink<'s> {
    emitted: &'s mut Emitted,
    held: &'s mut Vec<HeldBuilding>,
}

pub(crate) fn scan_block(block: &PrimitiveBlock) -> ScanOutput {
    let mut output = ScanOutput::default();
    for element in block.elements() {
        match element {
            Element::DenseNode(node) => {
                output.emitted.report.scanned.dense_nodes += 1;
                scan_occupied_node(&mut output, node.id(), node.lat(), node.lon(), || {
                    node.tags()
                });
            }
            Element::Node(node) => {
                output.emitted.report.scanned.nodes += 1;
                scan_occupied_node(&mut output, node.id(), node.lat(), node.lon(), || {
                    node.tags()
                });
            }
            Element::Way(way) => {
                output.has_ways = true;
                output.emitted.report.scanned.ways += 1;
                if !may_matter(way.tags().map(|(key, _)| key)) {
                    continue;
                }
                let tags = collect_clean_tags(way.tags());
                if !tags.is_empty() {
                    let refs = OnceCell::new();
                    scan_way(
                        &mut output.ways,
                        Some(ScanSink {
                            emitted: &mut output.emitted,
                            held: &mut output.streetless_buildings,
                        }),
                        way.id(),
                        &tags,
                        || {
                            refs.get_or_init(|| way.refs().collect::<Vec<_>>())
                                .as_slice()
                        },
                    );
                }
            }
            Element::Relation(relation) => {
                output.emitted.report.scanned.relations += 1;
                if is_associated_street(relation.tags()) {
                    output.associated_streets.extend(associated_street(
                        &collect_clean_tags(relation.tags()),
                        relation.members().map(|member| {
                            let street_role = member.role().unwrap_or_default() == "street";
                            (member.member_type, member.member_id, street_role)
                        }),
                    ));
                    continue;
                }
                if !may_matter(relation.tags().map(|(key, _)| key)) {
                    continue;
                }
                scan_relation(&mut output, &relation, &collect_clean_tags(relation.tags()));
            }
        }
    }
    output
}

fn scan_occupied_node<'a, I: Iterator<Item = (&'a str, &'a str)>>(
    output: &mut ScanOutput,
    object_id: i64,
    lat: f64,
    lon: f64,
    tags: impl Fn() -> I,
) {
    output.cells.insert(Footprint::cell(lon, lat));
    if may_matter(tags().map(|(key, _)| key)) {
        scan_node(output, object_id, lat, lon, &collect_clean_tags(tags()));
    }
}

fn scan_node(
    output: &mut ScanOutput,
    object_id: i64,
    lat: f64,
    lon: f64,
    all_tags: &BTreeMap<String, String>,
) {
    if all_tags.is_empty() {
        return;
    }
    let out = &mut output.emitted;
    if has_place_tag(all_tags) {
        emit_place_node(object_id, lat, lon, all_tags, out);
    }

    let (address, streetless) = match node_address_tags(object_id, all_tags, out) {
        Some(NodeAddress::Complete(tags)) => (Some(tags), None),
        Some(NodeAddress::Streetless(tags)) => (None, Some(tags)),
        None => (None, None),
    };
    let poi = is_poi(all_tags, Drawn::Point);
    if !poi {
        count_left_out(all_tags, Drawn::Point, out);
    }
    let entrances = Entrance::of_tag(all_tags.get("entrance").map(String::as_str), lon, lat)
        .into_iter()
        .collect::<Vec<_>>();
    if poi {
        if let Some(tags) = &streetless {
            reject_streetless(ObjectType::Node, object_id, all_tags, tags, out);
        }
        emit_poi(
            &PoiCandidate {
                object_type: ObjectType::Node,
                object_id,
                lat,
                lon,
                location_precision: LocationPrecision::Point,
                tags: poi_tags(all_tags, address.as_ref()),
                outline: None,
                nodes: vec![object_id],
                entrances,
            },
            out,
        );
    } else if let Some(tags) = address {
        emit_address(
            &AddressCandidate {
                object_type: ObjectType::Node,
                object_id,
                lat,
                lon,
                location_precision: LocationPrecision::Point,
                tags,
                entrances,
            },
            out,
        );
    } else if streetless.is_some() {
        output
            .streetless_houses
            .push(HeldHouse::new(object_id, lat, lon, all_tags, entrances));
    }
}

fn reject_streetless(
    object_type: ObjectType,
    object_id: i64,
    all_tags: &BTreeMap<String, String>,
    tags: &BTreeMap<String, String>,
    out: &mut Emitted,
) {
    out.reject(
        CandidateIssue::MissingStreetOrPlace,
        object_type,
        object_id,
        all_tags,
        Some(tags),
        Some("address"),
    );
}

enum NodeAddress {
    Complete(BTreeMap<String, String>),
    Streetless(BTreeMap<String, String>),
}

fn node_address_tags(
    object_id: i64,
    all_tags: &BTreeMap<String, String>,
    out: &mut Emitted,
) -> Option<NodeAddress> {
    let tags = collect_addr_tags_from_map(all_tags);
    if tags.is_empty() {
        return None;
    }

    if has_interpolation_tag(&tags) {
        out.reject(
            CandidateIssue::InterpolationUnsupportedObject,
            ObjectType::Node,
            object_id,
            all_tags,
            Some(&tags),
            Some("interpolation"),
        );
        return None;
    }

    match validate_address_tags(&tags) {
        Ok(()) => Some(NodeAddress::Complete(tags)),
        Err(CandidateIssue::MissingStreetOrPlace) => Some(NodeAddress::Streetless(tags)),
        Err(issue) => {
            out.reject(
                issue,
                ObjectType::Node,
                object_id,
                all_tags,
                Some(&tags),
                Some("address"),
            );
            None
        }
    }
}

pub(crate) fn way_features<'a>(
    object_id: i64,
    all_tags: &BTreeMap<String, String>,
    refs: impl Fn() -> &'a [i64],
) -> Vec<(WayFeature, Vec<i64>)> {
    let mut ways = Vec::new();
    scan_way(&mut ways, None, object_id, all_tags, refs);
    ways
}

fn scan_way<'a>(
    ways: &mut Vec<(WayFeature, Vec<i64>)>,
    sink: Option<ScanSink<'_>>,
    object_id: i64,
    all_tags: &BTreeMap<String, String>,
    refs: impl Fn() -> &'a [i64],
) {
    let (mut out, held) = sink
        .map(|ScanSink { emitted, held }| (emitted, held))
        .unzip();
    let feature = |kind, tags| {
        (
            WayFeature {
                kind,
                way_id: object_id,
                tags,
            },
            refs().to_vec(),
        )
    };

    if has_highway_tag(all_tags) && !is_street(all_tags) {
        if let Some(out) = out.as_deref_mut() {
            out.reject_in_report(
                CandidateIssue::HighwayNotAStreet,
                ObjectType::Way,
                object_id,
                all_tags,
                None,
                None,
            );
        }
    } else if has_highway_tag(all_tags) {
        if street_name(all_tags).is_some() {
            if refs().is_empty() {
                if let Some(out) = out.as_deref_mut() {
                    out.reject(
                        CandidateIssue::StreetUnresolvedGeometry,
                        ObjectType::Way,
                        object_id,
                        all_tags,
                        Some(&BTreeMap::new()),
                        Some("street"),
                    );
                }
            } else {
                ways.push(feature(WayKind::Street, street_tags(all_tags)));
            }
        } else if let Some(out) = out.as_deref_mut() {
            out.reject_in_report(
                missing_street_name_issue(all_tags),
                ObjectType::Way,
                object_id,
                all_tags,
                None,
                None,
            );
        }
    }

    let tags = collect_addr_tags_from_map(all_tags);
    if has_interpolation_tag(&tags) {
        if refs().is_empty() {
            if let Some(out) = out.as_deref_mut() {
                out.reject(
                    CandidateIssue::InterpolationWayWithoutNodes,
                    ObjectType::Way,
                    object_id,
                    all_tags,
                    Some(&tags),
                    Some("interpolation"),
                );
            }
        } else {
            ways.push(feature(WayKind::Interpolation, tags));
        }
        return;
    }

    let poi = is_poi(all_tags, Drawn::Area);
    let address = if tags.is_empty() {
        None
    } else {
        match validate_address_tags(&tags) {
            Ok(()) => Some(tags),
            Err(CandidateIssue::MissingStreetOrPlace) if !poi && !refs().is_empty() => {
                if let Some(held) = held {
                    held.push(HeldBuilding::new(object_id, refs(), all_tags));
                }
                None
            }
            Err(issue) => {
                if let Some(out) = out.as_deref_mut() {
                    out.reject(
                        issue,
                        ObjectType::Way,
                        object_id,
                        all_tags,
                        Some(&tags),
                        Some("address"),
                    );
                }
                None
            }
        }
    };

    if !poi && let Some(out) = out.as_deref_mut() {
        count_left_out(all_tags, Drawn::Area, out);
    }
    let (kind, tags, layer_hint) = if poi {
        (WayKind::Poi, poi_tags(all_tags, address.as_ref()), "poi")
    } else if let Some(tags) = address {
        (WayKind::Address, tags, "address")
    } else {
        return;
    };
    if refs().is_empty() {
        if let Some(out) = out {
            out.reject(
                CandidateIssue::WayWithoutResolvedNodes,
                ObjectType::Way,
                object_id,
                all_tags,
                None,
                Some(layer_hint),
            );
        }
        return;
    }
    ways.push(feature(kind, tags));
}

pub(super) fn is_area_relation(tags: &BTreeMap<String, String>) -> bool {
    tags.get("boundary").map(String::as_str) == Some("administrative")
        || matches!(
            tags.get("type").map(String::as_str),
            None | Some("multipolygon" | "boundary")
        )
}

pub(super) fn relation_members(
    relation: &osmpbf::Relation<'_>,
) -> (Vec<BoundaryRelationMember>, Option<i64>) {
    let mut label = None;
    let members = relation
        .members()
        .filter_map(|member| {
            let role = member.role().unwrap_or_default();
            match member.member_type {
                RelMemberType::Way => Some(BoundaryRelationMember {
                    way_id: member.member_id,
                    role: relation_member_role(role)?,
                }),
                RelMemberType::Node => {
                    if label.is_none() && is_label_role(role) {
                        label = Some(member.member_id);
                    }
                    None
                }
                RelMemberType::Relation => None,
            }
        })
        .collect();
    (members, label)
}

fn scan_relation(
    output: &mut ScanOutput,
    relation: &osmpbf::Relation<'_>,
    all_tags: &BTreeMap<String, String>,
) {
    let object_id = relation.id();
    if has_area_tags(all_tags) && is_area_relation(all_tags) {
        return;
    }
    if is_area_relation(all_tags) && is_poi(all_tags, Drawn::Area) {
        let (members, _) = relation_members(relation);
        if !members.is_empty() {
            let address = collect_addr_tags_from_map(all_tags);
            let address =
                (!address.is_empty() && validate_address_tags(&address).is_ok()).then_some(address);
            output.relations.push(PolygonRelation {
                object_id,
                members,
                label: None,
                tags: poi_tags(all_tags, address.as_ref()),
            });
        }
        return;
    }

    let tags = collect_addr_tags_from_map(all_tags);
    if tags.is_empty() {
        return;
    }

    let (issue, layer_hint) = if has_interpolation_tag(&tags) {
        (
            CandidateIssue::InterpolationUnsupportedObject,
            "interpolation",
        )
    } else {
        (CandidateIssue::UnsupportedRelation, "address")
    };
    output.emitted.reject(
        issue,
        ObjectType::Relation,
        object_id,
        all_tags,
        Some(&tags),
        Some(layer_hint),
    );
}
