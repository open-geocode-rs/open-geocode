use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::{self, File},
    io::{self, BufRead, BufReader, BufWriter, Write},
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicBool},
};

use rayon::prelude::*;
use ring::digest::{Context as Sha256, SHA256};
use serde::{Deserialize, Serialize};

use crate::{
    builder::progress::{Progress, TerminalObserver},
    error::{Error, IoPathExt, Result},
    extsort::Scratch,
    memory::{Budget, Reservation},
    pinned,
    record::PlaceLayer,
    search::structured::{cell, cell_box},
};

mod block;
mod cover;
mod evidence;
mod faces;
mod frame;
mod geometry;
mod nesting;
mod osmium;
mod overlay;
mod reader;
#[cfg(test)]
mod reference;
pub(crate) mod runtime;
mod samples;
mod scalar;
pub(super) use evidence::{Evidence, SampledHouse, SettlementPoint};
use nesting::ChainCheck;
pub use nesting::ChainReport;
use reader::CachedBlock;
pub(super) use reader::{AtomFiles, AtomIndex, CacheOrder};
#[cfg(test)]
mod arithmetic_tests;
mod agreement_tests;
#[cfg(test)]
pub(crate) mod pack_tests;
#[cfg(test)]
mod tests;

pub(super) use block::{AtomBlock, block_of as atom_block_key};
pub(super) use geometry::ring_self_intersects;
pub use samples::sample_truth;

use super::{
    boundary::{BoundaryCandidate, BoundarySet, TownRule, assign_tiers, country_codes_for},
    containment::{Shapes, fixed},
    locations,
};

const FORMAT_VERSION: u32 = 3;
const FEW_HOUSES: u64 = 30;
const PART_BYTES: u64 = 1 << 30;
const MAX_VERIFY_POINTS: u64 = 100_000_000;

#[derive(Clone, Copy, Deserialize, Serialize)]
pub(super) struct Bounds {
    west: f64,
    south: f64,
    east: f64,
    north: f64,
}

impl Bounds {
    fn of(rect: geo::Rect<f64>) -> Self {
        Self {
            west: rect.min().x,
            south: rect.min().y,
            east: rect.max().x,
            north: rect.max().y,
        }
    }

    pub(super) fn array(self) -> [f64; 4] {
        [self.west, self.south, self.east, self.north]
    }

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
    entries: usize,
    parts: Vec<u64>,
    blocks: Vec<Block>,
}

#[derive(Clone, Copy)]
struct Layout<'a> {
    part_bytes: u64,
    verify_points: u64,
    continuity: Option<&'a Continuity>,
}

impl Default for Layout<'_> {
    fn default() -> Self {
        Self {
            part_bytes: PART_BYTES,
            verify_points: 0,
            continuity: None,
        }
    }
}

fn part_name(stem: &str, number: usize) -> String {
    format!("{stem}.data.{number:03}")
}

pub(super) const CACHE: &str = "admin-areas";

#[derive(Debug, Clone)]
pub struct Pin {
    pub release: String,
    pub stem: String,
    pub index_sha: String,
    pub index_bytes: u64,
    pub parts: Vec<u64>,
    pub release_base: String,
}

impl Pin {
    fn validate(&self) -> Result<()> {
        let date = self.stem.strip_prefix("admin-areas-");
        if date.is_none_or(|date| date.len() != 10 || date.parse::<jiff::civil::Date>().is_err())
            || !self
                .release
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
            || !self
                .release
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
            || self.index_bytes == 0
            || self.index_bytes >= PART_BYTES
            || self.index_sha.len() != 64
            || !self.index_sha.bytes().all(|byte| byte.is_ascii_hexdigit())
            || self
                .parts
                .iter()
                .any(|&bytes| bytes == 0 || bytes >= PART_BYTES)
        {
            return Err(Error::BadInput("the admin areas pin is invalid. Supply the release name, index size and SHA-256, and data part sizes from one release".into()));
        }
        Ok(())
    }

