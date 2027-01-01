use std::{
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    process::Command,
    sync::{Arc, LazyLock, Mutex},
    thread::{self, JoinHandle},
};

use crate::{
    builder::{
        BuildOsmOptions,
        addresses::{Coverage, openaddresses::Collection},
        build_osm_pack,
        report::BuilderReport,
        resume::{self, FORMAT_VERSION, Leftover},
    },
    pack::{self, Reader},
    search::{AddressGeocodeOptions, TextSearcher},
    test_support::TempDir,
};

use super::{
    super::{
        FAIL_BEFORE_CHECKPOINT, Step,
        footprint::Footprint,
        test_pbf::{TestElement, node, relation, way, write_pbf, write_pbf_with_bounds},
    },
    *,
};

const DATE: &str = "2026-10-26";
const RELEASE: &str = "admin-areas-2026-10-26";
const RELEASE_TAG: &str = "admin-areas-2026-10-26-r4";
const INDEX_NAME: &str = "admin-areas-2026-10-26.index";

fn read_index(directory: &Path) -> Index {
    serde_json::from_reader(fs::File::open(directory.join(INDEX_NAME)).expect("index"))
        .expect("read index")
}

fn pin(directory: &Path) -> Pin {
    let index = fs::read(directory.join(INDEX_NAME)).expect("fixture index");
    let mut sha = Sha256::new(&SHA256);
    sha.update(&index);
    Pin {
        release: RELEASE_TAG.to_owned(),
        stem: RELEASE.to_owned(),
        parts: read_index(directory).parts,
        index_sha: pinned::hex(sha),
        index_bytes: index.len() as u64,
        release_base: "http://127.0.0.1:0".into(),
    }
}

fn install_asset(asset: &Path, pack: &Path) -> Pin {
    let pin = pin(asset);
    let cache = pack.join(CACHE);
    fs::create_dir_all(&cache).expect("asset cache");
    let files = std::iter::once(pin.index_name())
        .chain((0..pin.parts.len()).map(|part| part_name(RELEASE, part)));
    for file in files {
        fs::copy(asset.join(&file), cache.join(&file)).expect("install offline asset");
    }
    pin
}

fn build_fixture_asset(inputs: &[PathBuf], fixture: &Path, layout: Layout) -> PathBuf {
    let source = fixture.join("asset-source.osm.pbf");
    if inputs.is_empty() {
        write_pbf(&source, &[]);
    } else {
        let sorted = Command::new("osmium")
            .args(["sort", "--no-progress", "-o"])
            .arg(&source)
            .args(inputs)
            .output()
            .expect("start osmium to sort the asset fixture");
        assert!(
            sorted.status.success(),
            "sort the asset fixture: {}",
            String::from_utf8_lossy(&sorted.stderr)
        );
    }
    let asset = fixture.join("asset");
    build_with_options(&source, &asset, DATE, layout, None, None).expect("produce fixture asset");
    asset
}

pub(crate) fn test_options(mut options: BuildOsmOptions, inputs: &[PathBuf]) -> BuildOsmOptions {
    let cache = options.pack.join(CACHE);
    options.admin_areas = if cache.join(INDEX_NAME).is_file() {
        pin(&cache)
    } else {
        let fixture = TempDir::new("admin-areas-input");
        let asset = build_fixture_asset(inputs, &fixture, Layout::default());
        install_asset(&asset, &options.pack)
    };
    options
}

pub(in super::super) fn load_fixture(
    blocks: &[Vec<TestElement>],
    points: &[[f64; 2]],
) -> super::super::boundary::BoundarySet {
    let dir = TempDir::new("boundary-asset");
    let input = dir.join("world.osm.pbf");
    write_pbf(&input, blocks);
    let options = test_options(
        BuildOsmOptions {
            pack: dir.join("pack"),
            ..BuildOsmOptions::default()
        },
        &[input],
    );
    let footprint =
        footprint_from_cells(points.iter().map(|&[lon, lat]| Footprint::cell(lon, lat)));
    let loaded = load(
        &options.pack.join(CACHE),
        &[footprint],
        &Footprint::default(),
        &options.admin_areas,
        &MemoryBudget::unlimited(),
        &Progress::new(options.observer, options.cancel),
        false,
    )
    .expect("read offline fixture asset");
    assert_eq!(loaded.transferred, 0);
    loaded.boundaries
}

pub(crate) fn build_with_test_areas(options: &BuildOsmOptions) -> Result<BuilderReport> {
    build_osm_pack(&test_options(options.clone(), &options.inputs))
}

struct World {
    _directory: TempDir,
    planet: PathBuf,
    extract: PathBuf,
    asset: PathBuf,
    collection: PathBuf,
    footprint: Footprint,
    world_footprint: Footprint,
}

fn footprint_from_cells(cells: impl IntoIterator<Item = u32>) -> Footprint {
    let mut footprint = Footprint::default();
    let mut memory = Reservation::empty(&MemoryBudget::unlimited());
    footprint
        .extend_tracked(cells, &mut memory, false)
        .expect("record fixture cells");
    footprint
}

