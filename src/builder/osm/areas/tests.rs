use std::{collections::BTreeMap, sync::LazyLock};

use geo::{Covers, LineString, Point, Polygon};

use crate::{search::structured::cell, test_support::TempDir};

use super::{
    super::{
        containment::fixed,
        test_pbf::{TestElement, node, relation, way, write_pbf},
    },
    AtomBlock, Index,
    block::block_of,
    build, build_verified, fs, read_atom_block,
};

const STEM: &str = "admin-areas-2026-10-26";
const DATE: &str = "2026-10-26";
const COUNTRY: &[(&str, &str)] = &[
    ("name", "Test country"),
    ("boundary", "administrative"),
    ("admin_level", "2"),
    ("ISO3166-1:alpha2", "ZZ"),
];
const WEST: &[(&str, &str)] = &[
    ("name", "West"),
    ("boundary", "administrative"),
    ("admin_level", "4"),
];
const EAST: &[(&str, &str)] = &[
    ("name", "East"),
    ("boundary", "administrative"),
    ("admin_level", "4"),
];
const TOWN: &[(&str, &str)] = &[
    ("name", "Town"),
    ("boundary", "administrative"),
    ("admin_level", "8"),
];
const OVERLAPPING: &[(&str, &str)] = &[
    ("name", "Overlap"),
    ("boundary", "administrative"),
    ("admin_level", "8"),
];

