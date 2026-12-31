use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs::{self, File},
    io::{BufRead, BufReader, BufWriter, Write},
    path::Path,
    process::{Command, Stdio},
    time::UNIX_EPOCH,
};

use osmpbf::RelMemberType;
use serde::{Deserialize, Deserializer, Serialize, de::Error as _};
use serde_json::value::RawValue;

use crate::{
    builder::progress::{BuildStage, Progress},
    error::{Error, IoPathExt, Result},
    extsort::Scratch,
    geo::fixed,
    record::{ObjectType, PlaceLayer},
};

use super::super::{
    address::collect_clean_tags,
    boundary::{
        AssetGeometry, AssetIssues, AssetOutline, AssetPolygon, BoundaryBuilder, BoundaryCandidate,
        Vertex, area_census, object_key,
    },
    containment::Shapes,
    locations::degrees,
    pbf::for_each_block,
};

pub(super) const VERSION: &str = "1.19.0";
pub(super) const LIB_VERSION: &str = "2.23.0";
const FILTERED: &str = "candidate.osm.pbf";
const FILTERS: [&str; 3] = [
    "ar/boundary",
    "ar/place",
    "n/place=city,town,village,suburb,borough,quarter,neighbourhood",
];
const OUTLINES: &str = "outlines.geojsonseq.zst";
const FILTER_RECEIPT: &str = "filter-source.json";
const ERRORS: &str = "export.log";
const CONFIG: &str = "export.json";
const RECEIPT: &str = "source.json";
const EXPORT_CONFIG: &str =
    r#"{"attributes":{"type":"@type","id":"@id"},"linear_tags":false,"area_tags":true}"#;
const BATCH_VERTICES: usize = 2 << 20;

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Source {
    path: std::path::PathBuf,
    bytes: u64,
    modified_ns: String,
    osmium: String,
    libosmium: String,
    filters: Vec<String>,
}

fn source(input: &Path) -> Result<Source> {
    let required = format!("install osmium {VERSION} with libosmium {LIB_VERSION}");
    let version = Command::new("osmium")
        .arg("--version")
        .output()
        .map_err(|error| Error::BadInput(format!("cannot run osmium. {required}. {error}")))?;
    let reported = String::from_utf8_lossy(&version.stdout);
    let mut lines = reported.lines();
    if !version.status.success()
        || lines.next() != Some(&format!("osmium version {VERSION}"))
        || lines.next() != Some(&format!("libosmium version {LIB_VERSION}"))
    {
        return Err(Error::BadInput(format!(
            "unsupported osmium. {required}. Found {}",
            reported.lines().take(2).collect::<Vec<_>>().join(", ")
        )));
    }
    let metadata = fs::metadata(input).at("failed to inspect", input)?;
    let modified_ns = metadata
        .modified()
        .at("failed to inspect", input)?
        .duration_since(UNIX_EPOCH)
        .map_err(|_| Error::BadInput("the PBF modification date predates 1970".into()))?
        .as_nanos()
        .to_string();
    Ok(Source {
        path: input.canonicalize().at("failed to resolve", input)?,
        bytes: metadata.len(),
        modified_ns,
        osmium: VERSION.into(),
        libosmium: LIB_VERSION.into(),
        filters: FILTERS.map(str::to_owned).into(),
    })
}