fn fixture_footprint(blocks: &[Vec<TestElement>]) -> Footprint {
    footprint_from_cells(blocks.iter().flatten().filter_map(|element| match element {
        TestElement::Node { lon, lat, .. } => Some(Footprint::cell(*lon, *lat)),
        _ => None,
    }))
}

static WORLD: LazyLock<World> = LazyLock::new(|| {
    let directory = TempDir::new("admin-areas-world");
    let planet = directory.join("world.osm.pbf");
    let extract = directory.join("region.osm.pbf");
    let rings = [
        (10, -90.0, 38.0, -87.0, 44.0),
        (20, -89.0, 39.0, -87.0, 41.0),
        (30, -88.2, 39.8, -87.8, 40.2),
        (40, -89.0, 41.0, -87.0, 43.0),
        (50, 100.0, 60.0, 101.0, 61.0),
        (70, -87.0, 39.5, -85.0, 40.5),
    ];
    let county = [
        ("boundary", "administrative"),
        ("admin_level", "6"),
        ("name", "Test County"),
    ];
    let mut blocks = vec![
        vec![node(
            1,
            40.0,
            -88.0,
            &[("addr:street", "Main Street"), ("addr:housenumber", "10")],
        )],
        Vec::new(),
        Vec::new(),
    ];
    for (id, west, south, east, north) in rings {
        blocks[0].extend([
            node(id, south, west, &[]),
            node(id + 1, south, east, &[]),
            node(id + 2, north, east, &[]),
            node(id + 3, north, west, &[]),
        ]);
        if id == 30 {
            blocks[1].push(way(id, &[id, id + 1, id + 2, id + 3, id], &county));
        } else if id == 50 {
            blocks[1].push(way(
                id,
                &[id, id + 1, id + 2, id + 3, id],
                &[("name", "Distant Annex"), ("place", "suburb")],
            ));
        } else {
            blocks[1].extend([
                way(id, &[id, id + 1], &[]),
                way(id + 1, &[id + 1, id + 2, id + 3, id], &[]),
            ]);
        }
    }
    blocks[2].extend([
        relation(
            100,
            &[(10, "outer"), (11, "outer")],
            &[
                ("boundary", "administrative"),
                ("admin_level", "2"),
                ("name", "United States"),
                ("ISO3166-1:alpha2", "US"),
            ],
        ),
        relation(
            200,
            &[(20, "outer"), (21, "outer")],
            &[
                ("boundary", "administrative"),
                ("admin_level", "4"),
                ("name", "Illinois"),
                ("ISO3166-2", "US-IL"),
            ],
        ),
        relation(
            300,
            &[(40, "outer"), (41, "outer")],
            &[
                ("boundary", "administrative"),
                ("admin_level", "4"),
                ("name", "Wisconsin"),
                ("ISO3166-2", "US-WI"),
            ],
        ),
        relation(
            400,
            &[(70, "outer"), (71, "outer")],
            &[
                ("boundary", "administrative"),
                ("admin_level", "4"),
                ("name", "Foreign Province"),
                ("ISO3166-2", "CA-ON"),
            ],
        ),
    ]);
    write_pbf(&planet, &blocks);
    let world_footprint = fixture_footprint(&blocks);
    blocks[0].retain(
        |element| matches!(element, TestElement::Node { id: 1 | 10..=11 | 20..=21 | 30..=33, .. }),
    );
    blocks[1].retain(|element| {
        matches!(
            element,
            TestElement::Way {
                id: 10 | 20 | 30,
                ..
            }
        )
    });
    blocks[2].retain(|element| matches!(element, TestElement::Relation { id: 100 | 200, .. }));
    blocks[0].extend([node(60, 40.99, -88.02, &[]), node(61, 41.01, -88.02, &[])]);
    blocks[1].push(way(
        60,
        &[60, 61],
        &[("highway", "residential"), ("name", "Border Road")],
    ));
    blocks[0].extend([node(80, 40.1, -87.01, &[]), node(81, 40.1, -86.99, &[])]);
    blocks[1].push(way(
        80,
        &[80, 81],
        &[("highway", "residential"), ("name", "Crossing Road")],
    ));
    write_pbf(&extract, &blocks);
    let footprint = fixture_footprint(&blocks);
    let asset = build_fixture_asset(std::slice::from_ref(&planet), &directory, Layout::default());
    let collection = directory.join("collection.zip");
    let sources: [(u32, &str, &[[f64; 2]]); 5] = [
        (1, "us/il/county", &[[-88.01, 40.0]]),
        (2, "us/wi/county", &[[-88.02, 41.005]]),
        (3, "ca/on/province", &[[-86.995, 40.1]]),
        (4, "us/countrywide", &[[-87.5, 39.5]]),
        (
            5,
            "ca/countrywide",
            &[[-88.01, 40.0], [-88.0, 40.05], [-87.9, 40.1], [-86.0, 40.0]],
        ),
    ];
    write_collection(&collection, &sources);
    World {
        _directory: directory,
        planet,
        extract,
        asset,
        collection,
        footprint,
        world_footprint,
    }
});