type Rectangle = (i64, [f64; 4], &'static [(&'static str, &'static str)]);

const RECTANGLES: [Rectangle; 5] = [
    (101, [-0.008, -0.007, 0.008, 0.007], COUNTRY),
    (102, [-0.007, -0.006, 0.0, 0.006], WEST),
    (103, [0.0, -0.006, 0.007, 0.006], EAST),
    (104, [-0.003, -0.003, -0.001, 0.003], TOWN),
    (105, [-0.002, -0.002, 0.002, 0.002], OVERLAPPING),
];

fn rectangle([west, south, east, north]: [f64; 4]) -> [(f64, f64); 5] {
    [
        (west, south),
        (east, south),
        (east, north),
        (west, north),
        (west, south),
    ]
}

fn ring(
    nodes: &mut Vec<TestElement>,
    id: i64,
    points: &[(f64, f64)],
    tags: &[(&'static str, &'static str)],
) -> TestElement {
    let mut refs = Vec::new();
    for (at, &(lon, lat)) in points.iter().enumerate() {
        let id = id * 10 + at as i64;
        nodes.push(node(id, lat, lon, &[]));
        refs.push(id);
    }
    refs.push(refs[0]);
    way(id, &refs, tags)
}

fn read_assets(output: &std::path::Path) -> BTreeMap<[u32; 2], AtomBlock> {
    let index: Index = serde_json::from_slice(
        &fs::read(output.join(format!("{STEM}.index"))).expect("index file"),
    )
    .expect("atom index");
    let parts = (0..index.parts.len())
        .map(|part| fs::read(output.join(super::part_name(STEM, part))).expect("data part"))
        .collect::<Vec<_>>();
    index
        .blocks
        .into_iter()
        .map(|block| {
            let start = block.offset as usize;
            let end = start + block.bytes as usize;
            let parsed = read_atom_block(
                &parts[block.part][start..end],
                block.decoded_bytes,
                index.compression,
            )
            .expect("atom block");
            (parsed.key, parsed)
        })
        .collect()
}

fn lookup(blocks: &BTreeMap<[u32; 2], AtomBlock>, lon: f64, lat: f64) -> Vec<i64> {
    let [x, y] = [lon, lat].map(fixed);
    blocks
        .get(&block_of(cell(x, y)))
        .and_then(|block| block.containing_areas(x, y))
        .into_iter()
        .flatten()
        .map(|area| area.atom_source().1)
        .collect()
}

static WORLD: LazyLock<BTreeMap<[u32; 2], AtomBlock>> = LazyLock::new(|| {
    let temp = TempDir::new("atoms-world");
    let input = temp.join("world.osm.pbf");
    let out = temp.join("asset");
    let mut nodes = Vec::new();
    let mut ways = Vec::new();
    for (id, bounds, tags) in RECTANGLES {
        ways.push(ring(&mut nodes, id, &rectangle(bounds)[..4], tags));
    }
    write_pbf(&input, &[nodes, ways]);
    build_verified(&input, &out, Some(DATE), 512).expect("world asset");
    read_assets(&out)
});

#[test]
fn every_sample_gets_the_areas_its_source_polygons_cover() {
    let oracle = RECTANGLES.map(|(id, bounds, _)| {
        (
            id,
            Polygon::new(LineString::from(rectangle(bounds).to_vec()), Vec::new()),
        )
    });
    let mut seed = 14_572u64;
    let mut next = || {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        (seed >> 32) as u32
    };
    for at in 0..1024 {
        let (x, y) = if at % 3 == 0 {
            (
                f64::from(next() % 1601) / 10_000_000.0 - 0.00008,
                f64::from(next() % 140_001) / 10_000_000.0 - 0.007,
            )
        } else {
            (
                f64::from(next() % 190_001) / 10_000_000.0 - 0.0095,
                f64::from(next() % 180_001) / 10_000_000.0 - 0.009,
            )
        };
        let [x, y] = [x, y].map(|value| f64::from(fixed(value)) / 10_000_000.0);
        let expected = oracle
            .iter()
            .filter(|(_, polygon)| polygon.covers(&Point::new(x, y)))
            .map(|(id, _)| *id)
            .collect::<Vec<_>>();
        assert_eq!(lookup(&WORLD, x, y), expected, "{x}, {y}");
    }
    assert_eq!(lookup(&WORLD, 0.0, 0.004), [101, 102, 103]);
    let key = cell(0, 0);
    let represented = WORLD[&block_of(key)]
        .areas_in_cell(key)
        .expect("cell in world block");
    assert_eq!(
        represented
            .iter()
            .map(|area| area.atom_source().1)
            .collect::<Vec<_>>(),
        [101, 102, 103, 104, 105]
    );
    let west = represented
        .into_iter()
        .find(|area| area.atom_source().1 == 102)
        .expect("west area");
    assert_eq!(
        west.atom_coverage_centroid().map(|point| point.map(fixed)),
        Some([-35_000, 0])
    );
}

#[test]
fn repaired_ring_is_reported_covers_both_lobes_and_rebuilds_identically() {
    let temp = TempDir::new("atom-repair");
    let input = temp.join("world.osm.pbf");
    let first = temp.join("first");
    let second = temp.join("second");
    let mut nodes = Vec::new();
    let outline = [
        (-0.003, -0.003),
        (0.003, 0.003),
        (-0.003, 0.003),
        (0.003, -0.003),
        (-0.003, -0.003),
    ];
    let outline = outline
        .windows(2)
        .enumerate()
        .flat_map(|(edge, pair)| {
            let [(from_x, from_y), (to_x, to_y)] = [pair[0], pair[1]];
            let steps = if edge == 0 { 1 } else { 7 };
            (0..steps).map(move |step| {
                let fraction = f64::from(step) / f64::from(steps);
                (
                    fraction.mul_add(to_x - from_x, from_x),
                    fraction.mul_add(to_y - from_y, from_y),
                )
            })
        })
        .collect::<Vec<_>>();
    let broken = ring(&mut nodes, 101, &outline, TOWN);
    nodes.extend([
        node(1101, -0.001, 0.001, &[]),
        node(1102, 0.0, 0.003, &[]),
        node(1103, 0.001, 0.001, &[]),
    ]);
    let border = way(102, &[1101, 1102, 1103], &[]);
    let linear = relation(
        201,
        &[(102, "outer")],
        &[
            ("name", "Border"),
            ("boundary", "administrative"),
            ("admin_level", "2"),
            ("type", "multilinestring"),
        ],
    );
    write_pbf(&input, &[nodes, vec![broken, border, linear]]);
    build(&input, &first, Some(DATE)).expect("repaired world");
    build(&input, &second, Some(DATE)).expect("repaired world rebuilt");
    for entry in fs::read_dir(&first).expect("asset files") {
        let entry = entry.expect("asset entry");
        let other = second.join(entry.file_name());
        assert_eq!(
            fs::read(entry.path()).expect("first build"),
            fs::read(other).expect("second build")
        );
    }
    let report: serde_json::Value = serde_json::from_slice(
        &fs::read(first.join(format!("{STEM}.report.json"))).expect("report file"),
    )
    .expect("producer report");
    assert_eq!(
        report["repairs"]["way:101"],
        serde_json::json!(["split a self-intersecting ring by even-odd coverage"])
    );
    assert_eq!(
        report["omitted"]["relation:201"],
        "explicitly linear relation has no area"
    );
    let blocks = read_assets(&first);
    let area = blocks
        .values()
        .flat_map(AtomBlock::areas)
        .next()
        .expect("repaired area row");
    assert_eq!(area.atom_representative().map(fixed), [0, -15_000]);
    assert_eq!(lookup(&blocks, 0.0, -0.002), [101]);
    assert_eq!(lookup(&blocks, 0.0, 0.002), [101]);
    assert_eq!(lookup(&blocks, 0.002, 0.0), Vec::<i64>::new());
}

#[test]
fn overlap_keeps_both_areas_at_the_same_level() {
    let [x, y] = [-0.0015, 0.001].map(fixed);
    let block = &WORLD[&block_of(cell(x, y))];
    let areas = block.containing_areas(x, y).expect("point in world block");
    let layers = areas
        .iter()
        .filter(|area| [104, 105].contains(&area.atom_source().1))
        .map(|area| (area.atom_source().1, area.atom_layer()))
        .collect::<Vec<_>>();
    assert_eq!(
        layers,
        [
            (104, crate::record::PlaceLayer::Locality),
            (105, crate::record::PlaceLayer::Locality)
        ]
    );
}