pub(super) fn prepare(input: &Path, directory: &Path) -> Result<()> {
    let input = source(input)?;
    fs::create_dir_all(directory).at("failed to create", directory)?;
    let receipt = directory.join(RECEIPT);
    if receipt.try_exists().at("failed to check", &receipt)? {
        verify_source(&receipt, &input)?;
        for name in [FILTERED, OUTLINES, ERRORS] {
            let path = directory.join(name);
            File::open(&path).at("failed to open", &path)?;
        }
        return Ok(());
    }
    let config = directory.join(CONFIG);
    File::create(&config)
        .at("failed to create", &config)?
        .write_all(EXPORT_CONFIG.as_bytes())
        .at("failed to write", &config)?;
    let filtered = directory.join(FILTERED);
    let filter_receipt = directory.join(FILTER_RECEIPT);
    if filter_receipt
        .try_exists()
        .at("failed to check", &filter_receipt)?
    {
        verify_source(&filter_receipt, &input)?;
        File::open(&filtered).at("failed to open", &filtered)?;
    } else {
        run(Command::new("osmium")
            .args([
                "tags-filter",
                "--no-progress",
                "--overwrite",
                "--remove-tags",
            ])
            .arg(&input.path)
            .args(FILTERS)
            .arg("-o")
            .arg(&filtered))?;
        save_source(directory, &filter_receipt, &input)?;
    }
    let temporary = tempfile::tempdir_in(directory).at(
        "failed to create osmium normalization directory in",
        directory,
    )?;
    let normalized = temporary.path().join("normalized.osm.pbf");
    normalize(&filtered, &normalized)?;
    let outlines = directory.join(OUTLINES);
    let errors = directory.join(ERRORS);
    let diagnostics = File::create(&errors).at("failed to create", &errors)?;
    let archive = File::create(&outlines).at("failed to create", &outlines)?;
    let mut export = Command::new("osmium")
        .args([
            "export",
            "--no-progress",
            "--show-errors",
            "--geometry-types=polygon",
            "--config",
        ])
        .arg(&config)
        .args(["-f", "geojsonseq", "-o", "-"])
        .arg(&normalized)
        .stdout(Stdio::piped())
        .stderr(diagnostics)
        .spawn()
        .at("failed to start osmium export for", &normalized)?;
    let stream = export
        .stdout
        .take()
        .ok_or(Error::Decode("osmium export has no output stream"))?;
    let compressed = zstd::stream::copy_encode(stream, archive, 1)
        .at("failed to save osmium outlines to", &outlines);
    let status = export
        .wait()
        .at("failed to wait for osmium export for", &normalized)?;
    compressed?;
    check_status(status, "export")?;
    save_source(directory, &receipt, &input)
}

fn verify_source(receipt: &Path, input: &Source) -> Result<()> {
    let previous: Source = serde_json::from_reader(BufReader::new(
        File::open(receipt).at("failed to open", receipt)?,
    ))?;
    if *input != previous {
        return Err(Error::BadInput(format!(
            "osmium receipt {} belongs to another PBF, osmium version or filter",
            receipt.display()
        )));
    }
    Ok(())
}

fn save_source(directory: &Path, receipt: &Path, input: &Source) -> Result<()> {
    let mut pending =
        tempfile::NamedTempFile::new_in(directory).at("failed to create receipt in", directory)?;
    serde_json::to_writer(&mut pending, input)?;
    pending
        .persist_noclobber(receipt)
        .map_err(|error| Error::io_path("failed to save", receipt, error.error))?;
    Ok(())
}

fn normalize(input: &Path, output: &Path) -> Result<()> {
    let mut source = Command::new("osmium")
        .args(["cat", "--no-progress", "-f", "opl"])
        .arg(input)
        .stdout(Stdio::piped())
        .spawn()
        .at("failed to start osmium cat for", input)?;
    let sink = Command::new("osmium")
        .args(["cat", "--no-progress", "-F", "opl", "-o"])
        .arg(output)
        .arg("-")
        .stdin(Stdio::piped())
        .spawn()
        .at("failed to start osmium cat for", output);
    let mut sink = match sink {
        Ok(child) => child,
        Err(error) => {
            let _ = source.kill();
            let _ = source.wait();
            return Err(error);
        }
    };
    let from = source
        .stdout
        .take()
        .ok_or(Error::Decode("osmium cat has no output stream"))?;
    let to = sink
        .stdin
        .take()
        .ok_or(Error::Decode("osmium cat has no input stream"))?;
    let rewritten = normalize_relations(BufReader::new(from), BufWriter::new(to))
        .at("failed to normalize administrative relations in", input);
    let source_status = source
        .wait()
        .at("failed to wait for osmium cat for", input)?;
    let sink_status = sink
        .wait()
        .at("failed to wait for osmium cat for", output)?;
    rewritten?;
    check_status(source_status, "cat")?;
    check_status(sink_status, "cat")
}

fn normalize_relations(mut input: impl BufRead, mut output: impl Write) -> std::io::Result<()> {
    let mut row = Vec::new();
    while input.read_until(b'\n', &mut row)? > 0 {
        if let Some((start, end)) = administrative_tags(&row) {
            output.write_all(&row[..start])?;
            output.write_all(b"type=boundary")?;
            for tag in row[start..end].split(|&byte| byte == b',') {
                if !tag.starts_with(b"type=") {
                    output.write_all(b",")?;
                    output.write_all(tag)?;
                }
            }
            output.write_all(&row[end..])?;
        } else {
            output.write_all(&row)?;
        }
        row.clear();
    }
    output.flush()
}