    fn url(&self, name: &str) -> String {
        pinned::release_url(&self.release_base, &self.release, name)
    }

    fn index_name(&self) -> String {
        format!("{}.index", self.stem)
    }
}

pub(super) struct Loaded {
    pub boundaries: BoundarySet,
    pub memory: Reservation,
    pub transferred: u64,
    pub files: AtomFiles,
}

fn fetch(
    cache: &Path,
    pin: &Pin,
    progress: &Progress,
    mut keep: impl FnMut(Bounds) -> bool,
) -> Result<(Vec<CachedBlock>, u64)> {
    pin.validate()?;
    let index_name = pin.index_name();
    let descriptor = pinned::Asset {
        release: &pin.release,
        name: &index_name,
        bytes: pin.index_bytes,
        sha256: &pin.index_sha,
    };
    let (index, mut transferred) = {
        let (bytes, transferred) = pinned::read_from(cache, &descriptor, &pin.url(&index_name))
            .map_err(|error| offline_asset_help(error, cache))?;
        (serde_json::from_slice::<Index>(&bytes)?, transferred)
    };
    let mut ends = vec![0; pin.parts.len()];
    if index.version != FORMAT_VERSION
        || index.parts != pin.parts
        || index.blocks.iter().any(|block| {
            let Some(end) = ends.get_mut(block.part) else {
                return true;
            };
            if block.offset != *end || block.bytes == 0 || block.decoded_bytes == 0 {
                return true;
            }
            let Some(next) = end.checked_add(block.bytes) else {
                return true;
            };
            *end = next;
            false
        })
        || ends != pin.parts
    {
        return Err(Error::Decode("invalid pinned admin areas index"));
    }
    let mut selected = vec![Vec::new(); pin.parts.len()];
    for block in &index.blocks {
        if keep(block.bounds) {
            selected[block.part].push(block);
        }
    }
    let agent = pinned::agent(Some(pinned::RANGE_READ_TIMEOUT));
    for (number, blocks) in selected
        .iter()
        .enumerate()
        .filter(|(_, part)| !part.is_empty())
    {
        let name = part_name(&pin.stem, number);
        let ranges = blocks
            .iter()
            .map(|block| pinned::Block {
                offset: block.offset,
                bytes: block.bytes,
                sha256: &block.sha256,
            })
            .collect::<Vec<_>>();
        transferred += pinned::cache_blocks(
            &agent,
            &cache.join(&name),
            &pin.url(&name),
            &name,
            pin.parts[number],
            &ranges,
            || progress.check(),
        )
        .map_err(|error| offline_asset_help(error, cache))?;
    }

    let blocks = selected
        .into_iter()
        .flatten()
        .map(|block| CachedBlock {
            sha256: block.sha256.clone(),
            decoded_bytes: block.decoded_bytes,
        })
        .collect();
    Ok((blocks, transferred))
}

pub(super) fn load(
    cache: &Path,
    footprints: &[super::footprint::Footprint],
    addresses: &super::footprint::Footprint,
    pin: &Pin,
    budget: &Arc<Budget>,
    progress: &Progress,
    forced: bool,
) -> Result<Loaded> {
    let intersects = |bounds| {
        footprints
            .iter()
            .any(|footprint| footprint.intersects(bounds))
    };
    let (blocks, transferred) = fetch(cache, pin, progress, |bounds| {
        intersects(bounds) || addresses.intersects(bounds)
    })?;
    let files = AtomFiles {
        footprint_frames: frame::footprint_frames(footprints),
        blocks,
    };
    let (atoms, mut memory) = files.open(cache, budget, forced, || progress.check())?;
    let mut candidates = BTreeMap::new();
    for candidate in atoms
        .rows()
        .filter(|row| intersects(Bounds::of(row.bounds())))
    {
        candidates
            .entry(candidate.atom_source())
            .or_insert(candidate);
    }
    let candidates = candidates
        .into_values()
        .map(|candidate| {
            reserve(
                &mut memory,
                candidate.heap_bytes(),
                forced,
                "reading admin areas",
            )?;
            Ok(candidate.clone())
        })
        .collect::<Result<Vec<_>>>()?;
    let boundaries = BoundarySet::from_atoms(candidates, atoms);
    Ok(Loaded {
        boundaries,
        memory,
        transferred,
        files,
    })
}

