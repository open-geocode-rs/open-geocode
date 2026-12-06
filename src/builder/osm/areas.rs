use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs,
    io::{BufWriter, Write},
    path::Path,
    sync::{Arc, atomic::AtomicBool},
};

use geo::Rect;
use ring::digest::{Context as Sha256, SHA256};
use serde::{Deserialize, Serialize};

use crate::{
    builder::progress::{BuildStage, Progress, TerminalObserver},
    error::{Error, IoPathExt, Result},
    extsort::Scratch,
    memory::Budget,
    pinned,
    util::hilbert::hilbert_key,
};

use super::{
    address::collect_clean_tags,
    boundary::{
        BoundaryBuilder, BoundaryCandidate, BoundaryRelationStub, BoundaryWay, Vertex,
        boundary_tags, has_area_tags, required_boundary_way_ids,
    },
    containment::{Shapes, fixed},
    locations::{self, NodeSet, Slots},
    pbf::for_each_block,
    scan::{is_area_relation, relation_members},
};

const FORMAT_VERSION: u32 = 1;
const COMPRESSION_LEVEL: i32 = 9;
const COMPRESSION_LANES: usize = 8;
const PART_BYTES: u64 = 1 << 30;
const TARGET_BLOCK_BYTES: usize = 1 << 20;
const BATCH_VERTICES: usize = 2 << 20;

#[derive(Clone, Copy, Deserialize, Serialize)]
struct Bounds {
    west: f64,
    south: f64,
    east: f64,
    north: f64,
}

impl Bounds {
    fn of(rect: Rect<f64>) -> Self {
        Self {
            west: rect.min().x,
            south: rect.min().y,
            east: rect.max().x,
            north: rect.max().y,
        }
    }

    fn union(self, other: Self) -> Self {
        Self {
            west: self.west.min(other.west),
            south: self.south.min(other.south),
            east: self.east.max(other.east),
            north: self.north.max(other.north),
        }
    }

    fn hilbert(self) -> u64 {
        hilbert_key(
            fixed(f64::midpoint(self.west, self.east)),
            fixed(f64::midpoint(self.south, self.north)),
        )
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
    entries: usize,
    parts: Vec<u64>,
    subdivisions: BTreeMap<String, usize>,
    blocks: Vec<Block>,
}

#[derive(Clone, Copy)]
struct Layout {
    block_bytes: usize,
    part_bytes: u64,
}

impl Default for Layout {
    fn default() -> Self {
        Self {
            block_bytes: TARGET_BLOCK_BYTES,
            part_bytes: PART_BYTES,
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
    build_asset(input, output, &date.to_string(), Layout::default())
}

fn build_asset(input: &Path, output: &Path, date: &str, layout: Layout) -> Result<()> {
    fs::create_dir_all(output).at("failed to create", output)?;
    let scratch = Scratch::create(output.join(format!(".areas-{}", uuid::Uuid::new_v4())))?;
    let progress = Progress::new(
        Arc::new(TerminalObserver::new()),
        Arc::new(AtomicBool::new(false)),
    );
    let (candidates, shapes) = gather(input, &scratch, &progress)?;
    write_asset(output, date, candidates, &shapes, layout)
}

fn gather(
    input: &Path,
    scratch: &Arc<Scratch>,
    progress: &Progress,
) -> Result<(Vec<BoundaryCandidate>, Shapes)> {
    let mut node_blobs = Vec::new();
    let mut way_blobs = Vec::new();
    let mut relations = Vec::new();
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
                    let (members, label) = relation_members(&relation);
                    (!members.is_empty()).then(|| BoundaryRelationStub {
                        object_id: relation.id(),
                        members,
                        label,
                        tags: boundary_tags(&tags),
                    })
                })
                .collect::<Vec<_>>();
            Ok((offset, nodes, ways, areas))
        },
        |(offset, nodes, ways, areas)| {
            if nodes {
                node_blobs.push(offset);
            }
            if ways {
                way_blobs.push(offset);
            }
            relations.extend(areas);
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
        if let Some(tags) = &way.tags
            && let Some(line) = line(way)
        {
            vertices += line.len();
            batch.push(BoundaryWay {
                object_id: way.id,
                tags: tags.clone(),
                vertices: line,
            });
            if vertices >= BATCH_VERTICES {
                builder.add_ways(&batch)?;
                batch.clear();
                vertices = 0;
            }
        }
    }
    builder.add_ways(&batch)?;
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
            builder.add_relations(&relations[start..=at], |id| Ok(find(id).and_then(line)))?;
            start = at + 1;
            vertices = 0;
        }
    }
    builder.add_relations(&relations[start..], |id| Ok(find(id).and_then(line)))?;
    progress.finish(BuildStage::Boundaries);
    builder.into_parts()
}

fn write_asset(
    output: &Path,
    date: &str,
    mut candidates: Vec<BoundaryCandidate>,
    shapes: &Shapes,
    layout: Layout,
) -> Result<()> {
    let stem = format!("admin-areas-{date}");
    let index_name = format!("{stem}.index");
    let index_path = output.join(&index_name);
    let sums_path = output.join("SHA256SUMS");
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
    candidates.sort_by_cached_key(|candidate| Bounds::of(candidate.bounds()).hilbert());
    let mut raw = Vec::new();
    let mut entry = Vec::new();
    let mut bounds: Option<Bounds> = None;
    let mut filtered = Vec::new();
    let mut compressor = zstd::bulk::Compressor::new(COMPRESSION_LEVEL)
        .at("failed to create compressor for", &data_path)?;
    let mut write_block = |raw: &[u8], bounds| -> Result<()> {
        filtered.clear();
        for lane in 0..COMPRESSION_LANES {
            let mut previous = 0u8;
            for &byte in raw.iter().skip(lane).step_by(COMPRESSION_LANES) {
                filtered.push(byte.wrapping_sub(previous));
                previous = byte;
            }
        }
        let compressed = compressor
            .compress(&filtered)
            .at("failed to compress", &data_path)?;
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
            decoded_bytes: raw.len() as u64,
            sha256: pinned::hex(block_sha),
        });
        part.bytes += bytes;
        Ok(())
    };
    for candidate in candidates {
        let area = Bounds::of(candidate.bounds());
        entry.clear();
        candidate.encode_with_shape(shapes, &mut entry)?;
        if let Some(block) = bounds
            && raw.len() + entry.len() > layout.block_bytes
        {
            write_block(&raw, block)?;
            raw.clear();
            bounds = None;
        }
        raw.extend_from_slice(&entry);
        bounds = Some(bounds.map_or(area, |block| block.union(area)));
    }
    if let Some(bounds) = bounds {
        write_block(&raw, bounds)?;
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
    parts.extend([(sums_file, sums_path), (index_file, index_path)]);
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
    Ok(())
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
        line("data.000") + &line("index"),
    );
}