fn administrative_tags(row: &[u8]) -> Option<(usize, usize)> {
    if row.first() != Some(&b'r') {
        return None;
    }
    let start = row.windows(2).position(|part| part == b" T")? + 2;
    let end = start + row[start..].iter().position(u8::is_ascii_whitespace)?;
    let tags = row[start..end].split(|&byte| byte == b',');
    if tags
        .clone()
        .any(|tag| matches!(tag, b"type=boundary" | b"type=multipolygon"))
        || !tags.clone().any(|tag| tag == b"boundary=administrative")
    {
        return None;
    }
    Some((start, end))
}

fn run(command: &mut Command) -> Result<()> {
    let status = command
        .status()
        .map_err(|error| Error::BadInput(format!("could not start osmium {VERSION}. {error}")))?;
    check_status(status, "tags-filter")
}

fn check_status(status: std::process::ExitStatus, command: &str) -> Result<()> {
    if !status.success() {
        return Err(Error::BadGeometry(format!(
            "osmium {command} exited with {status}"
        )));
    }
    Ok(())
}

type Key = (ObjectType, i64);

struct Expected {
    key: Key,
    tier: PlaceLayer,
    label: Option<i64>,
    members: Vec<i64>,
    nested: Vec<i64>,
    unavailable: Option<String>,
    official_outline: bool,
    has_subdivision_code: bool,
    collection_tags: Option<BTreeMap<String, String>>,
}

#[derive(Default)]
struct Census {
    candidates: BTreeMap<Key, Expected>,
    way_ids: HashSet<i64>,
    children: BTreeMap<i64, Vec<i64>>,
    inferred_types: HashSet<i64>,
}

fn census(input: &Path, progress: &Progress) -> Result<Census> {
    let mut census = Census::default();
    for_each_block(
        input,
        progress,
        BuildStage::Scan,
        None,
        |_, block| {
            let mut areas = Vec::new();
            let mut ways = Vec::new();
            let mut children = Vec::new();
            let mut inferred_types = Vec::new();
            for group in block.groups() {
                for way in group.ways() {
                    ways.push(way.id());
                    let mut refs = way.refs();
                    let first = refs.next();
                    if refs.len() < 3
                        || refs.last() != first
                        || !way
                            .tags()
                            .any(|(key, _)| matches!(key, "boundary" | "place"))
                    {
                        continue;
                    }
                    let tags = collect_clean_tags(way.tags());
                    if let Some((tier, administrative)) = area_census(&tags) {
                        areas.push(Expected {
                            key: (ObjectType::Way, way.id()),
                            tier,
                            label: None,
                            members: Vec::new(),
                            nested: Vec::new(),
                            unavailable: (tags.get("area").map(String::as_str) == Some("no"))
                                .then(|| "osmium skips ways tagged area=no".to_owned()),
                            official_outline: administrative,
                            has_subdivision_code: tags.contains_key("ISO3166-2"),
                            collection_tags: None,
                        });
                    }
                }
                for relation in group.relations() {
                    let ids = relation
                        .members()
                        .filter(|member| {
                            member.member_type == RelMemberType::Relation
                                && member
                                    .role()
                                    .is_ok_and(|role| matches!(role, "" | "outer" | "subarea"))
                        })
                        .map(|member| member.member_id)
                        .collect::<Vec<_>>();
                    let has_children = !ids.is_empty();
                    if has_children {
                        children.push((relation.id(), ids));
                    }
                    if !relation
                        .tags()
                        .any(|(key, _)| matches!(key, "boundary" | "place"))
                    {
                        continue;
                    }
                    let mut relation_type = None;
                    let mut administrative_tag = false;
                    for (key, value) in relation.tags() {
                        match key {
                            "boundary" => administrative_tag = value == "administrative",
                            "type" => relation_type = Some(value),
                            _ => {}
                        }
                    }
                    let inferred_type = administrative_tag
                        && !matches!(relation_type, Some("multipolygon" | "boundary"));
                    if inferred_type {
                        inferred_types.push(relation.id());
                    }
                    let tags = collect_clean_tags(relation.tags());
                    let Some((tier, administrative)) = area_census(&tags) else {
                        continue;
                    };
                    let unavailable = match relation_type {
                        _ if inferred_type => None,
                        Some("multipolygon" | "boundary") => None,
                        Some("linestring" | "multilinestring") => {
                            Some("explicitly linear relation has no area".into())
                        }
                        Some(kind) => {
                            Some(format!("osmium does not assemble type={kind} relations"))
                        }
                        None => Some(
                            "osmium requires a relation type of multipolygon or boundary".into(),
                        ),
                    };
                    let mut label = None;
                    let mut members = Vec::new();
                    let mut nested = Vec::new();
                    for member in relation.members() {
                        let role = member.role().unwrap_or_default();
                        match member.member_type {
                            RelMemberType::Way => members.push(member.member_id),
                            RelMemberType::Relation
                                if super::super::boundary::relation_member_role(role).is_some() =>
                            {
                                nested.push(member.member_id);
                            }
                            RelMemberType::Node
                                if label.is_none()
                                    && member
                                        .role()
                                        .is_ok_and(super::super::boundary::is_label_role) =>
                            {
                                label = Some(member.member_id);
                            }
                            _ => {}
                        }
                    }
                    nested.sort_unstable();
                    nested.dedup();
                    let official_outline = administrative
                        && !members.is_empty()
                        && matches!(relation_type, None | Some("multipolygon" | "boundary"));
                    let collection = administrative && members.is_empty() && has_children;
                    areas.push(Expected {
                        key: (ObjectType::Relation, relation.id()),
                        tier,
                        label,
                        members,
                        nested,
                        unavailable,
                        official_outline,
                        has_subdivision_code: tags.contains_key("ISO3166-2"),
                        collection_tags: collection.then_some(tags),
                    });
                }
            }
            Ok((areas, ways, children, inferred_types))
        },
        |(areas, ways, children, inferred_types)| {
            census.way_ids.extend(ways);
            census.children.extend(children);
            census.inferred_types.extend(inferred_types);
            for area in areas {
                if census.candidates.insert(area.key, area).is_some() {
                    return Err(Error::Decode("duplicate area in the filtered OSM snapshot"));
                }
            }
            Ok(())
        },
    )?;
    Ok(census)
}

