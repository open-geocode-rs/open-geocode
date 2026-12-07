use std::{borrow::Cow, collections::BTreeMap, path::Path};

use crate::util::codec::{put_bytes, put_u64, zigzag};

pub(crate) enum TestElement {
    Node {
        id: i64,
        lat: f64,
        lon: f64,
        tags: Vec<(&'static str, &'static str)>,
    },
    Way {
        id: i64,
        refs: Vec<i64>,
        tags: Vec<(&'static str, &'static str)>,
    },
    Relation {
        id: i64,
        members: Vec<(i64, &'static str)>,
        nodes: Vec<(i64, &'static str)>,
        tags: Vec<(&'static str, &'static str)>,
    },
}

pub(crate) fn node(
    id: i64,
    lat: f64,
    lon: f64,
    tags: &[(&'static str, &'static str)],
) -> TestElement {
    TestElement::Node {
        id,
        lat,
        lon,
        tags: tags.to_vec(),
    }
}

pub(crate) fn way(id: i64, refs: &[i64], tags: &[(&'static str, &'static str)]) -> TestElement {
    TestElement::Way {
        id,
        refs: refs.to_vec(),
        tags: tags.to_vec(),
    }
}

pub(crate) fn relation(
    id: i64,
    members: &[(i64, &'static str)],
    tags: &[(&'static str, &'static str)],
) -> TestElement {
    TestElement::Relation {
        id,
        members: members.to_vec(),
        nodes: Vec::new(),
        tags: tags.to_vec(),
    }
}

pub(crate) fn renumbered(blocks: Vec<Vec<TestElement>>, by: i64) -> Vec<Vec<TestElement>> {
    let raise = |ids: &mut Vec<(i64, &'static str)>| ids.iter_mut().for_each(|(id, _)| *id += by);
    blocks
        .into_iter()
        .map(|block| {
            block
                .into_iter()
                .map(|mut element| {
                    match &mut element {
                        TestElement::Node { id, .. } => *id += by,
                        TestElement::Way { id, refs, .. } => {
                            *id += by;
                            for node in refs {
                                *node += by;
                            }
                        }
                        TestElement::Relation {
                            id, members, nodes, ..
                        } => {
                            *id += by;
                            raise(members);
                            raise(nodes);
                        }
                    }
                    element
                })
                .collect()
        })
        .collect()
}

pub(crate) fn moved(blocks: Vec<Vec<TestElement>>, north: f64, east: f64) -> Vec<Vec<TestElement>> {
    let mut blocks = blocks;
    for element in blocks.iter_mut().flatten() {
        if let TestElement::Node { lat, lon, .. } = element {
            *lat += north;
            *lon += east;
        }
    }
    blocks
}

pub(crate) fn write_pbf(path: &Path, blocks: &[Vec<TestElement>]) {
    write_pbf_with_bounds(path, blocks, None);
}

pub(crate) fn write_pbf_with_bounds(
    path: &Path,
    blocks: &[Vec<TestElement>],
    bounds: Option<[f64; 4]>,
) {
    write_pbf_fixture(path, blocks, bounds, &[]);
}

type NestedMembers<'a> = &'a [(i64, &'a [(i64, &'a str)])];

pub(crate) fn write_pbf_with_relation_members(
    path: &Path,
    blocks: &[Vec<TestElement>],
    nested: NestedMembers<'_>,
) {
    write_pbf_fixture(path, blocks, None, nested);
}

fn write_pbf_fixture(
    path: &Path,
    blocks: &[Vec<TestElement>],
    bounds: Option<[f64; 4]>,
    nested: NestedMembers<'_>,
) {
    let mut file = Vec::new();
    let mut header = Vec::new();
    if let Some([west, south, east, north]) = bounds {
        let mut bbox = Vec::new();
        for (field, coordinate) in [(1, west), (2, east), (3, north), (4, south)] {
            varint_field(&mut bbox, field, zigzag((coordinate * 1e9).round() as i64));
        }
        bytes_field(&mut header, 1, &bbox);
    }
    for feature in ["OsmSchema-V0.6", "DenseNodes"] {
        bytes_field(&mut header, 4, feature.as_bytes());
    }
    blob(&mut file, "OSMHeader", &header);
    for elements in blocks {
        blob(&mut file, "OSMData", &primitive_block(elements, nested));
    }
    std::fs::write(path, file).expect("write test PBF");
}

fn blob(file: &mut Vec<u8>, kind: &str, data: &[u8]) {
    let mut blob = Vec::new();
    bytes_field(&mut blob, 1, data);
    varint_field(&mut blob, 2, data.len() as u64);
    let mut header = Vec::new();
    bytes_field(&mut header, 1, kind.as_bytes());
    varint_field(&mut header, 3, blob.len() as u64);
    file.extend_from_slice(&(header.len() as u32).to_be_bytes());
    file.extend_from_slice(&header);
    file.extend_from_slice(&blob);
}

fn primitive_block(elements: &[TestElement], nested: NestedMembers<'_>) -> Vec<u8> {
    let mut strings = StringTable::default();
    let mut dense_ids = Vec::new();
    let mut dense_lats = Vec::new();
    let mut dense_lons = Vec::new();
    let mut dense_keys_vals = Vec::new();
    let mut ways = Vec::new();
    let mut relations = Vec::new();
    for element in elements {
        match element {
            TestElement::Node { id, lat, lon, tags } => {
                dense_ids.push(*id);
                dense_lats.push((lat * 1e7).round() as i64);
                dense_lons.push((lon * 1e7).round() as i64);
                for (key, value) in tags {
                    dense_keys_vals.push(u64::from(strings.id(key)));
                    dense_keys_vals.push(u64::from(strings.id(value)));
                }
                dense_keys_vals.push(0);
            }
            TestElement::Way { id, refs, tags } => {
                let mut way = Vec::new();
                varint_field(&mut way, 1, *id as u64);
                tag_fields(&mut way, &mut strings, tags);
                packed_field(&mut way, 8, &deltas(refs).map(zigzag).collect::<Vec<_>>());
                ways.push(way);
            }
            TestElement::Relation {
                id,
                members,
                nodes,
                tags,
            } => {
                let mut relation = Vec::new();
                varint_field(&mut relation, 1, *id as u64);
                let mut tags = Cow::Borrowed(tags.as_slice());
                if !tags.iter().any(|(key, _)| *key == "type") {
                    if tags.contains(&("boundary", "administrative")) {
                        tags.to_mut().push(("type", "boundary"));
                    } else if !members.is_empty() && tags.iter().any(|(key, _)| *key == "place") {
                        tags.to_mut().push(("type", "multipolygon"));
                    }
                }
                tag_fields(&mut relation, &mut strings, &tags);
                let nested = nested
                    .iter()
                    .find_map(|(parent, members)| (parent == id).then_some(*members))
                    .unwrap_or_default();
                let all = nodes
                    .iter()
                    .chain(members)
                    .chain(nested)
                    .collect::<Vec<_>>();
                let roles = all
                    .iter()
                    .map(|(_, role)| u64::from(strings.id(role)))
                    .collect::<Vec<_>>();
                packed_field(&mut relation, 8, &roles);
                let ids = all.iter().map(|(id, _)| *id).collect::<Vec<_>>();
                packed_field(
                    &mut relation,
                    9,
                    &deltas(&ids).map(zigzag).collect::<Vec<_>>(),
                );
                let types = std::iter::repeat_n(0, nodes.len())
                    .chain(std::iter::repeat_n(1, members.len()))
                    .chain(std::iter::repeat_n(2, nested.len()))
                    .collect::<Vec<_>>();
                packed_field(&mut relation, 10, &types);
                relations.push(relation);
            }
        }
    }

    let mut groups = Vec::new();
    if !dense_ids.is_empty() {
        let mut dense = Vec::new();
        packed_field(
            &mut dense,
            1,
            &deltas(&dense_ids).map(zigzag).collect::<Vec<_>>(),
        );
        packed_field(
            &mut dense,
            8,
            &deltas(&dense_lats).map(zigzag).collect::<Vec<_>>(),
        );
        packed_field(
            &mut dense,
            9,
            &deltas(&dense_lons).map(zigzag).collect::<Vec<_>>(),
        );
        packed_field(&mut dense, 10, &dense_keys_vals);
        let mut group = Vec::new();
        bytes_field(&mut group, 2, &dense);
        groups.push(group);
    }
    if !ways.is_empty() {
        let mut group = Vec::new();
        for way in &ways {
            bytes_field(&mut group, 3, way);
        }
        groups.push(group);
    }
    if !relations.is_empty() {
        let mut group = Vec::new();
        for relation in &relations {
            bytes_field(&mut group, 4, relation);
        }
        groups.push(group);
    }

    let mut table = Vec::new();
    for string in &strings.strings {
        bytes_field(&mut table, 1, string.as_bytes());
    }
    let mut block = Vec::new();
    bytes_field(&mut block, 1, &table);
    for group in &groups {
        bytes_field(&mut block, 2, group);
    }
    block
}

#[derive(Default)]
struct StringTable {
    strings: Vec<String>,
    ids: BTreeMap<String, u32>,
}

impl StringTable {
    fn id(&mut self, value: &str) -> u32 {
        if self.strings.is_empty() {
            self.strings.push(String::new());
        }
        if let Some(id) = self.ids.get(value) {
            return *id;
        }
        let id = self.strings.len() as u32;
        self.strings.push(value.to_string());
        self.ids.insert(value.to_string(), id);
        id
    }
}

fn tag_fields(out: &mut Vec<u8>, strings: &mut StringTable, tags: &[(&str, &str)]) {
    let keys = tags
        .iter()
        .map(|(key, _)| u64::from(strings.id(key)))
        .collect::<Vec<_>>();
    let values = tags
        .iter()
        .map(|(_, value)| u64::from(strings.id(value)))
        .collect::<Vec<_>>();
    packed_field(out, 2, &keys);
    packed_field(out, 3, &values);
}

fn deltas(values: &[i64]) -> impl Iterator<Item = i64> + '_ {
    values.iter().scan(0i64, |previous, value| {
        let delta = value - *previous;
        *previous = *value;
        Some(delta)
    })
}

fn varint_field(out: &mut Vec<u8>, field: u32, value: u64) {
    put_u64(out, u64::from(field << 3));
    put_u64(out, value);
}

fn bytes_field(out: &mut Vec<u8>, field: u32, bytes: &[u8]) {
    put_u64(out, u64::from((field << 3) | 2));
    put_bytes(out, bytes);
}

fn packed_field(out: &mut Vec<u8>, field: u32, values: &[u64]) {
    if values.is_empty() {
        return;
    }
    let mut packed = Vec::new();
    for value in values {
        put_u64(&mut packed, *value);
    }
    bytes_field(out, field, &packed);
}

pub(crate) fn tag_map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
}
