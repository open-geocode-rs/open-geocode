use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::Mutex,
};

use rayon::prelude::*;
use ring::digest::{Context as Sha256, SHA256};
use serde::Serialize;
use serde_json::Value;

use crate::{
    builder::{
        osm::containment::{self, BoxOverlap},
        places::overture::{cutline_polygons, encode_cutline},
        progress::Progress,
    },
    error::{Error, IoPathExt, Result},
    memory::MemoryBudget,
    pack::areas::{
        Frame,
        block::{AtomBlock, CoordinateUse, FRAME_COLUMNS, FRAME_ROWS},
    },
    pinned,
    search::structured::cell_box,
};

use super::{Pin, fetch, frame, locations};

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct Held {
    pub points: BTreeSet<String>,
    pub overlaps: BTreeSet<String>,
}

#[derive(Debug, Default, Serialize, PartialEq, Eq)]
pub struct Cover {
    pub asset: String,
    pub outlines_sha256: String,
    pub regions: BTreeMap<String, Held>,
    pub subdivisions: BTreeMap<String, BTreeSet<String>>,
}

#[derive(Default)]
struct Counts {
    overlapping: BTreeSet<(usize, String)>,
    points: BTreeMap<String, Vec<[f64; 2]>>,
    subdivisions: BTreeMap<String, BTreeSet<String>>,
}

impl Counts {
    fn merge(&mut self, other: Self) {
        self.overlapping.extend(other.overlapping);
        for (code, points) in other.points {
            self.points.entry(code).or_default().extend(points);
        }
        for (country, codes) in other.subdivisions {
            self.subdivisions.entry(country).or_default().extend(codes);
        }
    }
}

struct Outline {
    region: usize,
    bounds: [f64; 4],
    shape: Vec<u8>,
}

fn outlines(path: &Path) -> Result<(String, Vec<String>, Vec<Outline>)> {
    let bytes = std::fs::read(path).at("failed to read", path)?;
    let invalid = || {
        Error::BadInput(format!(
            "{} must be the catalog's outline snapshot, a regions object of GeoJSON polygons by region id",
            path.display()
        ))
    };
    let json: Value = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    let regions = json
        .get("regions")
        .and_then(Value::as_object)
        .ok_or_else(invalid)?;
    let mut ids = Vec::with_capacity(regions.len());
    let mut shapes = Vec::new();
    for (id, geometry) in regions {
        for polygon in cutline_polygons(geometry).ok_or_else(invalid)? {
            let (bounds, shape) = encode_cutline(polygon).ok_or_else(invalid)?;
            shapes.push(Outline {
                region: ids.len(),
                bounds,
                shape,
            });
        }
        ids.push(id.clone());
    }
    let mut sha = Sha256::new(&SHA256);
    sha.update(&bytes);
    Ok((pinned::hex(sha), ids, shapes))
}

fn frame_bounds([row, column]: [u32; 2]) -> [f64; 4] {
    let mut bounds = [180.0_f64, 90.0_f64, -180.0_f64, -90.0_f64];
    for cell_row in row * FRAME_ROWS..(row + 1) * FRAME_ROWS {
        for cell_column in [column * FRAME_COLUMNS, (column + 1) * FRAME_COLUMNS - 1] {
            let [west, south, east, north] =
                cell_box((cell_row << 16) | cell_column).map(locations::degrees);
            bounds = [
                bounds[0].min(west),
                bounds[1].min(south),
                bounds[2].max(east),
                bounds[3].max(north),
            ];
        }
    }
    bounds
}

fn relation(outlines: &[&Outline], bounds: [f64; 4]) -> BoxOverlap {
    let mut best = BoxOverlap::Outside;
    for outline in outlines {
        match containment::box_overlap(&outline.shape, bounds) {
            BoxOverlap::Inside => return BoxOverlap::Inside,
            BoxOverlap::Partly => best = BoxOverlap::Partly,
            BoxOverlap::Outside => {}
        }
    }
    best
}

fn overlaps_bounds(outline: &Outline, bounds: [f64; 4]) -> bool {
    outline.bounds[0] <= bounds[2]
        && bounds[0] <= outline.bounds[2]
        && outline.bounds[1] <= bounds[3]
        && bounds[1] <= outline.bounds[3]
}