fn offline_asset_help(error: Error, cache: &Path) -> Error {
    let Error::Fetch { url, message } = error else {
        return error;
    };
    Error::Fetch {
        url,
        message: format!(
            "{message}. Install the pinned index and data parts in {}. Use `open-geocode areas build` to produce the asset from the original planet snapshot",
            cache.display()
        ),
    }
}

pub(super) fn reserve(
    memory: &mut Reservation,
    bytes: usize,
    forced: bool,
    action: &str,
) -> Result<()> {
    if bytes == 0 || memory.try_grow(bytes) {
        return Ok(());
    }
    if forced {
        memory.force_grow(bytes);
        return Ok(());
    }
    Err(Error::OutOfResources(format!(
        "{action} needs {bytes} more bytes. Raise --memory-budget-mb or pass --force"
    )))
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
    build_from(input, output, date, verify_points, None, None)
}

pub fn build_from(
    input: &Path,
    output: &Path,
    date: Option<&str>,
    verify_points: u64,
    osmium_work: Option<&Path>,
    continuity: Option<&Path>,
) -> Result<()> {
    if verify_points > MAX_VERIFY_POINTS {
        return Err(Error::BadInput(format!(
            "--verify-points must be at most {MAX_VERIFY_POINTS}"
        )));
    }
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
    build_with_options(
        input,
        output,
        &date.to_string(),
        Layout {
            verify_points,
            ..Layout::default()
        },
        osmium_work,
        continuity,
    )
}

pub use cover::{Cover, Held};

pub fn extract_areas(cache: &Path, outlines: &Path) -> Result<Cover> {
    let progress = Progress::new(
        Arc::new(TerminalObserver::new()),
        Arc::new(AtomicBool::new(false)),
    );
    cover::cover(cache, &pinned::admin_areas(), outlines, &progress)
}

pub fn prepare_outlines(input: &Path, work: &Path) -> Result<()> {
    osmium::prepare(input, work)
}

fn build_with_options(
    input: &Path,
    output: &Path,
    date: &str,
    layout: Layout<'_>,
    osmium_work: Option<&Path>,
    continuity: Option<&Path>,
) -> Result<()> {
    fs::create_dir_all(output).at("failed to create", output)?;
    let scratch = Scratch::create(output.join(format!(".areas-{}", uuid::Uuid::new_v4())))?;
    let temporary;
    let work = if let Some(work) = osmium_work {
        work
    } else {
        temporary =
            tempfile::tempdir_in(output).at("failed to create osmium work directory in", output)?;
        temporary.path()
    };
    let continuity: Option<Continuity> = continuity
        .map(|path| {
            File::open(path)
                .at("failed to open", path)
                .and_then(|file| serde_json::from_reader(BufReader::new(file)).map_err(Error::from))
        })
        .transpose()?;
    let progress = Progress::new(
        Arc::new(TerminalObserver::new()),
        Arc::new(AtomicBool::new(false)),
    );
    let osmium::Gathered {
        mut candidates,
        shapes,
        issues,
        counts,
        diagnostics,
        missing_major,
        normalized_relations,
        normalized_outlines,
        official_outlines,
    } = osmium::gather(input, work, &scratch, &progress)?;
    for candidate in &mut candidates {
        candidate.keep_informal_places_out_of_the_tiers();
    }
    let evidence = osmium::evidence(work, &progress)?;
    let towns = assign_tiers(&mut candidates, &shapes, &evidence);
    drop(evidence);
    candidates.sort_unstable_by_key(BoundaryCandidate::atom_source);
    let mut report = Report {
        osmium: osmium::VERSION,
        libosmium: osmium::LIB_VERSION,
        census: counts,
        normalized_relations,
        normalized_outlines,
        osmium_diagnostics: diagnostics,
        missing_major,
        official_outlines,
        omitted: issues.rejected,
        repairs: issues.repairs,
        countries_with_few_houses: towns
            .iter()
            .filter(|(_, rule)| rule.address_level.is_some() && rule.houses < FEW_HOUSES)
            .map(|(country, _)| country.clone())
            .collect(),
        towns,
        included_areas: candidates.len(),
        ..Report::default()
    };
    if let Some(baseline) = &continuity {
        report.continuity = Some(baseline.compare(&candidates, &shapes, &report));
    }
    if let Some(reason) = report.completeness_refusal() {
        return reject_asset(output, &format!("admin-areas-{date}"), &report, &reason);
    }
    write_asset(
        output,
        date,
        &candidates,
        &shapes,
        &scratch,
        Layout {
            continuity: continuity.as_ref(),
            ..layout
        },
        report,
    )
}