fn write_collection(collection: &Path, sources: &[(u32, &str, &[[f64; 2]])]) {
    let mut zip = zip::ZipWriter::new(fs::File::create(collection).expect("collection"));
    for &(id, source, points) in sources {
        let name = format!("{source}.geojson");
        let options = zip::write::SimpleFileOptions::default();
        zip.start_file(&name, options).expect("entry");
        for (number, point) in (20..).zip(points) {
            writeln!(
                zip,
                "{}",
                serde_json::json!({
                    "type": "Feature",
                    "properties": { "number": number.to_string(), "street": "Oak Street" },
                    "geometry": { "type": "Point", "coordinates": point },
                })
            )
            .expect("source");
        }
        zip.start_file(format!("{name}.meta"), options)
            .expect("metadata entry");
        write!(
            zip,
            "{}",
            serde_json::json!({
                "id": id, "source_name": source, "layer": "addresses", "name": "county",
            })
        )
        .expect("metadata");
    }
    zip.finish().expect("collection saved");
}

struct RegionalPack {
    _directory: TempDir,
    pack: PathBuf,
    report: BuilderReport,
}

static REGION: LazyLock<RegionalPack> = LazyLock::new(|| {
    let directory = TempDir::new("admin-areas-offline");
    let pack = directory.join("pack");
    let pin = install_asset(&WORLD.asset, &pack);
    let report = build_osm_pack(&BuildOsmOptions {
        addresses: Some(Arc::new(Collection::new(
            &WORLD.collection,
            covering(&["US-IL"]),
        ))),
        ..regional_options(pack.clone(), pin)
    })
    .expect("build cut extract");
    RegionalPack {
        _directory: directory,
        pack,
        report,
    }
});

fn covering(codes: &[&str]) -> Coverage {
    Coverage::named(codes.iter().map(ToString::to_string))
}

fn regional_options(pack: PathBuf, pin: Pin) -> BuildOsmOptions {
    BuildOsmOptions {
        inputs: vec![WORLD.extract.clone()],
        pack,
        admin_areas: pin,
        ..BuildOsmOptions::default()
    }
}

#[test]
fn a_cut_area_keeps_its_context() {
    let reader = Reader::open(&REGION.pack).expect("reader");
    let hit = TextSearcher::open(&REGION.pack)
        .expect("searcher")
        .geocode_address(&AddressGeocodeOptions {
            address: "10 Main Street".into(),
            locality: None,
            region: None,
            postcode: None,
            countries: Vec::new(),
            layer: None,
            limit: 1,
        })
        .expect("geocode")
        .expect("address")
        .hit;
    assert_eq!(hit.record.id, "osm:node:1");
    let context = reader
        .boundary_context(hit.record_id)
        .expect("context")
        .expect("admin context");
    let areas = context
        .admin_context
        .entries()
        .iter()
        .map(|area| {
            let record = reader.record_summary(area.record_id).expect("area record");
            (record.layer, record.id, record.name)
        })
        .collect::<Vec<_>>();
    assert_eq!(
        areas,
        [
            (
                "country".into(),
                "osm:relation:100".into(),
                "United States".into()
            ),
            (
                "region".into(),
                "osm:relation:200".into(),
                "Illinois".into()
            ),
            ("district".into(), "osm:way:30".into(), "Test County".into()),
        ]
    );
}

#[test]
fn verifying_a_pack_reads_every_chain_it_holds() {
    let report = Reader::open(&REGION.pack)
        .expect("reader")
        .verify()
        .expect("verified Pack");
    assert!(report.chains > 0);
    assert_eq!(report.misordered_chains, 0);
    assert_eq!(report.chains_with_an_unnamed_area, 0);
    assert_eq!(report.inversions, []);
}

#[test]
fn a_pack_cut_through_two_crossing_areas_is_valid() {
    let directory = TempDir::new("crossing-areas");
    let admin = |level, name| {
        [
            ("boundary", "administrative"),
            ("admin_level", level),
            ("name", name),
        ]
    };
    let mut country = admin("2", "Country").to_vec();
    country.push(("ISO3166-1:alpha2", "ZY"));
    let (mut nodes, mut ways) = (Vec::new(), Vec::new());
    for (id, tags, [west, south, east, north]) in [
        (10, country, [-1.0, -1.0, 31.0, 3.0]),
        (20, admin("6", "West").to_vec(), [0.0, 0.0, 20.0, 2.0]),
        (30, admin("8", "East").to_vec(), [14.0, 0.0, 30.0, 2.0]),
    ] {
        let corners = [(south, west), (south, east), (north, east), (north, west)];
        nodes.extend(
            (id..)
                .zip(corners)
                .map(|(id, (lat, lon))| node(id, lat, lon, &[])),
        );
        ways.push(way(id, &[id, id + 1, id + 2, id + 3, id], &tags));
    }
    nodes.push(node(40, 1.0, 29.0, &[("place", "town"), ("name", "East")]));
    let house = |id, lon| {
        let tags = [("addr:street", "Mill Lane"), ("addr:housenumber", "4")];
        node(id, 1.0, lon, &tags)
    };
    nodes.extend([house(41, 19.9), house(42, 20.1)]);
    let planet = directory.join("world.osm.pbf");
    write_pbf(&planet, &[nodes, ways]);
    let extract = directory.join("extract.osm.pbf");
    write_pbf(&extract, &[vec![house(41, 19.9), house(42, 20.1)]]);
    let asset = build_fixture_asset(&[planet], &directory, Layout::default());
    let pack = directory.join("pack");
    let admin_areas = install_asset(&asset, &pack);
    build_osm_pack(&BuildOsmOptions {
        inputs: vec![extract],
        pack: pack.clone(),
        admin_areas,
        ..BuildOsmOptions::default()
    })
    .expect("a Pack of the crossing");
    let report = Reader::open(&pack)
        .expect("reader")
        .verify()
        .expect("verified Pack");
    assert_eq!(report.misordered_chains, 0);
    assert_eq!(
        report.inversions.len(),
        1,
        "the cut shows West only inside East"
    );
}