fn outline_gaps(
    input: &Path,
    progress: &Progress,
    omitted: &BTreeMap<Key, Expected>,
) -> Result<BTreeMap<Key, String>> {
    let inspect = |row: &&Expected| row.unavailable.is_none() && !row.members.is_empty();
    let needed: HashSet<_> = omitted
        .values()
        .filter(inspect)
        .flat_map(|row| row.members.iter().copied())
        .collect();
    if needed.is_empty() {
        return Ok(BTreeMap::new());
    }

    let mut ends = HashMap::new();
    for_each_block(
        input,
        progress,
        BuildStage::Scan,
        None,
        |_, block| {
            let points = block
                .groups()
                .flat_map(|group| group.ways())
                .filter(|way| needed.contains(&way.id()))
                .filter_map(|way| {
                    let mut refs = way.refs();
                    let first = refs.next()?;
                    Some((way.id(), [first, refs.last()?]))
                })
                .collect::<Vec<_>>();
            Ok(points)
        },
        |points| {
            ends.extend(points);
            Ok(())
        },
    )?;

    let needed: HashSet<_> = ends.values().flatten().copied().collect();
    let mut locations = HashMap::new();
    for_each_block(
        input,
        progress,
        BuildStage::Scan,
        None,
        |_, block| {
            let mut points = Vec::new();
            for group in block.groups() {
                points.extend(
                    group
                        .nodes()
                        .filter(|node| needed.contains(&node.id()))
                        .map(|node| (node.id(), [node.decimicro_lon(), node.decimicro_lat()])),
                );
                points.extend(
                    group
                        .dense_nodes()
                        .filter(|node| needed.contains(&node.id()))
                        .map(|node| (node.id(), [node.decimicro_lon(), node.decimicro_lat()])),
                );
            }
            Ok(points)
        },
        |points| {
            locations.extend(points);
            Ok(())
        },
    )?;

    let mut gaps = BTreeMap::new();
    for row in omitted.values().filter(inspect) {
        let mut odd = BTreeSet::new();
        let mut complete = true;
        for way in &row.members {
            let Some([first, last]) = ends.get(way) else {
                complete = false;
                break;
            };
            let (Some(first), Some(last)) = (locations.get(first), locations.get(last)) else {
                complete = false;
                break;
            };
            for point in [first, last] {
                if !odd.remove(point) {
                    odd.insert(*point);
                }
            }
        }
        if complete && !odd.is_empty() {
            let endpoints = odd
                .into_iter()
                .map(|[lon, lat]| format!("({:.7}, {:.7})", degrees(lon), degrees(lat)))
                .collect::<Vec<_>>()
                .join(", ");
            gaps.insert(
                row.key,
                format!("unmatched boundary way endpoints {endpoints}"),
            );
        }
    }
    Ok(gaps)
}