#[derive(Default, Serialize)]
struct Report {
    osmium: &'static str,
    libosmium: &'static str,
    census: BTreeMap<&'static str, usize>,
    normalized_relations: usize,
    normalized_outlines: usize,
    osmium_diagnostics: Vec<String>,
    missing_major: BTreeMap<String, String>,
    #[serde(skip)]
    official_outlines: BTreeSet<String>,
    country_points: usize,
    country_point_misses: Vec<String>,
    continuity: Option<Delta>,
    omitted: BTreeMap<String, String>,
    repairs: BTreeMap<String, Vec<String>>,
    towns: BTreeMap<String, TownRule>,
    countries_with_few_houses: Vec<String>,
    geometry_union_changes: Vec<String>,
    distinct_block_chains: u64,
    atoms: u64,
    distinct_chains: u64,
    clipped_edges: u64,
    stored_edges: u64,
    border_cells: u64,
    max_leaf_edges: usize,
    repeated_area_row_bytes: u64,
    included_areas: usize,
    verification: overlay::VerificationReport,
    named_chains: ChainReport,
}

impl Report {
    fn completeness_refusal(&self) -> Option<String> {
        if !self.census.is_empty()
            && self.census.values().sum::<usize>() != self.included_areas + self.omitted.len()
        {
            return Some("the osmium source census does not account for every area".into());
        }
        if !self.country_point_misses.is_empty() {
            return Some(format!(
                "{} country representative points did not return their country",
                self.country_point_misses.len()
            ));
        }
        if !self.missing_major.is_empty() {
            return Some(format!(
                "{} major source areas were omitted",
                self.missing_major.len()
            ));
        }
        if let Some(delta) = &self.continuity
            && !delta.missing_major.is_empty()
        {
            return Some(format!(
                "{} major areas failed the continuity gate",
                delta.missing_major.len()
            ));
        }
        if let Some(delta) = &self.continuity
            && !delta.town_level_changes.is_empty()
        {
            return Some(format!(
                "the town level changed in {}. Review the counts under \"towns\" and state the new levels in the continuity file",
                delta.town_level_changes.join(", ")
            ));
        }
        None
    }

    fn refusal(&self, verify_points: u64) -> Option<String> {
        if let Some(reason) = self.completeness_refusal() {
            return Some(reason);
        }
        if let Some(reason) = self.named_chains.refusal() {
            return Some(reason);
        }
        if self.max_leaf_edges > overlay::MAX_BORDER_CELL_EDGES {
            return Some(format!(
                "atom cell holds {} edges at the grid limit, above {}",
                self.max_leaf_edges,
                overlay::MAX_BORDER_CELL_EDGES,
            ));
        }
        let checked = self.verification.global.checked
            + self.verification.by_area.checked
            + self.verification.near_boundary.checked;
        let mismatched = self.verification.global.mismatched
            + self.verification.by_area.mismatched
            + self.verification.near_boundary.mismatched;
        (mismatched != 0 || checked != verify_points).then(|| {
            format!("atom validation checked {checked} of {verify_points} points with {mismatched} mismatches")
        })
    }
}