#[test]
fn openaddresses_does_not_select_a_neighbour_across_the_border() {
    assert_eq!(
        REGION
            .report
            .imports
            .iter()
            .map(|source| (source.dataset.as_str(), source.accepted))
            .collect::<Vec<_>>(),
        [
            ("openaddresses:us/countrywide", 1),
            ("openaddresses:us/il/county", 1)
        ],
    );
}

#[test]
fn a_build_covering_a_whole_country_takes_its_countrywide_and_every_subdivision() {
    let directory = TempDir::new("admin-areas-whole-country");
    let pack = directory.join("pack");
    let pin = install_asset(&WORLD.asset, &pack);
    let report = build_osm_pack(&BuildOsmOptions {
        inputs: vec![WORLD.planet.clone()],
        addresses: Some(Arc::new(Collection::new(
            &WORLD.collection,
            covering(&["US"]),
        ))),
        ..regional_options(pack, pin)
    })
    .expect("build the whole country");
    assert_eq!(
        report
            .imports
            .iter()
            .map(|source| (source.dataset.as_str(), source.accepted))
            .collect::<Vec<_>>(),
        [
            ("openaddresses:us/countrywide", 1),
            ("openaddresses:us/il/county", 1),
            ("openaddresses:us/wi/county", 1)
        ],
        "Wisconsin too, though no node lies near its interior point"
    );
}

#[test]
fn a_source_keeps_its_rows_inside_the_area_however_many_rows_before_them_lie_outside() {
    let directory = TempDir::new("admin-areas-province");
    let pack = directory.join("pack");
    let pin = install_asset(&WORLD.asset, &pack);
    let report = build_osm_pack(&BuildOsmOptions {
        inputs: vec![WORLD.planet.clone()],
        addresses: Some(Arc::new(Collection::new(
            &WORLD.collection,
            covering(&["CA-ON"]),
        ))),
        ..regional_options(pack, pin)
    })
    .expect("build the province");
    assert_eq!(
        report
            .imports
            .iter()
            .map(|source| (
                source.dataset.as_str(),
                source.accepted,
                source.rejected.clone()
            ))
            .collect::<Vec<_>>(),
        [
            (
                "openaddresses:ca/countrywide",
                1,
                BTreeMap::from([("outside_area".to_owned(), 3)])
            ),
            ("openaddresses:ca/on/province", 1, BTreeMap::new()),
        ],
    );
}

#[test]
fn a_row_inside_an_area_the_input_lacks_is_left_out_whichever_source_holds_it() {
    let directory = TempDir::new("admin-areas-excluded");
    let collection = directory.join("collection.zip");
    write_collection(
        &collection,
        &[
            (1, "us/countrywide", &[[-88.5, 40.0], [-88.5, 42.0]]),
            (2, "us/il/county", &[[-88.01, 40.0]]),
            (3, "us/wi/county", &[[-88.5, 42.5]]),
        ],
    );
    let pack = directory.join("pack");
    let pin = install_asset(&WORLD.asset, &pack);
    let report = build_osm_pack(&BuildOsmOptions {
        inputs: vec![WORLD.planet.clone()],
        addresses: Some(Arc::new(Collection::new(
            &collection,
            covering(&["US"]).excluding(&["US-WI".to_owned()]),
        ))),
        ..regional_options(pack, pin)
    })
    .expect("build the country without Wisconsin");
    assert_eq!(
        imported(&report),
        [
            (
                "openaddresses:us/countrywide",
                1,
                BTreeMap::from([("outside_area".to_owned(), 1)])
            ),
            ("openaddresses:us/il/county", 1, BTreeMap::new()),
        ],
        "neither the Wisconsin source nor the countrywide row in Wisconsin"
    );
}

#[test]
fn a_row_outside_the_outline_of_the_region_built_is_left_out_though_its_area_holds_it() {
    let directory = TempDir::new("admin-areas-outline");
    let collection = directory.join("collection.zip");
    write_collection(
        &collection,
        &[
            (1, "us/il/county", &[[-88.5, 40.0], [-87.1, 40.0]]),
            (2, "us/countrywide", &[[-88.5, 40.5], [-87.3, 40.0]]),
        ],
    );
    let pack = directory.join("pack");
    let pin = install_asset(&WORLD.asset, &pack);
    let report = build_osm_pack(&BuildOsmOptions {
        inputs: vec![WORLD.planet.clone()],
        addresses: Some(Arc::new(Collection::new(
            &collection,
            covering(&["US-IL"]).within("us/illinois"),
        ))),
        ..regional_options(pack, pin)
    })
    .expect("build Illinois inside its outline");
    assert_eq!(
        imported(&report),
        [
            (
                "openaddresses:us/countrywide",
                1,
                BTreeMap::from([("outside_extract".to_owned(), 1)])
            ),
            (
                "openaddresses:us/il/county",
                1,
                BTreeMap::from([("outside_extract".to_owned(), 1)])
            ),
        ],
        "the test Illinois reaches past the real one, whose outline ends at longitude -87.49"
    );
}