#[derive(Deserialize)]
struct Feature {
    properties: Properties,
    geometry: Geometry,
}

#[derive(Deserialize)]
struct Properties {
    #[serde(rename = "@type")]
    kind: ObjectType,
    #[serde(rename = "@id")]
    id: i64,
    #[serde(flatten)]
    tags: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct Geometry {
    #[serde(rename = "type")]
    kind: GeometryKind,
    coordinates: Box<RawValue>,
}

#[derive(Deserialize)]
enum GeometryKind {
    Polygon,
    MultiPolygon,
}

type Ring = Vec<[Grid; 2]>;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Grid(i32);

impl<'de> Deserialize<'de> for Grid {
    fn deserialize<D: Deserializer<'de>>(input: D) -> std::result::Result<Self, D::Error> {
        let raw = <&RawValue>::deserialize(input)?;
        let value = raw.get();
        let (negative, digits) = value
            .strip_prefix('-')
            .map_or((false, value), |digits| (true, digits));
        let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
        let error = || D::Error::custom("osmium coordinate is outside the exact E7 grid");
        let fraction_digits = u32::try_from(fraction.len()).map_err(|_| error())?;
        if fraction_digits > 7 || !fraction.bytes().all(|digit| digit.is_ascii_digit()) {
            return Err(error());
        }
        let whole = whole.parse::<i32>().map_err(|_| error())?;
        let fraction = if fraction.is_empty() {
            0
        } else {
            fraction.parse::<i32>().map_err(|_| error())? * 10_i32.pow(7 - fraction_digits)
        };
        let grid = whole
            .checked_mul(10_000_000)
            .and_then(|base| base.checked_add(fraction))
            .ok_or_else(error)?;
        let grid = if negative { -grid } else { grid };
        if fixed(degrees(grid)) != grid {
            return Err(error());
        }
        Ok(Self(grid))
    }
}

fn vertices(ring: Ring) -> Result<Vec<Vertex>> {
    if ring.len() < 4 || ring.first() != ring.last() {
        return Err(Error::Decode("osmium exported an unclosed polygon ring"));
    }
    ring.into_iter()
        .map(|[Grid(lon), Grid(lat)]| {
            if !(-1_800_000_000..=1_800_000_000).contains(&lon)
                || !(-900_000_000..=900_000_000).contains(&lat)
            {
                return Err(Error::Decode("osmium exported a coordinate outside WGS84"));
            }
            Ok(Vertex {
                node_id: 0,
                lon: degrees(lon),
                lat: degrees(lat),
            })
        })
        .collect()
}

fn parse_polygons(geometry: &Geometry) -> Result<Vec<AssetPolygon>> {
    let coords = geometry.coordinates.get();
    let polygons = match geometry.kind {
        GeometryKind::Polygon => vec![serde_json::from_str::<Vec<Ring>>(coords)?],
        GeometryKind::MultiPolygon => serde_json::from_str(coords)?,
    };
    polygons
        .into_iter()
        .map(|polygon| {
            let mut rings = polygon.into_iter();
            let shell = rings
                .next()
                .ok_or(Error::Decode("osmium exported a polygon without a shell"))?;
            Ok(AssetPolygon {
                shell: vertices(shell)?,
                holes: rings.map(vertices).collect::<Result<_>>()?,
            })
        })
        .collect()
}

fn read_features(path: &Path, mut consume: impl FnMut(Feature) -> Result<()>) -> Result<()> {
    let archive = File::open(path).at("failed to open", path)?;
    let decoder = zstd::stream::read::Decoder::new(archive)
        .at("failed to open compressed osmium outlines", path)?;
    let mut reader = BufReader::new(decoder);
    let mut line = Vec::new();
    while reader
        .read_until(b'\n', &mut line)
        .at("failed to read", path)?
        > 0
    {
        let record = line.strip_prefix(&[0x1e]).unwrap_or(&line);
        if !record.iter().all(u8::is_ascii_whitespace) {
            consume(serde_json::from_slice(record)?)?;
        }
        line.clear();
    }
    Ok(())
}