#[derive(Deserialize)]
struct Continuity {
    before: BTreeMap<String, String>,
    #[serde(default)]
    address_levels: BTreeMap<String, Option<u8>>,
}

#[derive(Default, Serialize)]
struct TierDelta {
    unchanged: usize,
    added: Vec<String>,
    lost: BTreeMap<String, String>,
    reclassified: BTreeMap<String, String>,
}

#[derive(Default, Serialize)]
struct Delta {
    by_tier: BTreeMap<String, TierDelta>,
    tier_changes_by_country: BTreeMap<String, Vec<TierChange>>,
    missing_major: BTreeMap<String, String>,
    town_level_changes: Vec<String>,
}

#[derive(Serialize)]
struct TierChange {
    source: String,
    from: String,
    to: &'static str,
    admin_level: Option<u8>,
}

fn major_tier(tier: &str) -> bool {
    matches!(tier, "country" | "region" | "subregion")
}

impl Continuity {
    fn compare(&self, candidates: &[BoundaryCandidate], shapes: &Shapes, report: &Report) -> Delta {
        let current = candidates
            .iter()
            .map(|candidate| (candidate.atom_source_name(), candidate))
            .filter(|(id, _)| !report.omitted.contains_key(id))
            .collect::<BTreeMap<_, _>>();
        let mut delta = Delta {
            town_level_changes: self
                .address_levels
                .iter()
                .filter(|(country, before)| {
                    let now = report.towns.get(*country);
                    now.is_some_and(|rule| rule.address_level != **before)
                })
                .map(|(country, _)| country.clone())
                .collect(),
            ..Delta::default()
        };
        for (id, candidate) in &current {
            if !self.before.contains_key(id) {
                let now = candidate.layer().as_str();
                delta
                    .by_tier
                    .entry(now.to_owned())
                    .or_default()
                    .added
                    .push(id.clone());
            }
        }
        let mut changes = Vec::new();
        for (id, previous) in &self.before {
            let tier = delta.by_tier.entry(previous.clone()).or_default();
            match current.get(id).copied() {
                Some(candidate) if candidate.layer().as_str() == previous => tier.unchanged += 1,
                Some(candidate) => {
                    let now = candidate.layer().as_str();
                    tier.reclassified.insert(id.clone(), now.to_owned());
                    changes.push((
                        candidate,
                        TierChange {
                            source: id.clone(),
                            from: previous.clone(),
                            to: now,
                            admin_level: candidate.admin_level(),
                        },
                    ));
                }
                None => {
                    let reason = report.omitted.get(id).cloned().unwrap_or_else(|| {
                        "source absent from the filtered PBF census".to_string()
                    });
                    if major_tier(previous) && report.official_outlines.contains(id) {
                        delta.missing_major.insert(id.clone(), reason.clone());
                    }
                    tier.lost.insert(id.clone(), reason);
                }
            }
        }
        if !changes.is_empty() {
            let codes =
                country_codes_for(candidates, changes.par_iter().map(|(row, _)| *row), shapes);
            for ((_, change), country) in changes.into_iter().zip(codes) {
                delta
                    .tier_changes_by_country
                    .entry(country.unwrap_or_else(|| "unknown".to_owned()))
                    .or_default()
                    .push(change);
            }
        }
        delta
    }
}

pub(super) fn read_atom_block(compressed: &[u8], decoded_bytes: u64) -> Result<AtomBlock> {
    frame::decode(compressed, decoded_bytes)
}