fn block_counts(
    rows: &[super::super::boundary::BoundaryCandidate],
    frames: &[Frame<'_>],
    outlines: &[Outline],
    regions: usize,
) -> Result<Counts> {
    let mut counts = Counts::default();
    let codes = rows
        .iter()
        .map(|row| {
            row.iso_codes()
                .map(str::to_ascii_uppercase)
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    for (code, point) in rows.iter().filter_map(|row| row.own_iso_point()) {
        counts
            .points
            .entry(code.to_ascii_uppercase())
            .or_default()
            .push(point);
    }
    for code in codes.iter().flatten().filter(|code| code.contains('-')) {
        let country = code
            .split_once('-')
            .map_or(code.as_str(), |(country, _)| country);
        counts
            .subdivisions
            .entry(country.to_owned())
            .or_default()
            .insert(code.clone());
    }
    for frame in frames {
        let geometry = AtomBlock::decode_geometry(
            &frame::decode_frame(frame.bytes, frame.decoded)?,
            vec![(); rows.len()],
            CoordinateUse::Crossing,
        )?;
        let bounds = frame_bounds(frame.key);
        let mut near = vec![Vec::new(); regions];
        for outline in outlines
            .iter()
            .filter(|outline| overlaps_bounds(outline, bounds))
        {
            near[outline.region].push(outline);
        }
        let framed = near
            .iter()
            .enumerate()
            .filter(|(_, outlines)| !outlines.is_empty())
            .map(|(region, outlines)| (region, outlines, relation(outlines, bounds)))
            .filter(|(_, _, overlap)| *overlap != BoxOverlap::Outside)
            .collect::<Vec<_>>();
        for ([first, last], areas) in geometry.cell_areas() {
            let mut held = BTreeSet::new();
            for area in areas {
                let Some(codes) = codes.get(area as usize) else {
                    return Err(Error::Decode("atom chain names a missing area row"));
                };
                held.extend(codes.iter().map(String::as_str));
            }
            if held.is_empty() {
                continue;
            }
            for &(region, outlines, overlap) in &framed {
                let touched = overlap == BoxOverlap::Inside
                    || (first..=last).any(|key| {
                        relation(outlines, cell_box(key).map(locations::degrees))
                            != BoxOverlap::Outside
                    });
                if touched {
                    counts
                        .overlapping
                        .extend(held.iter().map(|&code| (region, code.to_owned())));
                }
            }
        }
    }
    Ok(counts)
}

pub(super) fn cover(
    cache: &Path,
    pin: &Pin,
    outlines_path: &Path,
    progress: &Progress,
) -> Result<Cover> {
    let (outlines_sha256, ids, outlines) = outlines(outlines_path)?;
    let (blocks, _) = fetch(cache, pin, progress, |_| true)?;
    let budget = MemoryBudget::unlimited();
    let total = Mutex::new(Counts::default());
    blocks.par_iter().try_for_each(|block| -> Result<()> {
        progress.check()?;
        let (_working, bytes) = block.read_admitted(cache, &budget, true)?;
        let (rows, frames) = frame::open(&bytes, block.decoded_bytes)?;
        let counts = block_counts(&rows, &frames, &outlines, ids.len())?;
        total
            .lock()
            .map_err(|_| Error::Decode("cover lock poisoned"))?
            .merge(counts);
        Ok(())
    })?;
    let total = total
        .into_inner()
        .map_err(|_| Error::Decode("cover lock poisoned"))?;
    let mut held = vec![Held::default(); ids.len()];
    for (region, code) in total.overlapping {
        held[region].overlaps.insert(code);
    }
    for (code, points) in &total.points {
        for outline in &outlines {
            if points.iter().any(|&[lon, lat]| {
                overlaps_bounds(outline, [lon, lat, lon, lat])
                    && containment::covers(&outline.shape, lon, lat)
            }) {
                held[outline.region].points.insert(code.clone());
            }
        }
    }
    Ok(Cover {
        asset: pin.release.clone(),
        outlines_sha256,
        regions: ids.into_iter().zip(held).collect(),
        subdivisions: total.subdivisions,
    })
}
