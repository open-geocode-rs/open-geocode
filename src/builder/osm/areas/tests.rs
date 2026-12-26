use std::{collections::BTreeMap, sync::LazyLock};

use geo::{Covers, LineString, Point, Polygon};
use serde_json::json;

use crate::{
    builder::osm::boundary::town_rank, record::chain::TownClaim, search::structured::cell,
    test_support::TempDir,
};

use super::{
    super::{
        address::collect_clean_tags,
        boundary::{AssetGeometry, AssetIssues, AssetOutline, BoundaryBuilder, Vertex},
        containment::fixed,
        test_pbf::{TestElement, node, relation, way, write_pbf, write_pbf_with_relation_members},
    },
    AtomBlock, Index, Layout, Report, Scratch,
    block::{CoordinateUse, block_of},
    build, build_from, build_verified, frame, fs, read_atom_block, write_asset,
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
    ("type", "boundary"),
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
    ("type", "boundary"),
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

const DIAGONALS: [(i64, [(f64, f64); 3]); 2] = [
    (106, [(0.011, -0.008), (0.035, -0.001), (0.019, 0.008)]),
    (107, [(0.015, 0.005), (0.033, 0.008), (0.028, -0.008)]),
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

pub(super) fn assembled(
    kind: crate::record::ObjectType,
    id: i64,
    tags: &[(&str, &str)],
    outer: &[&[(f64, f64)]],
    inner: &[&[(f64, f64)]],
) -> AssetOutline {
    let rings = |outlines: &[&[(f64, f64)]]| {
        outlines
            .iter()
            .map(|ring| {
                ring.iter()
                    .map(|&(lon, lat)| Vertex {
                        node_id: 0,
                        lon,
                        lat,
                    })
                    .collect()
            })
            .collect()
    };
    AssetOutline {
        kind,
        id,
        label: None,
        tags: collect_clean_tags(tags.iter().copied()),
        geometry: AssetGeometry::Rings {
            outer: rings(outer),
            inner: rings(inner),
        },
    }
}

pub(super) fn write_outlines(
    output: &std::path::Path,
    outlines: Vec<AssetOutline>,
    verify_points: u64,
) {
    fs::create_dir_all(output).expect("output directory");
    let scratch = Scratch::create(output.join("scratch")).expect("scratch directory");
    let mut builder = BoundaryBuilder::new(&scratch).expect("boundary builder");
    let mut issues = AssetIssues::default();
    builder
        .add_asset_outlines(outlines, &mut issues)
        .expect("repair assembled outlines");
    let (candidates, shapes) = builder.into_parts().expect("area shapes");
    write_asset(
        output,
        DATE,
        &candidates,
        &shapes,
        &scratch,
        Layout {
            verify_points,
            ..Layout::default()
        },
        Report {
            repairs: issues.repairs,
            omitted: issues.rejected,
            ..Report::default()
        },
    )
    .expect("write assembled asset");
}

fn encoded_blocks(output: &std::path::Path) -> Vec<(Vec<u8>, u64)> {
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
            (parts[block.part][start..end].to_vec(), block.decoded_bytes)
        })
        .collect()
}