fn write_asset(
    output: &Path,
    date: &str,
    candidates: &[BoundaryCandidate],
    shapes: &Shapes,
    scratch: &Arc<Scratch>,
    layout: Layout<'_>,
    mut report: Report,
) -> Result<()> {
    let stem = format!("admin-areas-{date}");
    let index_name = format!("{stem}.index");
    let index_path = output.join(&index_name);
    let sums_path = output.join("SHA256SUMS");
    let report_name = format!("{stem}.report.json");
    let report_path = output.join(&report_name);
    if index_path.try_exists().at("failed to check", &index_path)? {
        return Err(output_exists(&index_path));
    }
    let resuming = match destination(&sums_path)? {
        Some(entry) if entry.is_file() => true,
        Some(_) => return Err(output_exists(&sums_path)),
        None => false,
    };
    let create = |path: &Path| {
        if !resuming && path.try_exists().at("failed to check", path)? {
            return Err(output_exists(path));
        }
        tempfile::NamedTempFile::new_in(output).at("failed to create", output)
    };
    let mut index_file = create(&index_path)?;
    let mut sums_file = create(&sums_path)?;
    let mut report_file = create(&report_path)?;
    let mut index = Index {
        version: FORMAT_VERSION,
        entries: candidates.len(),
        parts: Vec::new(),
        blocks: Vec::new(),
    };
    let mut parts = Vec::new();
    let mut part: Option<Part> = None;
    let mut used_areas = BTreeSet::new();
    let mut countries = BTreeMap::<_, Vec<_>>::new();
    for candidate in candidates
        .iter()
        .filter(|candidate| candidate.layer() == PlaceLayer::Country)
    {
        let point = candidate.representative().map(fixed);
        countries
            .entry(atom_block_key(cell(point[0], point[1])))
            .or_default()
            .push((point, candidate));
    }
    let mut raw = Vec::new();
    let mut chains = ChainCheck::default();
    let totals = overlay::blocks(
        candidates,
        shapes,
        scratch,
        layout.verify_points,
        |block, counts| {
            let encoded = frame::encode(&block)?;
            report.repeated_area_row_bytes += encoded.area_row_bytes;
            used_areas.extend(block.areas().iter().map(BoundaryCandidate::atom_source));
            report.distinct_block_chains += block.chains.len() as u64;
            report.clipped_edges += counts.edges;
            report.stored_edges += encoded.stored_edges as u64;
            report.border_cells += counts.border_cells;
            report.max_leaf_edges = report.max_leaf_edges.max(counts.max_leaf_edges);
            let compressed = encoded.bytes;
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
            let decoded = read_atom_block(&compressed, encoded.decoded)?;
            chains.block(&decoded, |candidate| Some(candidate.chain_area()));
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
            for ([x, y], country) in countries.remove(&decoded.key()).into_iter().flatten() {
                report.country_points += 1;
                if decoded
                    .containing_areas(x, y)
                    .into_iter()
                    .flatten()
                    .all(|area| area.atom_source() != country.atom_source())
                {
                    report.country_point_misses.push(country.atom_source_name());
                }
            }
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
                decoded_bytes: encoded.decoded,
                sha256: pinned::hex(block_sha),
            });
            part.bytes += bytes;
            Ok(decoded)
        },
    )?;
    report.geometry_union_changes = totals.coverage_changed;
    report.atoms = totals.atoms;
    report.distinct_chains = totals.chains;
    report.verification = totals.verification;
    let names = candidates
        .iter()
        .map(|candidate| (candidate.chain_area().key, candidate.atom_source_name()))
        .collect::<HashMap<_, _>>();
    report.named_chains = chains.finish(|key| names[&key].clone());
    let lost_during_overlay = report.included_areas != used_areas.len();
    report.included_areas = used_areas.len();
    for candidate in candidates {
        if used_areas.contains(&candidate.atom_source()) {
            raw.clear();
            candidate.encode_atom_row(&mut raw);
            report.repeated_area_row_bytes -= raw.len() as u64;
        } else {
            let id = candidate.atom_source_name();
            let cause = "the repaired outline covers no atom".to_string();
            if candidate.is_administrative()
                && (major_tier(candidate.layer().as_str())
                    || candidate.subdivision_code().is_some())
            {
                report.missing_major.insert(id.clone(), cause.clone());
            }
            report.omitted.insert(id, cause);
        }
    }
    for (_, country) in countries.into_values().flatten() {
        report.country_points += 1;
        report.country_point_misses.push(country.atom_source_name());
    }
    if lost_during_overlay && let Some(continuity) = layout.continuity {
        report.continuity = Some(continuity.compare(candidates, shapes, &report));
    }
    if let Some(reason) = report.refusal(layout.verify_points) {
        return reject_asset(output, &stem, &report, &reason);
    }
    index.entries = report.included_areas;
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
    parts.push((report_file, report_path));
    publish_asset((sums_file, sums_path), parts, (index_file, index_path))?;
    let data_bytes: u64 = index.parts.iter().sum();
    eprintln!(
        "Wrote {} areas in {} blocks. Index {} bytes, data {data_bytes} bytes.",
        index.entries,
        index.blocks.len(),
        bytes.len()
    );
    Ok(())
}