fn imported(report: &BuilderReport) -> Vec<(&str, u64, BTreeMap<String, u64>)> {
    report
        .imports
        .iter()
        .map(|source| {
            (
                source.dataset.as_str(),
                source.accepted,
                source.rejected.clone(),
            )
        })
        .collect()
}

struct Notched {
    _directory: TempDir,
    asset: PathBuf,
    extract: PathBuf,
}

static NOTCHED: LazyLock<Notched> = LazyLock::new(|| {
    let directory = TempDir::new("admin-areas-notched");
    let planet = directory.join("notched.osm.pbf");
    let corners = [
        (1, -150.0, 60.0),
        (2, -140.0, 60.0),
        (3, -140.0, 63.0),
        (4, -147.0, 63.0),
        (5, -147.0, 70.0),
        (6, -150.0, 70.0),
    ];
    write_pbf(
        &planet,
        &[
            corners
                .iter()
                .map(|&(id, lon, lat)| node(id, lat, lon, &[]))
                .collect(),
            vec![way(1, &[1, 2, 3], &[]), way(2, &[3, 4, 5, 6, 1], &[])],
            vec![relation(
                1,
                &[(1, "outer"), (2, "outer")],
                &[
                    ("boundary", "administrative"),
                    ("admin_level", "4"),
                    ("name", "Notched State"),
                    ("ISO3166-2", "US-AK"),
                ],
            )],
        ],
    );
    let extract = directory.join("elsewhere.osm.pbf");
    write_pbf(
        &extract,
        &[vec![node(1, 45.0, -120.0, &[])], Vec::new(), Vec::new()],
    );
    let asset = build_fixture_asset(std::slice::from_ref(&planet), &directory, Layout::default());
    Notched {
        _directory: directory,
        asset,
        extract,
    }
});

#[test]
fn a_row_is_judged_by_the_outline_of_its_area_where_the_input_holds_no_data() {
    let directory = TempDir::new("admin-areas-notched-build");
    let collection = directory.join("collection.zip");
    write_collection(
        &collection,
        &[(
            1,
            "us/ak/county",
            &[[-149.0, 65.0], [-146.95, 63.05], [-170.0, 10.0]],
        )],
    );
    let pack = directory.join("pack");
    let pin = install_asset(&NOTCHED.asset, &pack);
    let report = build_osm_pack(&BuildOsmOptions {
        inputs: vec![NOTCHED.extract.clone()],
        pack,
        admin_areas: pin,
        addresses: Some(Arc::new(Collection::new(&collection, covering(&["US-AK"])))),
        ..BuildOsmOptions::default()
    })
    .expect("build an extract far from the notched state");
    assert_eq!(
        imported(&report),
        [(
            "openaddresses:us/ak/county",
            1,
            BTreeMap::from([("outside_area".to_owned(), 2)])
        )],
        "the notch lies inside the state's bounding box but outside the state, and the asset holds no area at sea"
    );
}