fn read_assets(output: &std::path::Path) -> BTreeMap<[u32; 2], AtomBlock> {
    encoded_blocks(output)
        .into_iter()
        .map(|(bytes, size)| {
            let parsed = read_atom_block(&bytes, size).expect("atom block");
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

static WORLD_ASSET: LazyLock<TempDir> = LazyLock::new(|| {
    let temp = TempDir::new("atoms-world");
    let input = temp.join("world.osm.pbf");
    let out = temp.join("asset");
    let mut nodes = Vec::new();
    let mut ways = Vec::new();
    for (id, bounds, tags) in RECTANGLES {
        ways.push(ring(&mut nodes, id, &rectangle(bounds)[..4], tags));
    }
    for (id, points) in DIAGONALS {
        ways.push(ring(&mut nodes, id, &points, TOWN));
    }
    write_pbf(&input, &[nodes, ways]);
    build_verified(&input, &out, Some(DATE), 512).expect("world asset");
    temp
});

static WORLD: LazyLock<BTreeMap<[u32; 2], AtomBlock>> =
    LazyLock::new(|| read_assets(&WORLD_ASSET.join("asset")));

#[test]
fn pack_frames_preserve_memberships_across_cell_spans_and_block_seams() {
    let mut split = BTreeMap::new();
    for (bytes, size) in encoded_blocks(&WORLD_ASSET.join("asset")) {
        let (areas, frames) = frame::open(&bytes, size).expect("open producer block");
        let ids = areas
            .iter()
            .map(|area| area.atom_source().1)
            .collect::<Vec<_>>();
        for frame in frames {
            let decoded =
                frame::decode_frame(frame.bytes, frame.decoded).expect("uncompress frame");
            split.insert(
                frame.key,
                AtomBlock::decode_geometry(&decoded, ids.clone(), CoordinateUse::Crossing)
                    .expect("read frame"),
            );
        }
    }
    for x in (-100_000..=100_000).step_by(3_901).chain([-1, 0, 1]) {
        for y in (-100_000..=100_000).step_by(3_907).chain([-1, 0, 1]) {
            let expected = lookup(&WORLD, f64::from(x) * 1e-7, f64::from(y) * 1e-7);
            let actual = split
                .get(&super::frame::frame_key(cell(x, y)))
                .and_then(|block| block.containing_areas(x, y))
                .into_iter()
                .flatten()
                .copied()
                .collect::<Vec<_>>();
            assert_eq!(actual, expected, "{x}, {y}");
        }
    }
}

#[test]
fn every_sample_gets_the_areas_its_source_polygons_cover() {
    let oracle = RECTANGLES
        .into_iter()
        .map(|(id, bounds, _)| (id, rectangle(bounds).to_vec()))
        .chain(DIAGONALS.map(|(id, points)| (id, points.to_vec())))
        .map(|(id, points)| (id, Polygon::new(LineString::from(points), Vec::new())))
        .collect::<Vec<_>>();
    let mut seed = 14_572u64;
    let mut next = || {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        (seed >> 32) as u32
    };
    for at in 0..2048 {
        let (x, y) = match at % 4 {
            0 => (
                f64::from(next() % 1601) / 10_000_000.0 - 0.00008,
                f64::from(next() % 140_001) / 10_000_000.0 - 0.007,
            ),
            1 => (
                f64::from(next() % 190_001) / 10_000_000.0 - 0.0095,
                f64::from(next() % 180_001) / 10_000_000.0 - 0.009,
            ),
            2 => (
                f64::from(next() % 260_001) / 10_000_000.0 + 0.010,
                f64::from(next() % 180_001) / 10_000_000.0 - 0.009,
            ),
            _ => (
                f64::from(next() % 260_001) / 10_000_000.0 + 0.010,
                f64::from(i32::try_from(next() % 3).expect("seam offset") - 1) / 10_000_000.0,
            ),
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
    let south = super::frame::frame_key(cell(fixed(0.025), -1));
    let north = super::frame::frame_key(cell(fixed(0.025), 0));
    assert_ne!(south, north);
    assert_eq!(lookup(&WORLD, 0.025, 0.0), [106, 107]);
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
    assert_eq!(west.representative().map(fixed), [-35_000, 0]);
}

#[test]
fn a_covered_hole_does_not_cut_through_a_second_outer_shell() {
    let temp = TempDir::new("atom-overlapping-shells");
    let output = temp.join("asset");
    let first = rectangle([-0.010, -0.009, 0.004, 0.009]);
    let second = rectangle([0.0, -0.008, 0.009, 0.008]);
    let hole = rectangle([-0.004, -0.003, 0.003, 0.003]);
    write_outlines(
        &output,
        vec![assembled(
            crate::record::ObjectType::Relation,
            201,
            TOWN,
            &[&first, &second],
            &[&hole],
        )],
        2_048,
    );
    let blocks = read_assets(&output);
    assert!(lookup(&blocks, -0.002, 0.0).is_empty());
    assert_eq!(lookup(&blocks, 0.001, 0.0), [201]);
    assert_eq!(lookup(&blocks, 0.002, 0.004), [201]);
    assert_eq!(lookup(&blocks, -0.004, 0.0), [201]);
}

#[test]
fn an_open_relation_is_omitted_even_when_it_has_a_closed_shell() {
    let temp = TempDir::new("atom-open-ring");
    let input = temp.join("areas.osm.pbf");
    let output = temp.join("asset");
    let write_relation = |path: &std::path::Path, tags: &[(&'static str, &'static str)]| {
        let mut nodes = vec![
            node(1, 0.0, 0.0, &[]),
            node(2, 0.0, 0.004, &[]),
            node(3, 0.004, 0.004, &[]),
            node(4, 0.004, 0.0, &[]),
        ];
        let closed = ring(
            &mut nodes,
            102,
            &rectangle([0.005, 0.005, 0.009, 0.009])[..4],
            &[],
        );
        let open = way(101, &[1, 2, 3, 4], &[]);
        let area = relation(201, &[(101, "outer"), (102, "outer")], tags);
        write_pbf(path, &[nodes, vec![open, closed, area]]);
    };
    write_relation(
        &input,
        &[
            ("name", "Informal region"),
            ("place", "region"),
            ("type", "boundary"),
        ],
    );
    build_verified(&input, &output, Some(DATE), 128).expect("produce an empty verified asset");
    let report: serde_json::Value = serde_json::from_slice(
        &fs::read(output.join(format!("{STEM}.report.json"))).expect("report file"),
    )
    .expect("producer report");
    assert_eq!(
        report["omitted"]["relation:201"],
        "unmatched boundary way endpoints (0.0000000, 0.0000000), (0.0000000, 0.0040000)"
    );
    assert_eq!(report["included_areas"], 0);
    assert_eq!(report["missing_major"], serde_json::json!({}));

    let official = temp.join("official.osm.pbf");
    write_relation(&official, WEST);
    let error = build(&official, &temp.join("official"), Some(DATE))
        .expect_err("an open official region fails the completeness gate");
    assert!(
        error
            .to_string()
            .contains("1 major source areas were omitted")
    );
}

#[test]
fn repaired_ring_is_reported_covers_both_lobes_and_rebuilds_identically() {
    let temp = TempDir::new("atom-repair");
    let first = temp.join("first");
    let second = temp.join("second");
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
    for output in [&first, &second] {
        write_outlines(
            output,
            vec![assembled(
                crate::record::ObjectType::Way,
                101,
                TOWN,
                &[&outline],
                &[],
            )],
            0,
        );
    }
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
    let blocks = read_assets(&first);
    let area = blocks
        .values()
        .flat_map(AtomBlock::areas)
        .next()
        .expect("repaired area row");
    assert_eq!(area.representative().map(fixed), [0, -15_000]);
    assert_eq!(lookup(&blocks, 0.0, -0.002), [101]);
    assert_eq!(lookup(&blocks, 0.0, 0.002), [101]);
    assert_eq!(lookup(&blocks, 0.002, 0.0), Vec::<i64>::new());
}

#[test]
fn named_linear_places_and_areas_without_geometry_ways_are_reported() {
    let temp = TempDir::new("atom-omissions");
    let input = temp.join("world.osm.pbf");
    let out = temp.join("asset");
    let mut nodes = Vec::new();
    let closed = ring(
        &mut nodes,
        101,
        &rectangle([-0.003, -0.003, 0.003, 0.003])[..4],
        &[],
    );
    let linear_place = relation(
        201,
        &[(101, "outer")],
        &[
            ("name", "Linear place"),
            ("place", "suburb"),
            ("type", "linestring"),
        ],
    );
    let no_geometry = relation(202, &[], TOWN);
    write_pbf(&input, &[nodes, vec![closed, linear_place, no_geometry]]);
    build(&input, &out, Some(DATE)).expect("asset with omitted relations");
    let report: serde_json::Value = serde_json::from_slice(
        &fs::read(out.join(format!("{STEM}.report.json"))).expect("report file"),
    )
    .expect("producer report");
    assert_eq!(
        report["omitted"],
        serde_json::json!({
            "relation:201": "explicitly linear relation has no area",
            "relation:202": "osmium requires direct member ways for a polygon relation",
        })
    );
    assert!(read_assets(&out).is_empty());
}

#[test]
fn reports_nested_geometry_members_without_changing_direct_geometry() {
    let temp = TempDir::new("atom-nested-relations");
    let flattened = temp.join("direct.osm.pbf");
    let input = temp.join("with-nested.osm.pbf");
    let direct = temp.join("direct");
    let out = temp.join("asset");
    let mut nodes = rectangle([-0.003, -0.003, 0.003, 0.003])[..4]
        .iter()
        .enumerate()
        .map(|(at, &(lon, lat))| node(1 + at as i64, lat, lon, &[]))
        .collect();
    let direct_shell = way(101, &[1, 2, 3, 4, 1], &[]);
    let closed = ring(
        &mut nodes,
        102,
        &rectangle([0.006, -0.003, 0.010, 0.003])[..4],
        &[],
    );
    let parent = relation(201, &[(101, "outer")], TOWN);
    let nested_only = relation(
        202,
        &[],
        &[
            ("name", "Nested place"),
            ("place", "town"),
            ("type", "boundary"),
        ],
    );
    let child = relation(301, &[(102, "outer")], WEST);
    let blocks = [
        nodes,
        vec![direct_shell, closed, parent, nested_only, child],
    ];
    write_pbf(&flattened, &blocks);
    write_pbf_with_relation_members(
        &input,
        &blocks,
        &[
            (
                201,
                &[
                    (301, "outer"),
                    (303, ""),
                    (302, "inner"),
                    (301, "outer"),
                    (304, "subarea"),
                    (305, "label"),
                    (306, "admin_centre"),
                ],
            ),
            (202, &[(301, "outer")]),
        ],
    );
    build(&flattened, &direct, Some(DATE)).expect("asset from direct members");
    build(&input, &out, Some(DATE)).expect("asset from relation with nested members");
    let report: serde_json::Value = serde_json::from_slice(
        &fs::read(out.join(format!("{STEM}.report.json"))).expect("report file"),
    )
    .expect("producer report");
    assert_eq!(
        report["repairs"],
        serde_json::json!({
            "relation:201": [
                "ignored nested geometry member relation:301",
                "ignored nested geometry member relation:302",
                "ignored nested geometry member relation:303",
            ],
            "relation:202": ["ignored nested geometry member relation:301"],
        })
    );
    assert_eq!(
        report["omitted"],
        serde_json::json!({"relation:202": "osmium requires direct member ways for a polygon relation"})
    );
    for name in [format!("{STEM}.index"), super::part_name(STEM, 0)] {
        assert_eq!(
            fs::read(direct.join(&name)).expect("asset from direct members"),
            fs::read(out.join(&name)).expect("asset from relation with nested members"),
        );
    }
    let blocks = read_assets(&out);
    assert_eq!(lookup(&blocks, 0.0, 0.0), [201]);
    assert_eq!(lookup(&blocks, 0.008, 0.0), [301]);
}

#[test]
fn an_official_collection_covers_its_member_relations() {
    let temp = TempDir::new("atom-admin-collection");
    let input = temp.join("areas.osm.pbf");
    let output = temp.join("asset");
    let mut nodes = Vec::new();
    let left = ring(
        &mut nodes,
        101,
        &rectangle([-0.008, -0.004, 0.0, 0.004])[..4],
        &[],
    );
    let hole = ring(
        &mut nodes,
        102,
        &rectangle([-0.006, -0.002, -0.004, 0.002])[..4],
        &[],
    );
    let right = ring(
        &mut nodes,
        103,
        &rectangle([0.0, -0.004, 0.008, 0.004])[..4],
        &[],
    );
    let child = relation(201, &[(101, "outer"), (102, "inner")], TOWN);
    let untyped = relation(
        202,
        &[(103, "outer")],
        &[
            ("name", "East town"),
            ("boundary", "administrative"),
            ("admin_level", "8"),
        ],
    );
    let intermediate = relation(203, &[], TOWN);
    let parent = relation(204, &[], WEST);
    write_pbf_with_relation_members(
        &input,
        &[
            nodes,
            vec![left, hole, right, child, untyped, intermediate, parent],
        ],
        &[
            (203, &[(202, ""), (204, "subarea")]),
            (204, &[(201, "outer"), (203, "subarea")]),
        ],
    );

    build_verified(&input, &output, Some(DATE), 128).expect("official collection asset");
    let blocks = read_assets(&output);
    assert!(lookup(&blocks, -0.007, 0.0).contains(&204));
    assert!(lookup(&blocks, 0.005, 0.0).contains(&204));
    assert!(!lookup(&blocks, -0.005, 0.0).contains(&204));
}

#[test]
fn overlap_keeps_both_areas_at_the_same_level() {
    let [x, y] = [-0.0015, 0.001].map(fixed);
    let block = &WORLD[&block_of(cell(x, y))];
    let areas = block.containing_areas(x, y).expect("point in world block");
    let layers = areas
        .iter()
        .filter(|area| [104, 105].contains(&area.atom_source().1))
        .map(|area| (area.atom_source().1, area.layer()))
        .collect::<Vec<_>>();
    assert_eq!(
        layers,
        [
            (104, crate::record::PlaceLayer::District),
            (105, crate::record::PlaceLayer::District)
        ]
    );
}

#[test]
fn informal_place_outlines_keep_the_official_region_slot() {
    use crate::record::PlaceLayer;

    let temp = TempDir::new("atom-informal-region");
    let input = temp.join("areas.osm.pbf");
    let output = temp.join("asset");
    let mut nodes = Vec::new();
    let sources = [
        (WEST, 0.008, PlaceLayer::Region),
        (
            &[("name", "Informal region"), ("place", "region")],
            0.005,
            PlaceLayer::Place,
        ),
        (
            &[("name", "Estate"), ("place", "locality")],
            0.003,
            PlaceLayer::Place,
        ),
        (
            &[("name", "City"), ("place", "city")],
            0.001,
            PlaceLayer::Locality,
        ),
    ];
    let ways = sources
        .iter()
        .enumerate()
        .map(|(index, &(tags, width, _))| {
            ring(
                &mut nodes,
                101 + i64::try_from(index).expect("way index"),
                &rectangle([-width, -width, width, width])[..4],
                tags,
            )
        })
        .collect::<Vec<_>>();
    write_pbf(&input, &[nodes, ways]);
    build(&input, &output, Some(DATE)).expect("area asset");
    let blocks = read_assets(&output);
    let areas = blocks[&block_of(cell(0, 0))]
        .containing_areas(0, 0)
        .expect("overlapping outlines");
    let layers = areas.iter().map(|area| area.layer()).collect::<Vec<_>>();
    assert_eq!(
        layers,
        sources.iter().map(|&(_, _, tier)| tier).collect::<Vec<_>>()
    );
    assert_eq!(
        areas
            .iter()
            .filter(|area| area.layer() == PlaceLayer::Region)
            .map(|area| area.atom_names().0)
            .collect::<Vec<_>>(),
        ["West"]
    );
}

#[cfg(unix)]
#[test]
fn a_late_index_collision_keeps_the_existing_file_and_allows_retry() {
    use crate::error::Error;
    use std::{io::ErrorKind, os::unix::fs::symlink, path::Path};

    let temp = TempDir::new("atom-publish-collision");
    let input = temp.join("world.osm.pbf");
    let output = temp.join("release");
    fs::create_dir(&output).expect("create release directory");
    let index = output.join(format!("{STEM}.index"));
    let target = Path::new("other-run.index");
    symlink(target, &index).expect("reserve the index name");
    let mut nodes = Vec::new();
    let boundary = ring(
        &mut nodes,
        1,
        &rectangle([0.001, 0.001, 0.003, 0.003])[..4],
        TOWN,
    );
    write_pbf(&input, &[nodes, vec![boundary]]);

    let error = build(&input, &output, Some(DATE)).expect_err("index name already exists");
    assert!(matches!(
        error,
        Error::IoPath { action: "failed to publish", path, source }
            if path == index && source.kind() == ErrorKind::AlreadyExists
    ));
    assert_eq!(fs::read_link(&index).expect("existing index link"), target);
    let names = fs::read_dir(&output)
        .expect("release directory")
        .map(|entry| entry.expect("release entry").file_name())
        .collect::<Vec<_>>();
    assert_eq!(names, [index.file_name().expect("index name")]);

    fs::remove_file(&index).expect("release the test's index name");
    build(&input, &output, Some(DATE)).expect("retry the asset build");
    assert_eq!(read_assets(&output).len(), 1);
}

static COMPLETE_RELEASE: LazyLock<TempDir> = LazyLock::new(|| {
    let temp = TempDir::new("atom-complete-release");
    let input = temp.join("world.osm.pbf");
    let mut nodes = Vec::new();
    let outline = ring(
        &mut nodes,
        201,
        &rectangle([0.001, 0.001, 0.003, 0.003])[..4],
        TOWN,
    );
    write_pbf(&input, &[nodes, vec![outline]]);
    build(&input, &temp.join("release"), Some(DATE)).expect("complete reference release");
    temp
});

#[test]
fn a_build_resumes_after_publishing_checksums_but_before_publishing_the_index() {
    let partial = TempDir::new("atom-interrupted-release");
    let original = COMPLETE_RELEASE.join("release");
    let files = [
        "SHA256SUMS".to_string(),
        format!("{STEM}.data.000"),
        format!("{STEM}.report.json"),
        format!("{STEM}.index"),
    ];
    for completed in 1..files.len() {
        let output = partial.join(completed.to_string());
        fs::create_dir(&output).expect("create interrupted release directory");
        for name in &files[..completed] {
            fs::copy(original.join(name), output.join(name)).expect("keep a published file");
        }
        let diagnostic = output.join(format!("{STEM}.rejected-earlier.report.json"));
        fs::write(&diagnostic, b"earlier diagnostic").expect("retain an earlier diagnostic");

        build(&COMPLETE_RELEASE.join("world.osm.pbf"), &output, Some(DATE))
            .expect("resume a matching interrupted release");
        for name in &files {
            assert_eq!(
                fs::read(output.join(name)).expect("resumed output"),
                fs::read(original.join(name)).expect("reference output"),
                "{name} starting with {completed} completed files"
            );
        }
        assert_eq!(
            fs::read(diagnostic).expect("earlier diagnostic"),
            b"earlier diagnostic"
        );
    }
}

#[test]
fn a_recovery_keeps_an_unrelated_report_and_refuses_to_publish_the_index() {
    let output = TempDir::new("atom-interrupted-release-conflict");
    fs::copy(
        COMPLETE_RELEASE.join("release/SHA256SUMS"),
        output.join("SHA256SUMS"),
    )
    .expect("keep the published checksums");
    let report = output.join(format!("{STEM}.report.json"));
    fs::write(&report, b"unrelated report").expect("write the unrelated report");

    let error = build(&COMPLETE_RELEASE.join("world.osm.pbf"), &output, Some(DATE))
        .expect_err("refuse to reuse an unrelated report");
    assert_eq!(
        error.to_string(),
        format!(
            "{} already exists. Use a new output directory",
            report.display()
        )
    );
    assert_eq!(
        fs::read(&report).expect("unrelated report"),
        b"unrelated report"
    );
    assert!(!output.join(format!("{STEM}.index")).exists());
}

#[cfg(unix)]
#[test]
fn a_recovery_never_reuses_a_symlink_to_a_matching_part() {
    let output = TempDir::new("atom-interrupted-release-symlink");
    let original = COMPLETE_RELEASE.join("release");
    fs::copy(original.join("SHA256SUMS"), output.join("SHA256SUMS"))
        .expect("keep the published checksums");
    let part_name = format!("{STEM}.data.000");
    let destination = output.join(&part_name);
    let target = original.join(part_name);
    std::os::unix::fs::symlink(&target, &destination).expect("reserve the part name with a link");

    let error = build(&COMPLETE_RELEASE.join("world.osm.pbf"), &output, Some(DATE))
        .expect_err("refuse to reuse a symlink");
    assert_eq!(
        error.to_string(),
        format!(
            "{} already exists. Use a new output directory",
            destination.display()
        )
    );
    assert_eq!(
        fs::read_link(destination).expect("original symlink"),
        target
    );
    assert!(!output.join(format!("{STEM}.index")).exists());
}

#[test]
fn a_retraced_segment_is_outside_the_repaired_area() {
    let temp = TempDir::new("atom-retraced-ring");
    let output = temp.join("release");
    let [lon, lat] = [-47.2504568, -47.1002504];
    let tags = &[("name", "Annex"), ("place", "suburb")];
    let west = lon - 0.00004;
    let east = lon - 0.00001;
    let south = lat - 0.00003;
    let north = lat + 0.00003;
    let ring = [
        (lon + 0.00002, lat),
        (east, lat),
        (east, north),
        (west, north),
        (west, south),
        (east, south),
        (east, lat),
        (lon + 0.00001, lat),
        (lon + 0.00002, lat),
    ];
    write_outlines(
        &output,
        vec![assembled(
            crate::record::ObjectType::Way,
            10,
            tags,
            &[&ring],
            &[],
        )],
        1,
    );
    let report: serde_json::Value = serde_json::from_slice(
        &fs::read(output.join(format!("{STEM}.report.json"))).expect("producer report file"),
    )
    .expect("producer report");
    assert_eq!(
        report["repairs"]["way:10"],
        serde_json::json!(["removed retraced ring segments"])
    );
    assert_eq!(report["verification"]["global"]["checked"], 1);
    assert_eq!(report["verification"]["global"]["mismatched"], 0);
    let blocks = read_assets(&output);
    assert_eq!(lookup(&blocks, (west + east) / 2.0, lat), [10]);
    assert_eq!(lookup(&blocks, east, lat), [10]);
    assert!(lookup(&blocks, lon, lat).is_empty());
}

#[test]
fn areas_build_lists_checksums_for_the_release_files() {
    use ring::digest::{Context as Sha256, SHA256};

    use crate::pinned;

    let temp = TempDir::new("areas-release");
    let input = temp.join("planet.osm.pbf");
    let output = temp.join("release");
    write_pbf(
        &input,
        &[
            vec![
                node(1, 0.0, 0.0, &[]),
                node(2, 0.0, 0.004, &[]),
                node(3, 0.004, 0.0, &[]),
            ],
            vec![way(
                10,
                &[1, 2, 3, 1],
                &[("name", "Annex"), ("place", "suburb")],
            )],
        ],
    );
    build(&input, &output, Some("2026-10-26")).expect("produce release");
    let line = |extension| {
        let name = format!("admin-areas-2026-10-26.{extension}");
        let mut sha = Sha256::new(&SHA256);
        sha.update(&fs::read(output.join(&name)).expect("asset"));
        format!("{}  {name}\n", pinned::hex(sha))
    };
    assert_eq!(
        fs::read_to_string(output.join("SHA256SUMS")).expect("release checksums"),
        line("data.000") + &line("index") + &line("report.json"),
    );
}

const MUNICIPALITY: &[(&str, &str)] = &[
    ("name", "Ashby"),
    ("boundary", "administrative"),
    ("admin_level", "8"),
];
const QUARTER: &[(&str, &str)] = &[
    ("name", "Mill End"),
    ("boundary", "administrative"),
    ("admin_level", "9"),
];

fn asset_with_houses(
    temp: &TempDir,
    town: &'static str,
    before: Option<&str>,
) -> crate::error::Result<(serde_json::Value, Vec<Option<TownClaim>>)> {
    let input = temp.join("world.osm.pbf");
    let output = temp.join(town);
    let continuity = temp.join(format!("{town}.json"));
    if let Some(before) = before {
        fs::write(&continuity, before).expect("continuity file");
    }
    let mut nodes = Vec::new();
    let ways = [
        (101, [-0.008, -0.007, 0.008, 0.007], COUNTRY),
        (102, [-0.007, -0.006, 0.007, 0.006], WEST),
        (103, [-0.005, -0.005, 0.005, 0.005], MUNICIPALITY),
        (104, [-0.003, -0.003, 0.003, 0.003], QUARTER),
    ]
    .map(|(id, bounds, tags)| ring(&mut nodes, id, &rectangle(bounds)[..4], tags));
    nodes.push(node(
        9_000,
        0.001,
        0.001,
        &[("place", "village"), ("name", "Mill End")],
    ));
    nodes.extend((9_001..9_004).map(|id| {
        let tags = [("addr:housenumber", "4"), ("addr:city", town)];
        node(id, 0.0, 0.0, &tags)
    }));
    write_pbf(&input, &[nodes, ways.into()]);
    build_from(
        &input,
        &output,
        Some(DATE),
        0,
        None,
        before.is_some().then_some(continuity.as_path()),
    )?;
    let report = fs::read(output.join(format!("{STEM}.report.json"))).expect("report");
    let blocks = read_assets(&output);
    let areas = blocks[&block_of(cell(0, 0))]
        .containing_areas(0, 0)
        .expect("nested outlines");
    let claims = areas.iter().map(|area| area.chain_area().town).collect();
    Ok((serde_json::from_slice(&report)?, claims))
}

#[test]
fn houses_that_state_the_municipality_make_its_level_the_town_level() {
    let temp = TempDir::new("atom-town-level");
    let level = Some(TownClaim::AddressLevel);
    let village = town_rank("village").map(TownClaim::Settlement);

    let (report, claims) = asset_with_houses(&temp, "Ashby", None).expect("asset");
    assert_eq!(report["towns"]["ZZ"]["address_level"], 8);
    assert_eq!(report["towns"]["ZZ"]["houses"], 3);
    assert_eq!(report["countries_with_few_houses"], json!(["ZZ"]));
    assert_eq!(claims, [None, None, level, village]);

    let (report, claims) = asset_with_houses(&temp, "Mill End", None).expect("asset");
    assert_eq!(report["towns"]["ZZ"]["address_level"], json!(null));
    assert_eq!(report["towns"]["ZZ"]["usual_level"], 9);
    assert_eq!(claims, [None, None, None, village]);

    let (report, _) = asset_with_houses(&temp, "Elsewhere", None).expect("asset");
    assert_eq!(report["towns"]["ZZ"]["houses"], 0);
}

#[test]
fn a_town_level_that_changed_since_the_previous_asset_needs_a_review() {
    let temp = TempDir::new("atom-town-review");
    let before = |level: &str| format!(r#"{{"before":{{}},"address_levels":{{"ZZ":{level}}}}}"#);
    let refused = asset_with_houses(&temp, "Ashby", Some(&before("null")));
    let message = refused.expect_err("a changed level").to_string();
    assert!(
        message.contains("the town level changed in ZZ"),
        "{message}"
    );
    asset_with_houses(&temp, "Mill End", Some(&before("null"))).expect("an unchanged choice");
}

#[test]
fn the_report_counts_the_chains_with_more_areas_than_tiers() {
    let temp = TempDir::new("atom-long-chain");
    let chains = |areas: usize| {
        let input = temp.join(format!("{areas}.osm.pbf"));
        let output = temp.join(areas.to_string());
        let mut nodes = Vec::new();
        let country = rectangle([-0.02, -0.02, 0.02, 0.02]);
        let mut ways = vec![ring(&mut nodes, 101, &country[..4], COUNTRY)];
        for area in 0..areas {
            let half = 0.018 - 0.002 * area as f64;
            let square = rectangle([-half, -half, half, half]);
            let id = 102 + area as i64;
            ways.push(ring(&mut nodes, id, &square[..4], QUARTER));
        }
        write_pbf(&input, &[nodes, ways]);
        build_from(&input, &output, Some(DATE), 0, None, None).expect("asset");
        let report = fs::read(output.join(format!("{STEM}.report.json"))).expect("report");
        let report: serde_json::Value = serde_json::from_slice(&report).expect("JSON");
        report["named_chains"].clone()
    };
    assert_eq!(chains(5)["chains_with_an_unnamed_area"], 0);
    let long = chains(6);
    assert!(long["chains_with_an_unnamed_area"].as_u64() > Some(0));
    assert_eq!(long["misordered_chains"], 0);
    assert_eq!(long["inversions"], json!([]));
}

#[test]
fn a_region_level_area_inside_a_district_is_not_named_around_it() {
    let temp = TempDir::new("atom-chain-check");
    let input = temp.join("world.osm.pbf");
    let out = temp.join("asset");
    let district = &[
        ("name", "District"),
        ("boundary", "administrative"),
        ("admin_level", "6"),
    ];
    let mut nodes = Vec::new();
    let ways = [
        (101, [-0.008, -0.007, 0.008, 0.007], COUNTRY),
        (102, [-0.007, -0.006, 0.007, 0.006], district),
        (103, [-0.003, -0.003, 0.003, 0.003], EAST),
    ]
    .map(|(id, bounds, tags)| ring(&mut nodes, id, &rectangle(bounds)[..4], tags));
    write_pbf(&input, &[nodes, ways.into()]);
    build(&input, &out, Some(DATE)).expect("asset");
    let report: serde_json::Value = serde_json::from_slice(
        &fs::read(out.join(format!("{STEM}.report.json"))).expect("report file"),
    )
    .expect("producer report");
    let named = &report["named_chains"];
    assert!(named["chains"].as_u64() > Some(0), "{named}");
    assert_eq!(named["misordered_chains"], 0);
    assert_eq!(named["inversions"], serde_json::json!([]));
}
