use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs,
    io::{BufWriter, Read, Write},
    path::Path,
    sync::{Arc, atomic::AtomicBool},
};

use ring::digest::{Context as Sha256, SHA256};
use serde::{Deserialize, Serialize};

use crate::{
    builder::progress::{BuildStage, Progress, TerminalObserver},
    error::{Error, IoPathExt, Result},
    extsort::{Scratch, Spill, Spool},
    memory::Budget,
    pinned,
    search::structured::cell_box,
    util::codec::{get_bytes, get_u64, put_bytes, put_u64},
};

mod block;
mod faces;
mod geometry;
mod overlay;
#[cfg(test)]
mod tests;

pub(super) use block::{AtomBlock, block_of as atom_block_key};
pub(super) use geometry::ring_self_intersects;

use super::{
    address::collect_clean_tags,
    boundary::{
        AssetIssues, BoundaryBuilder, BoundaryCandidate, BoundaryRelationStub, BoundaryWay, Vertex,
        assign_layers_by_containment, boundary_tags, has_area_tags, required_boundary_way_ids,
    },
    checkpoint::{get_f64, put_f64},
    containment::Shapes,
    locations::{self, NodeSet, Slots},
    pbf::for_each_block,
    scan::{is_area_relation, relation_members},
};

const FORMAT_VERSION: u32 = 1;
const COMPRESSION_LEVEL: i32 = 19;
const COMPRESSION_LANES: usize = 8;
const PART_BYTES: u64 = 1 << 30;
const BATCH_VERTICES: usize = 2 << 20;

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Compression {
    Plain,
    LaneDelta,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
struct Bounds {
    west: f64,
    south: f64,
    east: f64,
    north: f64,
}

impl Bounds {
    fn union(self, other: Self) -> Self {
        Self {
            west: self.west.min(other.west),
            south: self.south.min(other.south),
            east: self.east.max(other.east),
            north: self.north.max(other.north),
        }
    }

    fn cell(key: u32) -> Self {
        let [west, south, east, north] = cell_box(key).map(locations::degrees);
        Self {
            west,
            south,
            east,
            north,
        }
    }
}

#[derive(Deserialize, Serialize)]
struct Block {
    bounds: Bounds,
    part: usize,
    offset: u64,
    bytes: u64,
    decoded_bytes: u64,
    sha256: String,
}

#[derive(Deserialize, Serialize)]
struct Index {
    version: u32,
    compression: Compression,
    entries: usize,
    parts: Vec<u64>,
    subdivisions: BTreeMap<String, usize>,
    blocks: Vec<Block>,
}

#[derive(Clone, Copy)]
struct Layout {
    part_bytes: u64,
    verify_points: u64,
}

impl Default for Layout {
    fn default() -> Self {
        Self {
            part_bytes: PART_BYTES,
            verify_points: 0,
        }
    }
}

fn part_name(stem: &str, number: usize) -> String {
    format!("{stem}.data.{number:03}")
}

struct Way {
    id: i64,
    refs: Vec<i64>,
    tags: Option<BTreeMap<String, String>>,
}

pub fn build(input: &Path, output: &Path, date: Option<&str>) -> Result<()> {
    build_verified(input, output, date, 0)
}

pub fn build_verified(
    input: &Path,
    output: &Path,
    date: Option<&str>,
    verify_points: u64,
) -> Result<()> {
    let date = if let Some(date) = date {
        date.parse::<jiff::civil::Date>()
            .map_err(|_| Error::BadInput("use YYYY-MM-DD for --date".into()))?
    } else {
        let seconds = super::pbf::replication_timestamp(input)?.ok_or_else(|| {
            Error::BadInput(format!(
                "{} has no replication timestamp. Supply the snapshot date with --date",
                input.display(),
            ))
        })?;
        jiff::Timestamp::from_second(seconds)
            .map_err(|_| Error::BadInput("the PBF replication timestamp is out of range".into()))?
            .to_zoned(jiff::tz::TimeZone::UTC)
            .date()
    };
    build_asset(
        input,
        output,
        &date.to_string(),
        Layout {
            verify_points,
            ..Layout::default()
        },
    )
}

fn build_asset(input: &Path, output: &Path, date: &str, layout: Layout) -> Result<()> {
    fs::create_dir_all(output).at("failed to create", output)?;
    let scratch = Scratch::create(output.join(format!(".areas-{}", uuid::Uuid::new_v4())))?;
    let progress = Progress::new(
        Arc::new(TerminalObserver::new()),
        Arc::new(AtomicBool::new(false)),
    );
    let (mut candidates, shapes, issues) = gather(input, &scratch, &progress)?;
    let original = candidates
        .iter()
        .map(BoundaryCandidate::atom_source_name)
        .collect::<BTreeSet<_>>();
    let unmatched_levels = assign_layers_by_containment(&mut candidates, &shapes);
    candidates.sort_unstable_by_key(BoundaryCandidate::atom_source);
    let kept = candidates
        .iter()
        .map(BoundaryCandidate::atom_source_name)
        .collect::<BTreeSet<_>>();
    let mut omitted = issues.rejected;
    omitted.extend(
        original
            .difference(&kept)
            .map(|id| (id.clone(), "excluded by the admin level table".to_string())),
    );
    write_asset(
        output,
        date,
        &candidates,
        &shapes,
        &scratch,
        layout,
        Report {
            omitted,
            repairs: issues.repairs,
            unmatched_levels,
            ..Report::default()
        },
    )
}

#[derive(Default, Serialize)]
struct Report {
    omitted: BTreeMap<String, String>,
    repairs: BTreeMap<String, Vec<String>>,
    unmatched_levels: Vec<String>,
    distinct_block_chains: u64,
    atoms: u64,
    distinct_chains: u64,
    clipped_edges: u64,
    border_cells: u64,
    max_leaf_edges: usize,
    repeated_area_row_bytes: u64,
    included_areas: usize,
    plain_zstd_19_bytes: u64,
    lane_delta_zstd_9_bytes: u64,
    verification: overlay::VerificationReport,
}

pub(super) fn read_atom_block(
    compressed: &[u8],
    decoded_bytes: u64,
    compression: Compression,
) -> Result<AtomBlock> {
    let read_error = |_| Error::Decode("invalid compressed atom block");
    let decoder = zstd::stream::read::Decoder::new(compressed).map_err(read_error)?;
    let limit = decoded_bytes
        .checked_add(1)
        .ok_or(Error::Decode("atom block size overflows"))?;
    let mut data = Vec::new();
    decoder
        .take(limit)
        .read_to_end(&mut data)
        .map_err(read_error)?;
    if data.len() as u64 != decoded_bytes {
        return Err(Error::Decode(
            "an atom block does not match its decoded size",
        ));
    }
    match compression {
        Compression::Plain => AtomBlock::decode(&data),
        Compression::LaneDelta => {
            let mut interleaved = vec![0; data.len()];
            let mut filtered = data.into_iter();
            for lane in 0..COMPRESSION_LANES {
                let mut previous = 0u8;
                for byte in interleaved.iter_mut().skip(lane).step_by(COMPRESSION_LANES) {
                    previous = previous.wrapping_add(
                        filtered
                            .next()
                            .ok_or(Error::Decode("truncated atom delta lanes"))?,
                    );
                    *byte = previous;
                }
            }
            AtomBlock::decode(&interleaved)
        }
    }
}

fn gather(
    input: &Path,
    scratch: &Arc<Scratch>,
    progress: &Progress,
) -> Result<(Vec<BoundaryCandidate>, Shapes, AssetIssues)> {
    let mut node_blobs = Vec::new();
    let mut way_blobs = Vec::new();
    let mut relations = Vec::new();
    let mut issues = AssetIssues::default();
    for_each_block(
        input,
        progress,
        BuildStage::Scan,
        None,
        |offset, block| {
            let nodes = block.groups().any(|group| {
                group.dense_nodes().next().is_some() || group.nodes().next().is_some()
            });
            let ways = block.groups().any(|group| group.ways().next().is_some());
            let mut linear_relations = Vec::new();
            let areas = block
                .groups()
                .flat_map(|group| group.relations())
                .filter(|relation| {
                    relation
                        .tags()
                        .any(|(key, _)| matches!(key, "boundary" | "place"))
                })
                .filter_map(|relation| {
                    let tags = collect_clean_tags(relation.tags());
                    if !has_area_tags(&tags) || !is_area_relation(&tags) {
                        return None;
                    }
                    if matches!(
                        tags.get("type").map(String::as_str),
                        Some("linestring" | "multilinestring")
                    ) {
                        linear_relations.push(relation.id());
                        return None;
                    }
                    let (members, label) = relation_members(&relation);
                    (!members.is_empty()).then(|| BoundaryRelationStub {
                        object_id: relation.id(),
                        members,
                        label,
                        tags: boundary_tags(&tags),
                    })
                })
                .collect::<Vec<_>>();
            Ok((offset, nodes, ways, areas, linear_relations))
        },
        |(offset, nodes, ways, areas, linear_relations)| {
            if nodes {
                node_blobs.push(offset);
            }
            if ways {
                way_blobs.push(offset);
            }
            relations.extend(areas);
            issues
                .rejected
                .extend(linear_relations.into_iter().map(|id| {
                    (
                        format!("relation:{id}"),
                        "explicitly linear relation has no area".to_string(),
                    )
                }));
            Ok(())
        },
    )?;
    let members: HashSet<_> = required_boundary_way_ids(&relations);
    let memory = Budget::unlimited();
    let needed = NodeSet::new(&memory);
    let mut ways = Vec::new();
    for_each_block(
        input,
        progress,
        BuildStage::BoundaryMembers,
        Some(&way_blobs),
        |_, block| {
            block
                .groups()
                .flat_map(|group| group.ways())
                .filter_map(|way| {
                    let tags = way
                        .tags()
                        .any(|(key, _)| matches!(key, "boundary" | "place"))
                        .then(|| collect_clean_tags(way.tags()))
                        .filter(has_area_tags);
                    let member = members.contains(&way.id());
                    if !member && tags.is_none() {
                        return None;
                    }
                    let refs = way.refs().collect::<Vec<_>>();
                    let tags = tags
                        .filter(|_| refs.len() >= 4 && refs.first() == refs.last())
                        .map(|tags| boundary_tags(&tags));
                    (member || tags.is_some()).then_some(Way {
                        id: way.id(),
                        refs,
                        tags,
                    })
                })
                .map(|way| {
                    needed.mark(&way.refs)?;
                    Ok(way)
                })
                .collect::<Result<Vec<_>>>()
        },
        |block| {
            ways.extend(block);
            Ok(())
        },
    )?;
    drop(members);
    let slots = Slots::new(needed.len(), true, &memory, scratch)?;
    let (locations, _) = locations::load(input, &node_blobs, needed, &[], slots, progress)?;
    ways.sort_unstable_by_key(|way| way.id);
    let find = |id| {
        ways.binary_search_by_key(&id, |way| way.id)
            .ok()
            .map(|at| &ways[at])
    };
    let line = |way: &Way| {
        way.refs
            .iter()
            .map(|&node_id| {
                let location = locations.get(node_id)?;
                Some(Vertex {
                    node_id,
                    lon: location.lon(),
                    lat: location.lat(),
                })
            })
            .collect::<Option<Vec<_>>>()
    };
    progress.start(BuildStage::Boundaries, None)?;
    let mut builder = BoundaryBuilder::new(scratch)?;
    let mut batch = Vec::new();
    let mut vertices = 0;
    for way in &ways {
        if let Some(tags) = &way.tags {
            let Some(line) = line(way) else {
                issues.rejected.insert(
                    format!("way:{}", way.id),
                    "missing boundary vertices".to_string(),
                );
                continue;
            };
            vertices += line.len();
            batch.push(BoundaryWay {
                object_id: way.id,
                tags: tags.clone(),
                vertices: line,
            });
            if vertices >= BATCH_VERTICES {
                builder.add_asset_ways(&batch, &mut issues)?;
                batch.clear();
                vertices = 0;
            }
        }
    }
    builder.add_asset_ways(&batch, &mut issues)?;
    let mut start = 0;
    let mut vertices = 0;
    for (at, relation) in relations.iter().enumerate() {
        vertices += relation
            .members
            .iter()
            .filter_map(|member| find(member.way_id))
            .map(|way| way.refs.len())
            .sum::<usize>();
        if vertices >= BATCH_VERTICES {
            builder.add_asset_relations(
                &relations[start..=at],
                |id| Ok(find(id).and_then(line)),
                &mut issues,
            )?;
            start = at + 1;
            vertices = 0;
        }
    }
    builder.add_asset_relations(
        &relations[start..],
        |id| Ok(find(id).and_then(line)),
        &mut issues,
    )?;
    progress.finish(BuildStage::Boundaries);
    let (candidates, shapes) = builder.into_parts()?;
    Ok((candidates, shapes, issues))
}

fn write_asset(
    output: &Path,
    date: &str,
    candidates: &[BoundaryCandidate],
    shapes: &Shapes,
    scratch: &Arc<Scratch>,
    layout: Layout,
    mut report: Report,
) -> Result<()> {
    let stem = format!("admin-areas-{date}");
    let index_name = format!("{stem}.index");
    let index_path = output.join(&index_name);
    let sums_path = output.join("SHA256SUMS");
    let report_name = format!("{stem}.report.json");
    let report_path = output.join(&report_name);
    let create = |path: &Path| {
        if path.try_exists().at("failed to check", path)? {
            return Err(Error::BadInput(format!(
                "{} already exists. Use a new output directory",
                path.display()
            )));
        }
        tempfile::NamedTempFile::new_in(output).at("failed to create", output)
    };
    let mut index_file = create(&index_path)?;
    let mut sums_file = create(&sums_path)?;
    let mut report_file = create(&report_path)?;
    let mut subdivisions = BTreeMap::<String, BTreeSet<&str>>::new();
    for code in candidates
        .iter()
        .filter_map(BoundaryCandidate::subdivision_code)
    {
        if let Some((country, _)) = code.split_once('-') {
            subdivisions
                .entry(country.to_owned())
                .or_default()
                .insert(code);
        }
    }
    let mut index = Index {
        version: FORMAT_VERSION,
        compression: Compression::Plain,
        entries: candidates.len(),
        parts: Vec::new(),
        subdivisions: subdivisions
            .into_iter()
            .map(|(country, codes)| (country, codes.len()))
            .collect(),
        blocks: Vec::new(),
    };
    let mut parts = Vec::new();
    let mut part: Option<Part> = None;
    let data_path = output.join(part_name(&stem, 0));
    let mut raw = Vec::new();
    let mut filtered = Vec::new();
    let mut staged = Spool::create(scratch, "atom-compression")?;
    let mut used_areas = BTreeSet::new();
    let mut compressor = zstd::bulk::Compressor::new(COMPRESSION_LEVEL)
        .at("failed to create compressor for", &data_path)?;
    let mut delta_compressor =
        zstd::bulk::Compressor::new(9).at("failed to create compressor for", &data_path)?;
    let totals = overlay::blocks(
        candidates,
        shapes,
        scratch,
        layout.verify_points,
        |block, counts| {
            raw.clear();
            report.repeated_area_row_bytes += block.encode(&mut raw)?;
            used_areas.extend(block.areas().iter().map(BoundaryCandidate::atom_source));
            report.distinct_block_chains += block.chains.len() as u64;
            report.clipped_edges += counts.edges;
            report.border_cells += counts.border_cells;
            report.max_leaf_edges = report.max_leaf_edges.max(counts.max_leaf_edges);
            filtered.clear();
            for lane in 0..COMPRESSION_LANES {
                let mut previous = 0u8;
                for &byte in raw.iter().skip(lane).step_by(COMPRESSION_LANES) {
                    filtered.push(byte.wrapping_sub(previous));
                    previous = byte;
                }
            }
            let lanes = delta_compressor
                .compress(&filtered)
                .at("failed to compress", &data_path)?;
            report.lane_delta_zstd_9_bytes += lanes.len() as u64;
            let plain = compressor
                .compress(&raw)
                .at("failed to compress", &data_path)?;
            report.plain_zstd_19_bytes += plain.len() as u64;
            let first = block
                .cells
                .first()
                .ok_or(Error::Decode("an atom block has no cells"))?
                .first;
            let bounds = block
                .cells
                .iter()
                .fold(Bounds::cell(first), |bounds, span| {
                    bounds
                        .union(Bounds::cell(span.first))
                        .union(Bounds::cell(span.last))
                });
            let [west, south, east, north] = cell_box(first);
            let lon = i32::midpoint(west, east);
            let lat = i32::midpoint(south, north);
            let decoded = read_atom_block(&plain, raw.len() as u64, Compression::Plain)?;
            let source_ids = |rows: Option<Vec<&BoundaryCandidate>>| {
                rows.map(|areas| {
                    areas
                        .into_iter()
                        .map(BoundaryCandidate::atom_source)
                        .collect::<Vec<_>>()
                })
            };
            if decoded.key() != block.key()
                || source_ids(decoded.containing_areas(lon, lat))
                    != source_ids(block.containing_areas(lon, lat))
                || source_ids(decoded.areas_in_cell(first))
                    != source_ids(block.areas_in_cell(first))
            {
                return Err(Error::Decode("atom block lookup changed during encoding"));
            }
            staged.write(&EncodedBlock {
                bounds,
                decoded_bytes: raw.len() as u64,
                plain,
                lanes,
            })
        },
    )?;
    report.atoms = totals.atoms;
    report.distinct_chains = totals.chains;
    report.verification = totals.verification;
    report.included_areas = used_areas.len();
    for candidate in candidates {
        if used_areas.contains(&candidate.atom_source()) {
            raw.clear();
            candidate.encode_atom_row(&mut raw);
            report.repeated_area_row_bytes -=
                raw.len() as u64 + u64::from(candidate.atom_coverage_centroid().is_some()) * 16;
        } else {
            report.omitted.insert(
                candidate.atom_source_name(),
                "the repaired outline covers no atom".to_string(),
            );
        }
    }
    index.entries = report.included_areas;
    if u128::from(report.plain_zstd_19_bytes) * 4 > u128::from(report.lane_delta_zstd_9_bytes) * 5 {
        index.compression = Compression::LaneDelta;
    }
    for staged in staged.into_reader()? {
        let EncodedBlock {
            bounds,
            decoded_bytes,
            plain,
            lanes,
        } = staged?;
        let compressed = match index.compression {
            Compression::Plain => plain,
            Compression::LaneDelta => lanes,
        };
        let bytes = compressed.len() as u64;
        if bytes >= layout.part_bytes {
            return Err(Error::BadInput(format!(
                "an admin areas block of {bytes} bytes exceeds the data part limit of {} bytes",
                layout.part_bytes
            )));
        }
        if part
            .as_ref()
            .is_none_or(|part| part.bytes + bytes >= layout.part_bytes)
        {
            if let Some(part) = part.take() {
                parts.push(part.finish(&mut index.parts, &mut sums_file, &sums_path)?);
            }
            let name = part_name(&stem, parts.len());
            let path = output.join(&name);
            part = Some(Part {
                file: BufWriter::new(create(&path)?),
                path,
                name,
                bytes: 0,
                sha: Sha256::new(&SHA256),
            });
        }
        let part = part.as_mut().expect("a block has an open data part");
        let mut block_sha = Sha256::new(&SHA256);
        block_sha.update(&compressed);
        part.sha.update(&compressed);
        part.file
            .write_all(&compressed)
            .at("failed to write", &part.path)?;
        index.blocks.push(Block {
            bounds,
            part: parts.len(),
            offset: part.bytes,
            bytes,
            decoded_bytes,
            sha256: pinned::hex(block_sha),
        });
        part.bytes += bytes;
    }
    if let Some(part) = part {
        parts.push(part.finish(&mut index.parts, &mut sums_file, &sums_path)?);
    }
    let bytes = serde_json::to_vec(&index)?;
    index_file
        .write_all(&bytes)
        .at("failed to write", &index_path)?;
    let mut index_sha = Sha256::new(&SHA256);
    index_sha.update(&bytes);
    writeln!(sums_file, "{}  {index_name}", pinned::hex(index_sha))
        .at("failed to write", &sums_path)?;
    let report_bytes = serde_json::to_vec_pretty(&report)?;
    report_file
        .write_all(&report_bytes)
        .at("failed to write", &report_path)?;
    let mut report_sha = Sha256::new(&SHA256);
    report_sha.update(&report_bytes);
    writeln!(sums_file, "{}  {report_name}", pinned::hex(report_sha))
        .at("failed to write", &sums_path)?;
    parts.extend([
        (report_file, report_path.clone()),
        (sums_file, sums_path),
        (index_file, index_path),
    ]);
    for (file, path) in parts {
        file.persist_noclobber(&path)
            .map_err(|error| Error::io_path("failed to publish", &path, error.error))?;
    }
    let data_bytes: u64 = index.parts.iter().sum();
    eprintln!(
        "Wrote {} areas in {} blocks. Index {} bytes, data {data_bytes} bytes.",
        index.entries,
        index.blocks.len(),
        bytes.len()
    );
    let checked = report.verification.global.checked
        + report.verification.by_area.checked
        + report.verification.near_boundary.checked;
    let mismatched = report.verification.global.mismatched
        + report.verification.by_area.mismatched
        + report.verification.near_boundary.mismatched;
    if report.max_leaf_edges > overlay::MAX_BORDER_CELL_EDGES {
        return Err(Error::BadGeometry(format!(
            "atom cell holds {} edges at the grid limit, above {}. See {}",
            report.max_leaf_edges,
            overlay::MAX_BORDER_CELL_EDGES,
            report_path.display()
        )));
    }
    if mismatched != 0 || checked != layout.verify_points {
        return Err(Error::BadGeometry(format!(
            "atom validation checked {checked} of {} points with {mismatched} mismatches. See {}",
            layout.verify_points,
            report_path.display()
        )));
    }
    Ok(())
}

struct EncodedBlock {
    bounds: Bounds,
    decoded_bytes: u64,
    plain: Vec<u8>,
    lanes: Vec<u8>,
}

impl Spill for EncodedBlock {
    fn encode(&self, out: &mut Vec<u8>) {
        for bound in [
            self.bounds.west,
            self.bounds.south,
            self.bounds.east,
            self.bounds.north,
        ] {
            put_f64(out, bound);
        }
        put_u64(out, self.decoded_bytes);
        put_bytes(out, &self.plain);
        put_bytes(out, &self.lanes);
    }

    fn decode(input: &mut &[u8]) -> Result<Self> {
        let bounds = Bounds {
            west: get_f64(input)?,
            south: get_f64(input)?,
            east: get_f64(input)?,
            north: get_f64(input)?,
        };
        Ok(Self {
            bounds,
            decoded_bytes: get_u64(input)?,
            plain: get_bytes(input)?.to_vec(),
            lanes: get_bytes(input)?.to_vec(),
        })
    }
}

struct Part {
    file: BufWriter<tempfile::NamedTempFile>,
    path: std::path::PathBuf,
    name: String,
    bytes: u64,
    sha: Sha256,
}

impl Part {
    fn finish(
        self,
        sizes: &mut Vec<u64>,
        sums: &mut tempfile::NamedTempFile,
        sums_path: &Path,
    ) -> Result<(tempfile::NamedTempFile, std::path::PathBuf)> {
        let file = self
            .file
            .into_inner()
            .map_err(|error| Error::io_path("failed to write", &self.path, error.into_error()))?;
        sizes.push(self.bytes);
        writeln!(sums, "{}  {}", pinned::hex(self.sha), self.name)
            .at("failed to write", sums_path)?;
        Ok((file, self.path))
    }
}

#[cfg(test)]
#[test]
fn areas_build_lists_checksums_for_the_release_files() {
    use super::test_pbf::{node, way, write_pbf};
    use crate::test_support::TempDir;

    let temp = TempDir::new("areas-release");
    let input = temp.join("planet.osm.pbf");
    let output = temp.join("release");
    write_pbf(
        &input,
        &[
            vec![
                node(1, 0.0, 0.0, &[]),
                node(2, 0.0, 1.0, &[]),
                node(3, 1.0, 0.0, &[]),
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