#[test]
fn a_country_holds_the_rows_of_its_subdivisions_where_the_asset_has_no_country_outline() {
    let directory = TempDir::new("admin-areas-notched-planet");
    let collection = directory.join("collection.zip");
    write_collection(
        &collection,
        &[(
            1,
            "us/ak/county",
            &[[-149.0, 65.0], [-146.95, 63.05], [-170.0, 10.0]],
        )],
    );
    let pack = directory.join("pack");
    let pin = install_asset(&NOTCHED.asset, &pack);
    let report = build_osm_pack(&BuildOsmOptions {
        inputs: vec![NOTCHED.extract.clone()],
        pack,
        admin_areas: pin,
        addresses: Some(Arc::new(Collection::new(&collection, Coverage::World))),
        ..BuildOsmOptions::default()
    })
    .expect("build the planet way, where each source keeps its rows inside its country");
    assert_eq!(
        imported(&report),
        [(
            "openaddresses:us/ak/county",
            1,
            BTreeMap::from([("outside_area".to_owned(), 2)])
        )],
        "the asset has the state but no outline of its country"
    );
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Request {
    path: String,
    range: Option<String>,
}

struct Server {
    address: std::net::SocketAddr,
    requests: Arc<Mutex<Vec<Request>>>,
    worker: Option<JoinHandle<()>>,
    pin: Pin,
}

impl Server {
    fn start(asset: &Path, corrupt: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&requests);
        let mut pin = pin(asset);
        pin.release_base = format!("http://{address}");
        let index = fs::read(asset.join(INDEX_NAME)).expect("index");
        let parts = (0..pin.parts.len())
            .map(|part| {
                let name = part_name(RELEASE, part);
                let data = fs::read(asset.join(&name)).expect("data part");
                (format!("/{RELEASE_TAG}/{name}"), data)
            })
            .collect::<BTreeMap<_, _>>();
        let worker = thread::spawn(move || {
            for connection in listener.incoming() {
                let mut connection = connection.expect("connection");
                let mut request = BufReader::new(&mut connection);
                let mut line = String::new();
                if request.read_line(&mut line).expect("request line") == 0 {
                    break;
                }
                let name = line.split_whitespace().nth(1).expect("path").to_string();
                let range = request
                    .lines()
                    .map(|line| line.expect("header"))
                    .take_while(|line| !line.is_empty())
                    .find_map(|line| {
                        let (key, value) = line.split_once(':')?;
                        key.eq_ignore_ascii_case("range")
                            .then(|| value.trim().to_string())
                    });
                log.lock().expect("requests").push(Request {
                    path: name.clone(),
                    range: range.clone(),
                });
                if name == format!("/{RELEASE_TAG}/{INDEX_NAME}") {
                    write!(
                        connection,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        index.len()
                    )
                    .expect("index headers");
                    connection.write_all(&index).expect("index response");
                } else {
                    let data = &parts[&name];
                    let range = range.expect("range");
                    let (from, through) = range
                        .strip_prefix("bytes=")
                        .expect("bytes")
                        .split_once('-')
                        .expect("range bounds");
                    let from = from.parse::<usize>().expect("start");
                    let through = through.parse::<usize>().expect("end");
                    let mut body = data[from..=through].to_vec();
                    if corrupt {
                        body[0] ^= 1;
                    }
                    write!(connection,
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {from}-{through}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        data.len(), body.len(),
                    ).and_then(|()| connection.write_all(&body)).expect("range response");
                }
            }
        });
        Self {
            address,
            requests,
            worker: Some(worker),
            pin,
        }
    }

    fn requests(&self) -> Vec<Request> {
        self.requests.lock().expect("requests").clone()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let Some(worker) = self.worker.take() else {
            return;
        };
        let stop = TcpStream::connect(self.address);
        if let Err(error) = &stop
            && !worker.is_finished()
        {
            assert!(thread::panicking(), "stop fixture server: {error}");
            return;
        }
        drop(stop);
        let stopped = worker.join();
        if !thread::panicking() {
            stopped.expect("fixture server");
        }
    }
}

fn local_blocks(asset: &Path, footprint: &Footprint) -> Vec<Block> {
    read_index(asset)
        .blocks
        .into_iter()
        .filter(|block| footprint.intersects(block.bounds))
        .collect()
}

fn requests_for(blocks: &[Block]) -> Vec<Request> {
    let mut requests = vec![Request {
        path: format!("/{RELEASE_TAG}/{INDEX_NAME}"),
        range: None,
    }];
    for part in blocks.chunk_by(|a, b| a.part == b.part && a.offset + a.bytes == b.offset) {
        let first = &part[0];
        let last = part.last().expect("block in range");
        requests.push(Request {
            path: format!("/{RELEASE_TAG}/{}", part_name(RELEASE, first.part)),
            range: Some(format!(
                "bytes={}-{}",
                first.offset,
                last.offset + last.bytes - 1
            )),
        });
    }
    requests
}

#[test]
fn an_asset_split_into_parts_serves_blocks_from_each_part() {
    let directory = TempDir::new("admin-areas-parts");
    let original = read_index(&WORLD.asset);
    let blocks = &original.blocks;
    let total = blocks.iter().map(|block| block.bytes).sum::<u64>();
    let limit = (1..blocks.len())
        .find_map(|split| {
            let prefix = blocks[..split].iter().map(|block| block.bytes).sum::<u64>();
            let limit = prefix.max(total - prefix) + 1;
            let mut part = 0;
            let mut used = 0;
            let mut local = BTreeSet::new();
            for block in blocks {
                if used + block.bytes >= limit {
                    part += 1;
                    used = 0;
                }
                used += block.bytes;
                if WORLD.world_footprint.intersects(block.bounds) {
                    local.insert(part);
                }
            }
            (part == 1 && local.len() == 2).then_some(limit)
        })
        .expect("two parts with blocks in the footprint");
    let asset = build_fixture_asset(
        std::slice::from_ref(&WORLD.planet),
        &directory,
        Layout {
            part_bytes: limit,
            ..Layout::default()
        },
    );
    let server = Server::start(&asset, false);
    let local = local_blocks(&asset, &WORLD.world_footprint);
    build_osm_pack(&BuildOsmOptions {
        inputs: vec![WORLD.planet.clone()],
        ..regional_options(directory.join("pack"), server.pin.clone())
    })
    .expect("build from parts");
    let paths = server
        .requests()
        .into_iter()
        .map(|request| request.path)
        .collect::<BTreeSet<_>>();
    assert_eq!(
        paths,
        BTreeSet::from([
            format!("/{RELEASE_TAG}/{INDEX_NAME}"),
            format!("/{RELEASE_TAG}/{}", part_name(RELEASE, 0)),
            format!("/{RELEASE_TAG}/{}", part_name(RELEASE, 1)),
        ])
    );
    assert_eq!(server.requests(), requests_for(&local));
}