fn reject_asset(output: &Path, stem: &str, report: &Report, reason: &str) -> Result<()> {
    let mut diagnostic = tempfile::Builder::new()
        .prefix(&format!("{stem}.rejected-"))
        .suffix(".report.json")
        .tempfile_in(output)
        .at("failed to create an atom validation report in", output)?;
    serde_json::to_writer_pretty(&mut diagnostic, report)?;
    let (_, path) = diagnostic.keep().map_err(|error| {
        Error::io_path(
            "failed to keep the atom validation report in",
            output,
            error.error,
        )
    })?;
    Err(Error::BadGeometry(format!(
        "{reason}. See {}",
        path.display()
    )))
}

fn publish_asset(
    checksums: (tempfile::NamedTempFile, PathBuf),
    parts_and_report: Vec<(tempfile::NamedTempFile, PathBuf)>,
    (index, index_path): (tempfile::NamedTempFile, PathBuf),
) -> Result<()> {
    if destination(&index_path)?.is_some() {
        return Err(Error::io_path(
            "failed to publish",
            &index_path,
            io::ErrorKind::AlreadyExists.into(),
        ));
    }
    for (file, path) in std::iter::once(checksums).chain(parts_and_report) {
        match file.persist_noclobber(&path) {
            Ok(_) => (),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                if !same_output(&error.file, &path)? {
                    return Err(output_exists(&path));
                }
            }
            Err(error) => return Err(Error::io_path("failed to publish", &path, error.error)),
        }
    }
    index
        .persist_noclobber(&index_path)
        .map_err(|error| Error::io_path("failed to publish", &index_path, error.error))?;
    Ok(())
}

fn output_exists(path: &Path) -> Error {
    Error::BadInput(format!(
        "{} already exists. Use a new output directory",
        path.display()
    ))
}

fn destination(path: &Path) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(entry) => Ok(Some(entry)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Error::io_path("failed to check", path, error)),
    }
}

fn same_output(staged: &tempfile::NamedTempFile, path: &Path) -> Result<bool> {
    let Some(entry) = destination(path)? else {
        return Ok(false);
    };
    let staging_path = staged.path();
    if !entry.is_file()
        || entry.len()
            != staged
                .as_file()
                .metadata()
                .at("failed to check", staging_path)?
                .len()
    {
        return Ok(false);
    }
    let mut expected = BufReader::new(staged.reopen().at("failed to read", staging_path)?);
    let mut existing = BufReader::new(fs::File::open(path).at("failed to read", path)?);
    loop {
        let expected_bytes = expected.fill_buf().at("failed to read", staging_path)?;
        let existing_bytes = existing.fill_buf().at("failed to read", path)?;
        let length = expected_bytes.len().min(existing_bytes.len());
        if length == 0 {
            return Ok(expected_bytes.is_empty() && existing_bytes.is_empty());
        }
        if expected_bytes[..length] != existing_bytes[..length] {
            return Ok(false);
        }
        expected.consume(length);
        existing.consume(length);
    }
}

struct Part {
    file: BufWriter<tempfile::NamedTempFile>,
    path: PathBuf,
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
    ) -> Result<(tempfile::NamedTempFile, PathBuf)> {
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