fn descend(
    roots: impl IntoIterator<Item = i64>,
    children: &BTreeMap<i64, Vec<i64>>,
    mut stop: impl FnMut(i64) -> bool,
) {
    let mut visited = HashSet::new();
    let mut pending = roots.into_iter().collect::<Vec<_>>();
    while let Some(id) = pending.pop() {
        if visited.insert(id)
            && !stop(id)
            && let Some(members) = children.get(&id)
        {
            pending.extend(members.iter().rev().copied());
        }
    }
}

pub(super) fn places(work: &Path, progress: &Progress) -> Result<Vec<super::PlacePoint>> {
    super::places::read(&work.join(FILTERED), progress)
}

pub(super) struct Gathered {
    pub(super) candidates: Vec<BoundaryCandidate>,
    pub(super) shapes: Shapes,
    pub(super) issues: AssetIssues,
    pub(super) counts: BTreeMap<&'static str, usize>,
    pub(super) diagnostics: Vec<String>,
    pub(super) missing_major: BTreeMap<String, String>,
    pub(super) normalized_relations: usize,
    pub(super) normalized_outlines: usize,
    pub(super) official_outlines: BTreeSet<String>,
}

pub(super) fn gather(
    input: &Path,
    work: &Path,
    scratch: &std::sync::Arc<Scratch>,
    progress: &Progress,
) -> Result<Gathered> {
    prepare(input, work)?;
    let input = work.join(FILTERED);
    let Census {
        candidates: mut expected,
        way_ids,
        children,
        inferred_types,
    } = census(&input, progress)?;
    let roots = expected
        .values()
        .filter_map(|row| row.collection_tags.as_ref().map(|_| row.key.1))
        .collect::<Vec<_>>();
    let mut members = HashSet::new();
    descend(roots.iter().copied(), &children, |id| {
        members.insert(id);
        false
    });
    let mut member_outlines = BTreeMap::new();
    let mut normalized_outlines = BTreeSet::new();
    let mut counts = BTreeMap::new();
    let mut required = BTreeSet::new();
    let mut official_outlines = BTreeSet::new();
    for row in expected.values() {
        *counts.entry(row.tier.as_str()).or_default() += 1;
        if row.official_outline {
            let id = object_key(row.key);
            if row.has_subdivision_code || super::major_tier(row.tier.as_str()) {
                required.insert(id.clone());
            }
            official_outlines.insert(id);
        }
    }
    let path = work.join(OUTLINES);
    progress.start(BuildStage::Boundaries, None)?;
    let mut builder = BoundaryBuilder::new(scratch)?;
    let mut issues = AssetIssues::default();
    for row in expected.values().filter(|row| !row.nested.is_empty()) {
        issues.repairs.insert(
            object_key(row.key),
            row.nested
                .iter()
                .map(|id| format!("ignored nested geometry member relation:{id}"))
                .collect(),
        );
    }
    let mut batch = Vec::new();
    let mut vertex_count = 0;
    read_features(&path, |feature| {
        let key = (feature.properties.kind, feature.properties.id);
        let normalized = key.0 == ObjectType::Relation && inferred_types.contains(&key.1);
        if normalized {
            normalized_outlines.insert(key.1);
        }
        let expected_area = expected.remove(&key);
        let member = key.0 == ObjectType::Relation && members.contains(&key.1);
        if expected_area.is_none() && !member {
            return Ok(());
        }
        let polygons = parse_polygons(&feature.geometry)?;
        if member {
            member_outlines.insert(key.1, polygons.clone());
        }
        if let Some(expected_area) = expected_area {
            if normalized {
                issues
                    .repairs
                    .entry(object_key(key))
                    .or_default()
                    .push("osmium assembled the relation with an inferred boundary type".into());
            }
            let mut outer = Vec::new();
            let mut inner = Vec::new();
            for AssetPolygon { shell, holes } in polygons {
                vertex_count += shell.len() + holes.iter().map(Vec::len).sum::<usize>();
                outer.push(shell);
                inner.extend(holes);
            }
            let tags = collect_clean_tags(
                feature
                    .properties
                    .tags
                    .iter()
                    .map(|(key, value)| (key.as_str(), value.as_str())),
            );
            batch.push(AssetOutline {
                kind: key.0,
                id: key.1,
                label: expected_area.label,
                tags,
                geometry: AssetGeometry::Rings { outer, inner },
            });
            if vertex_count >= BATCH_VERTICES {
                builder.add_asset_outlines(std::mem::take(&mut batch), &mut issues)?;
                vertex_count = 0;
            }
        }
        Ok(())
    })?;
    builder.add_asset_outlines(batch, &mut issues)?;

    for id in roots {
        let key = (ObjectType::Relation, id);
        let Some(row) = expected.get_mut(&key) else {
            continue;
        };
        let mut leaves = BTreeSet::new();
        let mut missing = BTreeSet::new();
        if let Some(members) = children.get(&id) {
            descend(members.iter().copied(), &children, |member| {
                if member == id {
                    return true;
                }
                if member_outlines.contains_key(&member) {
                    leaves.insert(member);
                    true
                } else {
                    if !children.contains_key(&member) {
                        missing.insert(member);
                    }
                    false
                }
            });
        }
        if leaves.is_empty() {
            row.unavailable = Some("no member relation descendant has an assembled outline".into());
            continue;
        }
        let row = expected
            .remove(&key)
            .ok_or(Error::Decode("collection left the source census"))?;
        let tags = row
            .collection_tags
            .ok_or(Error::Decode("grouping tags were not retained"))?;
        let name = object_key(key);
        let mut provenance = vec![format!(
            "united {} assembled member relation outlines",
            leaves.len()
        )];
        provenance.extend(
            leaves
                .iter()
                .filter(|leaf| normalized_outlines.contains(leaf))
                .map(|leaf| {
                    format!("osmium assembled relation:{leaf} with an inferred boundary type")
                }),
        );
        provenance.extend(
            missing
                .into_iter()
                .map(|member| format!("member relation:{member} has no assembled outline")),
        );
        provenance.extend(
            row.nested
                .iter()
                .filter(|member| !children[&id].contains(member))
                .map(|member| format!("ignored nested geometry member relation:{member}")),
        );
        issues.repairs.insert(name.clone(), provenance);
        if row.has_subdivision_code || super::major_tier(row.tier.as_str()) {
            required.insert(name.clone());
        }
        official_outlines.insert(name);
        builder.add_asset_outlines(
            vec![AssetOutline {
                kind: key.0,
                id,
                label: row.label,
                tags,
                geometry: AssetGeometry::Union(
                    leaves
                        .into_iter()
                        .flat_map(|leaf| member_outlines[&leaf].iter().cloned())
                        .collect(),
                ),
            }],
            &mut issues,
        )?;
    }
    let errors = work.join(ERRORS);
    let mut diagnostics = BTreeSet::new();
    for line in BufReader::new(File::open(&errors).at("failed to open", &errors)?).lines() {
        let line = line.at("failed to read", &errors)?;
        if line.starts_with("Geometry error:") {
            diagnostics.insert(line);
        }
    }
    progress.finish(BuildStage::Boundaries);
    let gaps = outline_gaps(&work.join(FILTERED), progress, &expected)?;
    for (key, row) in expected {
        let cause = if let Some(reason) = row.unavailable {
            reason
        } else if let Some(&way) = row.members.iter().find(|way| !way_ids.contains(way)) {
            format!("missing planet member way:{way}")
        } else if key.0 == ObjectType::Relation && row.members.is_empty() {
            "osmium requires direct member ways for a polygon relation".to_owned()
        } else if let Some(gap) = gaps.get(&key) {
            gap.clone()
        } else {
            "osmium did not emit a polygon for this object".to_owned()
        };
        issues.rejected.insert(object_key(key), cause);
    }
    let missing_major = issues
        .rejected
        .iter()
        .filter(|(id, reason)| {
            required.contains(*id) && !reason.starts_with("missing planet member way:")
        })
        .map(|(id, reason)| (id.clone(), reason.clone()))
        .collect();
    let (candidates, shapes) = builder.into_parts()?;
    Ok(Gathered {
        candidates,
        shapes,
        issues,
        counts,
        diagnostics: diagnostics.into_iter().collect(),
        missing_major,
        normalized_relations: inferred_types.len(),
        normalized_outlines: normalized_outlines.len(),
        official_outlines,
    })
}