#[test]
fn a_rebuild_uses_cached_ranges_and_skips_distant_blocks() {
    let server = Server::start(&WORLD.asset, false);
    let dir = TempDir::new("admin-areas-rebuild");
    let options = regional_options(dir.join("pack"), server.pin.clone());
    let first = build_osm_pack(&options).expect("first build");
    let report = &first.geometry_passes;
    let local = local_blocks(&WORLD.asset, &WORLD.footprint);
    let requested = requests_for(&local);
    assert_eq!(server.requests(), requested);
    assert_eq!(
        report.admin_areas_downloaded_bytes,
        server.pin.clone().index_bytes + local.iter().map(|block| block.bytes).sum::<u64>(),
    );
    let rebuilt = build_osm_pack(&options).expect("rebuild");
    assert_eq!(server.requests(), requested);
    assert_eq!(rebuilt.geometry_passes.admin_areas_downloaded_bytes, 0);
}

#[test]
fn a_resumed_build_reuses_the_atom_section_from_its_configured_scratch() {
    let dir = TempDir::new("admin-areas-resume-seal");
    let input = dir.join("town.osm.pbf");
    write_pbf(
        &input,
        &[
            vec![
                node(1, 0.001, 0.001, &[]),
                node(2, 0.001, 0.009, &[]),
                node(3, 0.009, 0.009, &[]),
                node(4, 0.009, 0.001, &[]),
            ],
            vec![way(
                10,
                &[1, 2, 3, 4, 1],
                &[
                    ("name", "Town"),
                    ("boundary", "administrative"),
                    ("admin_level", "8"),
                ],
            )],
        ],
    );
    let pack = dir.join("pack");
    let scratch = dir.join("elsewhere");
    let options = test_options(
        BuildOsmOptions {
            inputs: vec![input.clone()],
            pack: pack.clone(),
            scratch_dir: Some(scratch.clone()),
            leftover: Leftover::Resume,
            ..BuildOsmOptions::default()
        },
        &[input],
    );
    FAIL_BEFORE_CHECKPOINT.set(Some(Step::Seal(1)));
    let stopped = build_osm_pack(&options);
    FAIL_BEFORE_CHECKPOINT.set(None);
    assert!(matches!(
        stopped.expect_err("stop after writing records"),
        Error::Inconsistent(message)
            if message == "injected failure before the checkpoint of Seal(1)"
    ));
    let found = resume::find(&pack).expect("find the checkpoint");
    assert_eq!(found.len(), 1);
    assert!(found[0].scratch.starts_with(&scratch));
    let staged = fs::read(found[0].scratch.join(pack::areas::STAGED)).expect("read staged atoms");

    let report = build_osm_pack(&options).expect("resume the build");
    let reader = Reader::open(pack).expect("open the resumed Pack");
    let atoms = reader
        .container()
        .raw_section(pack::areas::SECTION)
        .expect("read published atoms");
    assert_eq!(atoms.as_slice(), staged);
    let traffic = &report.scratch.spills[pack::areas::STAGED_LABEL];
    assert_eq!(traffic.peak_bytes, staged.len() as u64);
    assert_eq!(traffic.live_bytes, 0);
}

fn stop_before_checkpointing_addresses(options: &BuildOsmOptions) {
    FAIL_BEFORE_CHECKPOINT.set(Some(Step::ImportAddresses));
    let stopped = build_osm_pack(options);
    FAIL_BEFORE_CHECKPOINT.set(None);
    assert!(matches!(
        stopped.expect_err("stop after reaching address import"),
        Error::Inconsistent(message)
            if message == "injected failure before the checkpoint of ImportAddresses"
    ));
}

fn stopped_after_loading_areas(pack: PathBuf) -> BuildOsmOptions {
    let pin = install_asset(&WORLD.asset, &pack);
    let mut options = regional_options(pack, pin);
    stop_before_checkpointing_addresses(&options);
    options.leftover = Leftover::Resume;
    options
}

#[test]
fn resuming_with_a_missing_atom_block_explains_how_to_recover() {
    let dir = TempDir::new("admin-areas-resume-missing-block");
    let options = stopped_after_loading_areas(dir.join("pack"));
    let blocks = local_blocks(&WORLD.asset, &WORLD.footprint);
    let path = options.pack.join(CACHE).join(&blocks[0].sha256);
    let saved = dir.join("saved-block");
    fs::rename(&path, &saved).expect("hide the checkpoint's cached block");

    let error = build_osm_pack(&options).expect_err("the checkpoint needs the cached block");
    assert!(
        matches!(error, Error::BadInput(message) if message == format!(
            "the cached admin area atom block at {} is missing. Restore it to resume, or rebuild with --fresh",
            path.display(),
        ))
    );

    fs::rename(saved, path).expect("restore the named block");
    stop_before_checkpointing_addresses(&options);
}

#[test]
fn an_old_checkpoint_with_incompatible_state_still_reports_its_format() {
    let dir = TempDir::new("admin-areas-resume-old-format");
    let options = stopped_after_loading_areas(dir.join("pack"));
    let found = resume::find(&options.pack).expect("find the checkpoint");
    let path = found[0].manifest();
    let mut checkpoint: serde_json::Value =
        serde_json::from_slice(&fs::read(&path).expect("read the checkpoint"))
            .expect("parse the checkpoint");
    let old_format = FORMAT_VERSION - 1;
    checkpoint["format"] = old_format.into();
    checkpoint["state"] = serde_json::json!({ "obsolete_state": true });
    let bytes = serde_json::to_vec(&checkpoint).expect("serialize the old checkpoint");
    fs::write(&path, &bytes).expect("install the old checkpoint");

    let error = build_osm_pack(&options).expect_err("refuse the incompatible checkpoint");
    assert!(
        matches!(error, Error::BadOptions(message) if message == format!(
            "the build that stopped in {} wrote a checkpoint of format {old_format}, not {FORMAT_VERSION}; pass --fresh to clear it and start over",
            found[0].scratch.display(),
        ))
    );
    assert_eq!(fs::read(path).expect("the checkpoint is kept"), bytes);
}

#[test]
fn an_atom_block_loads_with_room_to_decode_and_then_keep_it() {
    let dir = TempDir::new("admin-areas-decode-budget");
    let pin = install_asset(&WORLD.asset, &dir.join("pack"));
    let cache = dir.join("pack").join(CACHE);
    let footprint = footprint_from_cells([Footprint::cell(-88.0, 40.0)]);
    let selected = local_blocks(&WORLD.asset, &footprint);
    let [block] = selected.as_slice() else {
        panic!("expected a one-block fixture");
    };
    let defaults = BuildOsmOptions::default();
    let progress = Progress::new(defaults.observer, defaults.cancel);
    let footprints = [footprint];
    let reference = load(
        &cache,
        &footprints,
        &Footprint::default(),
        &pin,
        &MemoryBudget::unlimited(),
        &progress,
        false,
    )
    .expect("load the reference area geometry");
    let workspace = usize::try_from(2 * block.decoded_bytes + block.bytes).expect("workspace");
    let budget = MemoryBudget::new(workspace.max(reference.memory.bytes()));
    load(
        &cache,
        &footprints,
        &Footprint::default(),
        &pin,
        &budget,
        &progress,
        false,
    )
    .expect("workspace and retained geometry fit at their separate stages");
}

#[test]
fn declared_extract_bounds_exclude_distant_way_nodes_from_downloads_and_addresses() {
    let server = Server::start(&WORLD.asset, false);
    let directory = TempDir::new("admin-areas-declared-bounds");
    let extract = directory.join("extract.osm.pbf");
    write_pbf_with_bounds(
        &extract,
        &[vec![
            node(
                1,
                40.0,
                -88.0,
                &[("addr:street", "Main Street"), ("addr:housenumber", "10")],
            ),
            node(2, 42.0, -88.0, &[]),
            node(3, 60.5, 100.5, &[]),
            way(
                4,
                &[1, 2, 3],
                &[("highway", "residential"), ("name", "Crossing Road")],
            ),
        ]],
        Some([-88.2, 39.8, -87.8, 40.2]),
    );
    let report = build_osm_pack(&BuildOsmOptions {
        inputs: vec![extract],
        addresses: Some(Arc::new(Collection::new(
            &WORLD.collection,
            covering(&["US"]),
        ))),
        ..regional_options(directory.join("pack"), server.pin.clone())
    })
    .expect("build declared extract");
    let local = read_index(&WORLD.asset)
        .blocks
        .into_iter()
        .filter(|block| {
            let [west, south, east, north] = block.bounds.array();
            (west..=east).contains(&-88.0) && (south..=north).contains(&40.0)
        })
        .collect::<Vec<_>>();
    assert_eq!(server.requests(), requests_for(&local));
    assert_eq!(
        report
            .imports
            .iter()
            .map(|source| (source.dataset.as_str(), source.accepted))
            .collect::<Vec<_>>(),
        [
            ("openaddresses:us/countrywide", 0),
            ("openaddresses:us/il/county", 1),
            ("openaddresses:us/wi/county", 0)
        ],
    );
}

#[test]
fn a_corrupt_block_fails_the_build_with_its_checksum_and_repair() {
    let server = Server::start(&WORLD.asset, true);
    let dir = TempDir::new("admin-areas-checksum");
    let pack = dir.join("pack");
    let fixture = server.pin.clone();
    let error = build_osm_pack(&regional_options(pack.clone(), fixture.clone()))
        .expect_err("checksum failure");
    let local = local_blocks(&WORLD.asset, &WORLD.footprint);
    let block = &local[0];
    let Error::Fetch { url, message } = error else {
        panic!("unexpected error {error}");
    };
    let name = part_name(RELEASE, block.part);
    assert_eq!(url, fixture.url(&name));
    assert_eq!(
        message,
        format!(
            "{name} block at byte {} did not match SHA-256 {}. Delete {} if present and retry, or replace the offline asset with the pinned release. Install the pinned index and data parts in {}. Use `open-geocode areas build` to produce the asset from the original planet snapshot",
            block.offset,
            block.sha256,
            pack.join(CACHE).join(&block.sha256).display(),
            pack.join(CACHE).display(),
        )
    );
}
