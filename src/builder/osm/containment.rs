use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{BufWriter, Write},
    sync::Arc,
};

use geo::MultiPolygon;
use memmap2::Mmap;

use crate::{
    error::{IoPathExt, Result},
    extsort::{Scratch, ScratchFile, flushed},
    geo::Extent,
    util::geo::{box_around, narrowest_box},
};

use super::locations::degrees;

const EDGES_PER_BAND: usize = 16;
const ENTRIES_PER_EDGE: usize = 4;
const HEADER_BYTES: usize = 32;
pub(crate) const SHAPES_LABEL: &str = "boundary-shapes";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ShapeRef {
    pub offset: u64,
    pub bytes: u64,
}

pub(crate) fn encode_shape(geometry: &MultiPolygon<f64>, out: &mut Vec<u8>) -> Option<()> {
    let mut coords = Vec::new();
    let mut ring_ends = Vec::new();
    let mut shells = Vec::new();
    for polygon in geometry {
        let shell = u32::try_from(ring_ends.len()).ok()?;
        for ring in std::iter::once(polygon.exterior()).chain(polygon.interiors()) {
            coords.extend(ring.0.iter().map(|coord| [fixed(coord.x), fixed(coord.y)]));
            ring_ends.push(u32::try_from(coords.len()).ok()?);
            shells.push(shell);
        }
    }
    encode_rings(&coords, &ring_ends, &shells, out)
}

pub(crate) fn encode_rings(
    coords: &[[i32; 2]],
    ring_ends: &[u32],
    shells: &[u32],
    out: &mut Vec<u8>,
) -> Option<()> {
    let (lat_lo, lat_hi) = coords
        .iter()
        .map(|[_, lat]| degrees(*lat))
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), lat| {
            (lo.min(lat), hi.max(lat))
        });
    let mut edges = Vec::new();
    let mut start = 0;
    for &end in ring_ends {
        edges.extend(start..end.saturating_sub(1));
        start = end;
    }
    let span = |edge: u32| {
        let (from, to) = (coords[edge as usize][1], coords[edge as usize + 1][1]);
        (degrees(from.min(to)), degrees(from.max(to)))
    };
    let mut bands = (edges.len() / EDGES_PER_BAND).max(1);
    let filed = loop {
        let filed = edges
            .iter()
            .map(|&edge| {
                let (low, high) = span(edge);
                (
                    band_of(low, lat_lo, lat_hi, bands),
                    band_of(high, lat_lo, lat_hi, bands),
                )
            })
            .collect::<Vec<_>>();
        let entries = filed
            .iter()
            .try_fold(0usize, |sum, (low, high)| sum.checked_add(high - low + 1))?;
        if bands == 1 || entries <= edges.len().saturating_mul(ENTRIES_PER_EDGE) {
            u32::try_from(entries).ok()?;
            break filed;
        }
        bands /= 2;
    };
    let mut band_starts = vec![0u32; bands + 1];
    for (low, high) in &filed {
        for band in *low..=*high {
            band_starts[band + 1] += 1;
        }
    }
    for band in 0..bands {
        band_starts[band + 1] += band_starts[band];
    }
    let mut next = band_starts.clone();
    let mut entries = vec![0u32; band_starts[bands] as usize];
    for (&edge, (low, high)) in edges.iter().zip(&filed) {
        for band in *low..=*high {
            entries[next[band] as usize] = edge;
            next[band] += 1;
        }
    }

    out.reserve(
        HEADER_BYTES + 8 * ring_ends.len() + 8 * coords.len() + 4 * (bands + 1 + entries.len()),
    );
    for count in [coords.len(), ring_ends.len(), bands, entries.len()] {
        out.extend_from_slice(&u32::try_from(count).ok()?.to_le_bytes());
    }
    out.extend_from_slice(&lat_lo.to_le_bytes());
    out.extend_from_slice(&lat_hi.to_le_bytes());
    for entry in ring_ends.iter().chain(shells) {
        out.extend_from_slice(&entry.to_le_bytes());
    }
    for [lon, lat] in coords {
        out.extend_from_slice(&lon.to_le_bytes());
        out.extend_from_slice(&lat.to_le_bytes());
    }
    for value in band_starts.into_iter().chain(entries) {
        out.extend_from_slice(&value.to_le_bytes());
    }
    Some(())
}

pub(crate) fn fixed(value: f64) -> i32 {
    (value * 1e7)
        .round()
        .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
}

fn band_of(lat: f64, lo: f64, hi: f64, bands: usize) -> usize {
    if hi.partial_cmp(&lo) != Some(std::cmp::Ordering::Greater) {
        return 0;
    }
    let at = ((lat - lo) / (hi - lo) * bands as f64).floor();
    if at.is_nan() || at < 0.0 {
        0
    } else {
        (at as usize).min(bands - 1)
    }
}

pub(crate) fn covers(bytes: &[u8], lon: f64, lat: f64) -> bool {
    outline_contains(bytes, lat, lat, |[start, end]| {
        let ([x0, y0], [x1, y1]) = (start.map(degrees), end.map(degrees));
        if y0 == lat && y1 == lat {
            return if (x0.min(x1)..=x0.max(x1)).contains(&lon) {
                EdgeHit::Boundary
            } else {
                EdgeHit::Miss
            };
        }
        if (y0 == lat && x0 == lon) || (y1 == lat && x1 == lon) {
            return EdgeHit::Boundary;
        }
        if (y0 > lat) == (y1 > lat) {
            return EdgeHit::Miss;
        }
        let crossing = x0 + (lat - y0) * (x1 - x0) / (y1 - y0);
        if crossing == lon {
            EdgeHit::Boundary
        } else if crossing > lon {
            EdgeHit::Cross
        } else {
            EdgeHit::Miss
        }
    })
    .covered
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum EdgeHit {
    Miss,
    Cross,
    Boundary,
}

#[derive(Default)]
struct RingHit {
    inside: bool,
    boundary: bool,
}

impl RingHit {
    fn record(&mut self, hit: EdgeHit) {
        self.inside ^= hit == EdgeHit::Cross;
        self.boundary |= hit == EdgeHit::Boundary;
    }

    fn covers(&self) -> bool {
        self.inside || self.boundary
    }
}

pub(super) struct OutlineHit {
    pub(super) covered: bool,
    pub(super) odd: bool,
}

pub(super) fn outline_contains(
    bytes: &[u8],
    south: f64,
    north: f64,
    mut classify: impl FnMut([[i32; 2]; 2]) -> EdgeHit,
) -> OutlineHit {
    let block = Block::of(bytes);
    let edges = block.edges_between(south, north);
    let single_band = block.edge_bands(south, north).len() <= 1;
    let mut seen = BTreeSet::new();
    let hits = edges.filter_map(|edge| {
        let hit = classify([block.fixed_vertex(edge), block.fixed_vertex(edge + 1)]);
        (hit != EdgeHit::Miss && (single_band || seen.insert(edge))).then_some((edge, hit))
    });
    if block.rings == 1 {
        let covered = hits
            .fold(RingHit::default(), |mut ring, (_, hit)| {
                ring.record(hit);
                ring
            })
            .covers();
        return OutlineHit {
            covered,
            odd: covered,
        };
    }
    let mut rings = BTreeMap::<usize, RingHit>::new();
    for (edge, hit) in hits {
        rings.entry(block.ring_index(edge)).or_default().record(hit);
    }
    let mut previous = None;
    let mut covered = false;
    let mut shell_covers = false;
    let mut odd = false;
    let mut boundary = false;
    for (ring, hit) in rings {
        odd ^= hit.inside;
        boundary |= hit.boundary;
        let shell = block.shell(ring);
        if previous != Some(shell) {
            covered |= shell_covers;
            previous = Some(shell);
            shell_covers = ring == shell && hit.covers();
        } else if hit.inside && !hit.boundary {
            shell_covers = false;
        }
    }
    OutlineHit {
        covered: covered || shell_covers,
        odd: odd || boundary,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BoxOverlap {
    Outside,
    Partly,
    Inside,
}

pub(crate) fn box_overlap(shape: &[u8], bounds: [f64; 4]) -> BoxOverlap {
    let [west, south, east, north] = bounds.map(|value| degrees(fixed(value)));
    let corners = [[west, south], [east, south], [east, north], [west, north]];
    let covered = corners
        .iter()
        .filter(|&&[lon, lat]| covers(shape, lon, lat))
        .count();
    let inside =
        |[lon, lat]: [f64; 2]| (west..=east).contains(&lon) && (south..=north).contains(&lat);
    let block = Block::of(shape);
    let crossed = block.edges_between(south, north).any(|edge| {
        let start = block.vertex(edge);
        let end = block.vertex(edge + 1);
        inside(start)
            || inside(end)
            || (0..4)
                .any(|side| crossing(corners[side], corners[(side + 1) % 4], start, end).is_some())
    });
    match (covered, crossed) {
        (4, false) => BoxOverlap::Inside,
        (0, false) => BoxOverlap::Outside,
        _ => BoxOverlap::Partly,
    }
}

pub(crate) fn intersects_box(shape: &[u8], bounds: [f64; 4]) -> bool {
    box_overlap(shape, bounds) != BoxOverlap::Outside
}

pub(crate) fn extent(block: &[u8]) -> [f64; 4] {
    let u32_at = |at: usize| u32::from_le_bytes(block[at..at + 4].try_into().expect("4 bytes"));
    let f64_at = |at: usize| f64::from_le_bytes(block[at..at + 8].try_into().expect("8 bytes"));
    let vertices = u32_at(0) as usize;
    let coords_at = HEADER_BYTES + 8 * u32_at(4) as usize;
    let (west, east) = (0..vertices)
        .map(|index| {
            let at = coords_at + 8 * index;
            degrees(i32::from_le_bytes(
                block[at..at + 4].try_into().expect("4 bytes"),
            ))
        })
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), lon| {
            (lo.min(lon), hi.max(lon))
        });
    [west, f64_at(16), east, f64_at(24)]
}

#[derive(Clone, Copy)]
struct Block<'a> {
    bytes: &'a [u8],
    rings: usize,
    bands: usize,
    lat_lo: f64,
    lat_hi: f64,
    coords_at: usize,
    starts_at: usize,
    entries_at: usize,
}

impl<'a> Block<'a> {
    fn of(bytes: &'a [u8]) -> Self {
        let u32_at = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4 bytes"));
        let f64_at = |at: usize| f64::from_le_bytes(bytes[at..at + 8].try_into().expect("8 bytes"));
        let (vertices, rings, bands) = (u32_at(0) as usize, u32_at(4) as usize, u32_at(8) as usize);
        let coords_at = HEADER_BYTES + 8 * rings;
        let starts_at = coords_at + 8 * vertices;
        Self {
            bytes,
            rings,
            bands,
            lat_lo: f64_at(16),
            lat_hi: f64_at(24),
            coords_at,
            starts_at,
            entries_at: starts_at + 4 * (bands + 1),
        }
    }

    fn u32_at(&self, at: usize) -> usize {
        u32::from_le_bytes(self.bytes[at..at + 4].try_into().expect("4 bytes")) as usize
    }

    fn fixed_vertex(&self, index: usize) -> [i32; 2] {
        let at = self.coords_at + 8 * index;
        let i32_at =
            |at: usize| i32::from_le_bytes(self.bytes[at..at + 4].try_into().expect("4 bytes"));
        [i32_at(at), i32_at(at + 4)]
    }

    fn vertex(&self, index: usize) -> [f64; 2] {
        self.fixed_vertex(index).map(degrees)
    }

    fn rings(&self) -> impl Iterator<Item = std::ops::Range<usize>> + '_ {
        let mut start = 0;
        (0..self.rings).map(move |ring| {
            let end = self.u32_at(HEADER_BYTES + 4 * ring);
            let vertices = start..end;
            start = end;
            vertices
        })
    }

    fn shell(&self, ring: usize) -> usize {
        self.u32_at(HEADER_BYTES + 4 * (self.rings + ring))
    }

    fn ring_index(&self, vertex: usize) -> usize {
        let mut lo = 0;
        let mut hi = self.rings;
        while lo < hi {
            let mid = usize::midpoint(lo, hi);
            if self.u32_at(HEADER_BYTES + 4 * mid) <= vertex {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    fn edge_bands(&self, lo: f64, hi: f64) -> std::ops::Range<usize> {
        if hi < self.lat_lo || lo > self.lat_hi {
            0..0
        } else {
            band_of(lo, self.lat_lo, self.lat_hi, self.bands)
                ..band_of(hi, self.lat_lo, self.lat_hi, self.bands) + 1
        }
    }

    fn edges_between(&self, lo: f64, hi: f64) -> impl Iterator<Item = usize> + use<'a> {
        let bands = self.edge_bands(lo, hi);
        let entries = self.u32_at(self.starts_at + 4 * bands.start)
            ..self.u32_at(self.starts_at + 4 * bands.end);
        let block = *self;
        entries.map(move |entry| block.u32_at(block.entries_at + 4 * entry))
    }
}

pub(crate) fn narrowest_extent(block: &[u8]) -> Option<Extent> {
    let block = Block::of(block);
    narrowest_box(
        block
            .rings()
            .filter_map(|ring| box_around(ring.map(|index| block.fixed_vertex(index)))),
    )
}

pub(crate) fn ring_extents(block: &[u8]) -> Vec<Option<[f64; 4]>> {
    let block = Block::of(block);
    block
        .rings()
        .map(|ring| {
            box_around(ring.map(|index| block.fixed_vertex(index)))
                .map(|extent| extent.sides().map(degrees))
        })
        .collect()
}

pub(super) fn fixed_edges_between(
    bytes: &[u8],
    south: f64,
    north: f64,
) -> impl Iterator<Item = (usize, [[i32; 2]; 2])> + '_ {
    let block = Block::of(bytes);
    block.edges_between(south, north).map(move |edge| {
        (
            edge,
            [block.fixed_vertex(edge), block.fixed_vertex(edge + 1)],
        )
    })
}

type SourceEdge = ((usize, usize), [[i32; 2]; 2]);

pub(super) fn source_edges_at(
    bytes: &[u8],
    latitude: f64,
) -> (bool, impl Iterator<Item = SourceEdge> + '_) {
    let block = Block::of(bytes);
    let edges = block.edges_between(latitude, latitude).map(move |edge| {
        let ring = if block.rings == 1 {
            0
        } else {
            block.ring_index(edge)
        };
        let shell = if block.rings == 1 {
            0
        } else {
            block.shell(ring)
        };
        (
            (shell, ring),
            [block.fixed_vertex(edge), block.fixed_vertex(edge + 1)],
        )
    });
    (block.rings == 1, edges)
}

pub(super) fn sampled_edge(bytes: &[u8], draw: u64) -> [[i32; 2]; 2] {
    let block = Block::of(bytes);
    let count = block.u32_at(0);
    let mut vertex = (draw % count as u64) as usize;
    let ring = block.ring_index(vertex);
    if block.u32_at(HEADER_BYTES + 4 * ring) == vertex + 1 {
        vertex -= 1;
    }
    [block.fixed_vertex(vertex), block.fixed_vertex(vertex + 1)]
}

pub(crate) fn interior_point(block: &[u8]) -> Option<[f64; 2]> {
    let block = Block::of(block);
    let latitude = block
        .rings()
        .flat_map(|ring| ring.skip(1).map(|index| index - 1))
        .find_map(|edge| {
            let ([_, from], [_, to]) = (block.fixed_vertex(edge), block.fixed_vertex(edge + 1));
            (from != to).then(|| 2 * (i128::from(from) + i128::from(to)))
        })?;
    exact_scanline_interior(&block, latitude)
}

pub(super) fn ground(bytes: &[u8]) -> f64 {
    let block = Block::of(bytes);
    let doubled = block
        .rings()
        .enumerate()
        .map(|(ring, vertices)| {
            let turned = vertices
                .skip(1)
                .map(|end| {
                    let ([x0, y0], [x1, y1]) =
                        (block.fixed_vertex(end - 1), block.fixed_vertex(end));
                    i128::from(x0) * i128::from(y1) - i128::from(x1) * i128::from(y0)
                })
                .sum::<i128>()
                .abs();
            if block.shell(ring) == ring {
                turned
            } else {
                -turned
            }
        })
        .sum::<i128>();
    doubled as f64 / 2e14
}

pub(super) fn repaired_interior_point(bytes: &[u8]) -> Option<[f64; 2]> {
    let block = Block::of(bytes);
    block
        .rings()
        .flat_map(|ring| ring.skip(1).map(|index| index - 1))
        .find_map(|edge| {
            let ([_, from], [_, to]) = (block.fixed_vertex(edge), block.fixed_vertex(edge + 1));
            if from == to {
                return None;
            }
            [2, 1, 3].into_iter().find_map(|quarter| {
                let (from, to) = (i128::from(from), i128::from(to));
                let latitude = from * 4 + quarter * (to - from);
                exact_scanline_interior(&block, latitude)
            })
        })
}

fn exact_scanline_interior(block: &Block<'_>, latitude: i128) -> Option<[f64; 2]> {
    let lat = latitude as f64 / 40_000_000.0;
    let mut indices = block
        .edges_between(lat - 1e-7, lat + 1e-7)
        .collect::<Vec<_>>();
    indices.sort_unstable();
    indices.dedup();
    let mut crossings = indices
        .into_iter()
        .filter_map(|edge| {
            let [ax, ay] = block.fixed_vertex(edge).map(i128::from);
            let [bx, by] = block.fixed_vertex(edge + 1).map(i128::from);
            if (4 * ay > latitude) == (4 * by > latitude) {
                return None;
            }
            let dy = 4 * (by - ay);
            let x = ax * dy + (latitude - 4 * ay) * (bx - ax);
            Some((x * dy.signum(), dy.abs(), block.ring_index(edge)))
        })
        .collect::<Vec<_>>();
    let order =
        |&(a, b, _): &(i128, i128, usize), &(c, d, _): &(i128, i128, usize)| (a * d).cmp(&(c * b));
    crossings.sort_unstable_by(order);
    let mut active_rings = BTreeSet::new();
    let mut shells = BTreeMap::<usize, (bool, usize)>::new();
    let mut active_shells = 0;
    let mut left = None;
    let mut widest = None;
    for group in crossings.chunk_by(|a, b| order(a, b).is_eq()) {
        let was_covered = active_shells != 0;
        for &(_, _, ring) in group {
            let shell = block.shell(ring);
            let state = shells.entry(shell).or_default();
            let contributes = |(inside, holes)| inside && holes == 0;
            active_shells -= usize::from(contributes(*state));
            let entering = active_rings.insert(ring);
            if !entering {
                active_rings.remove(&ring);
            }
            if ring == shell {
                state.0 = entering;
            } else if entering {
                state.1 += 1;
            } else {
                state.1 -= 1;
            }
            active_shells += usize::from(contributes(*state));
        }
        let (numerator, denominator, _) = group[0];
        let crossing = numerator as f64 / denominator as f64;
        match (was_covered, active_shells != 0) {
            (false, true) => left = Some(crossing),
            (true, false) => {
                let west = left
                    .take()
                    .expect("a covered interval starts at a crossing");
                let middle = f64::midpoint(west, crossing);
                let width = crossing - west;
                if west < middle
                    && middle < crossing
                    && widest.is_none_or(|(best, _)| width >= best)
                {
                    widest = Some((width, middle / 10_000_000.0));
                }
            }
            _ => {}
        }
    }
    widest.map(|(_, lon)| [lon, lat])
}

pub(crate) fn outline_within(area: &[u8], shape: &[u8], tolerance: f64) -> bool {
    let (area, shape) = (Block::of(area), Block::of(shape));
    let mut edges = Vec::new();
    let mut cuts = Vec::new();
    let mut spans = Vec::new();
    for ring in area.rings() {
        for index in ring.skip(1) {
            let (from, to) = (area.vertex(index - 1), area.vertex(index));
            edges.clear();
            edges.extend(shape.edges_between(
                from[1].min(to[1]) - tolerance,
                from[1].max(to[1]) + tolerance,
            ));
            edges.sort_unstable();
            edges.dedup();
            cuts.clear();
            cuts.extend([0.0, 1.0]);
            cuts.extend(edges.iter().filter_map(|&edge| {
                crossing(from, to, shape.vertex(edge), shape.vertex(edge + 1))
            }));
            cuts.sort_unstable_by(f64::total_cmp);
            for piece in cuts.windows(2) {
                let [lon, lat] = along(from, to, (piece[0] + piece[1]) / 2.0);
                if piece[0] < piece[1]
                    && !covers(shape.bytes, lon, lat)
                    && !hugs(
                        along(from, to, piece[0]),
                        along(from, to, piece[1]),
                        &shape,
                        &edges,
                        tolerance,
                        &mut spans,
                    )
                {
                    return false;
                }
            }
        }
    }
    true
}

pub(crate) fn near_outline(block: &[u8], [lon, lat]: [f64; 2], tolerance: f64) -> bool {
    let block = Block::of(block);
    block
        .edges_between(lat - tolerance, lat + tolerance)
        .any(|edge| {
            capsule_span(
                [lon, lat],
                [lon, lat],
                block.vertex(edge),
                block.vertex(edge + 1),
                tolerance,
            )
            .is_some()
        })
}

pub(crate) fn ring_vertices(block: &[u8], ring: usize) -> impl Iterator<Item = [f64; 2]> + '_ {
    let block = Block::of(block);
    block
        .rings()
        .nth(ring)
        .into_iter()
        .flatten()
        .map(move |index| block.vertex(index))
}

pub(super) fn along(from: [f64; 2], to: [f64; 2], at: f64) -> [f64; 2] {
    [
        from[0] + (to[0] - from[0]) * at,
        from[1] + (to[1] - from[1]) * at,
    ]
}

fn cross(left: [f64; 2], right: [f64; 2]) -> f64 {
    left[0] * right[1] - left[1] * right[0]
}

fn dot(left: [f64; 2], right: [f64; 2]) -> f64 {
    left[0] * right[0] + left[1] * right[1]
}

fn minus(left: [f64; 2], right: [f64; 2]) -> [f64; 2] {
    [left[0] - right[0], left[1] - right[1]]
}

fn crossing(from: [f64; 2], to: [f64; 2], start: [f64; 2], end: [f64; 2]) -> Option<f64> {
    let (line, edge) = (minus(to, from), minus(end, start));
    let turn = cross(line, edge);
    if turn == 0.0 {
        return None;
    }
    let offset = minus(start, from);
    let (at, on_edge) = (cross(offset, edge) / turn, cross(offset, line) / turn);
    (at > 0.0 && at < 1.0 && (0.0..=1.0).contains(&on_edge)).then_some(at)
}

fn hugs(
    start: [f64; 2],
    end: [f64; 2],
    shape: &Block<'_>,
    edges: &[usize],
    tolerance: f64,
    spans: &mut Vec<(f64, f64)>,
) -> bool {
    spans.clear();
    spans.extend(edges.iter().filter_map(|&edge| {
        capsule_span(
            start,
            end,
            shape.vertex(edge),
            shape.vertex(edge + 1),
            tolerance,
        )
    }));
    spans.sort_unstable_by(|left, right| left.0.total_cmp(&right.0));
    let mut reach = 0.0;
    for &(from, to) in spans.iter() {
        if from > reach {
            return false;
        }
        reach = to.max(reach);
    }
    reach >= 1.0
}

fn capsule_span(
    start: [f64; 2],
    end: [f64; 2],
    from: [f64; 2],
    to: [f64; 2],
    tolerance: f64,
) -> Option<(f64, f64)> {
    let line = minus(end, start);
    let disc = |centre: [f64; 2]| {
        let offset = minus(start, centre);
        let (a, b, c) = (
            dot(line, line),
            2.0 * dot(line, offset),
            dot(offset, offset) - tolerance * tolerance,
        );
        if a == 0.0 {
            return (c <= 0.0).then_some((0.0, 1.0));
        }
        let root = (b * b - 4.0 * a * c).sqrt();
        let (low, high) = ((-b - root) / (2.0 * a), (-b + root) / (2.0 * a));
        (low <= 1.0 && high >= 0.0).then_some((low.max(0.0), high.min(1.0)))
    };
    let band = || {
        let edge = minus(to, from);
        let length = dot(edge, edge).sqrt();
        if length == 0.0 {
            return None;
        }
        let unit = [edge[0] / length, edge[1] / length];
        let offset = minus(start, from);
        let (mut low, mut high) = (0.0_f64, 1.0_f64);
        for (at, step, least, most) in [
            (dot(offset, unit), dot(line, unit), 0.0, length),
            (
                cross(unit, offset),
                cross(unit, line),
                -tolerance,
                tolerance,
            ),
        ] {
            if step == 0.0 {
                if at < least || at > most {
                    return None;
                }
                continue;
            }
            let (enter, leave) = ((least - at) / step, (most - at) / step);
            low = low.max(enter.min(leave));
            high = high.min(enter.max(leave));
        }
        (low <= high).then_some((low, high))
    };
    [disc(from), disc(to), band()]
        .into_iter()
        .flatten()
        .reduce(|held, span| (held.0.min(span.0), held.1.max(span.1)))
}

pub(crate) struct ShapeWriter {
    file: BufWriter<ScratchFile>,
    bytes: u64,
}

impl ShapeWriter {
    pub(crate) fn create(scratch: &Arc<Scratch>, label: &str) -> Result<Self> {
        Ok(Self {
            file: BufWriter::new(ScratchFile::create_numbered(scratch, label, label)?),
            bytes: 0,
        })
    }

    pub(crate) fn write(&mut self, block: &[u8]) -> Result<ShapeRef> {
        self.file.write_all(block)?;
        let shape = ShapeRef {
            offset: self.bytes,
            bytes: block.len() as u64,
        };
        self.bytes += shape.bytes;
        Ok(shape)
    }

    pub(crate) fn finish(self) -> Result<Shapes> {
        let file = flushed(self.file)?;
        Shapes::map(file)
    }
}

#[derive(Debug)]
pub(crate) struct Shapes {
    map: Option<Mmap>,
    _file: ScratchFile,
}

impl Shapes {
    fn map(file: ScratchFile) -> Result<Self> {
        let path = file.path().to_path_buf();
        let map = if file.bytes() == 0 {
            None
        } else {
            let read = File::open(&path).at("failed to open boundary shape file", &path)?;
            // SAFETY: the file is this build's own scratch and is not
            // written again while mapped.
            Some(unsafe { Mmap::map(&read) }.at("failed to map boundary shape file", &path)?)
        };
        Ok(Self { map, _file: file })
    }

    pub(crate) fn block(&self, shape: ShapeRef) -> Option<&[u8]> {
        let bytes = self.map.as_deref()?;
        let start = usize::try_from(shape.offset).ok()?;
        bytes.get(start..start.checked_add(usize::try_from(shape.bytes).ok()?)?)
    }

    pub(crate) fn covers(&self, shape: ShapeRef, lon: f64, lat: f64) -> bool {
        self.block(shape)
            .is_some_and(|block| covers(block, lon, lat))
    }
}

impl Drop for Shapes {
    fn drop(&mut self) {
        drop(self.map.take());
    }
}

#[cfg(test)]
mod tests {
    use geo::{BoundingRect, Covers, LineString, Point, Polygon};

    use super::*;
    use crate::test_support::TempDir;

    fn jagged(center: (f64, f64), radius: f64, points: usize) -> LineString<f64> {
        let mut ring = (0..points)
            .map(|index| {
                let angle = index as f64 / points as f64 * std::f64::consts::TAU;
                let r = radius * if index % 2 == 0 { 1.0 } else { 0.8 };
                let fixed = |value: f64| degrees(fixed(value));
                (
                    fixed(center.0 + r * angle.cos()),
                    fixed(center.1 + r * angle.sin()),
                )
            })
            .collect::<Vec<_>>();
        ring.push(ring[0]);
        LineString::from(ring)
    }

    #[test]
    fn banded_shapes_agree_with_the_plain_test() {
        let geometry = MultiPolygon::new(vec![
            Polygon::new(
                jagged((0.0, 0.0), 10.0, 2_000),
                vec![jagged((2.0, 1.0), 3.0, 600)],
            ),
            Polygon::new(jagged((30.0, 5.0), 4.0, 900), Vec::new()),
        ]);
        let mut block = Vec::new();
        encode_shape(&geometry, &mut block).expect("encode outline");
        let mut inside = 0;
        for step in 0..4_000 {
            let lon = -12.0 + f64::from(step % 80) * 0.57;
            let lat = -12.0 + f64::from(step / 80) * 0.49;
            let expected = geometry.covers(&Point::new(lon, lat));
            assert_eq!(covers(&block, lon, lat), expected, "{lon} {lat}");
            inside += usize::from(expected);
        }
        assert!(inside > 500, "the grid reaches inside: {inside}");
        assert!(covers(&block, 10.0, 0.0), "a vertex is covered");
        assert!(!covers(&block, 2.0, 1.0), "the hole is not");
        assert!(covers(&block, 30.0, 5.0), "the second part is");
        let [west, south, east, north] = extent(&block);
        let bounds = geometry.bounding_rect().expect("a box");
        assert_eq!(
            [west, south, east, north],
            [
                bounds.min().x,
                bounds.min().y,
                bounds.max().x,
                bounds.max().y
            ]
        );
    }

    #[test]
    fn the_narrowest_extent_is_the_box_of_the_rings_the_short_way_round() {
        let square = |west: f64, south: f64, east: f64, north: f64| {
            Polygon::new(
                LineString::from(vec![
                    (west, south),
                    (east, south),
                    (east, north),
                    (west, north),
                    (west, south),
                ]),
                Vec::new(),
            )
        };
        let block = |polygons: Vec<Polygon<f64>>| {
            let mut block = Vec::new();
            encode_shape(&MultiPolygon::new(polygons), &mut block).expect("encode outline");
            block
        };
        assert_eq!(
            narrowest_extent(&block(vec![square(
                7.4090279, 43.7247599, 7.4398704, 43.7519311
            )])),
            Some(Extent::from_sides([
                74_090_279,
                437_247_599,
                74_398_704,
                437_519_311
            ]))
        );
        assert_eq!(
            narrowest_extent(&block(vec![
                square(177.0, -19.0, 180.0, -16.0),
                square(-180.0, -18.0, -178.5, -15.5),
            ])),
            Some(Extent::from_sides([
                1_770_000_000,
                -190_000_000,
                -1_785_000_000,
                -155_000_000
            ]))
        );
        assert_eq!(narrowest_extent(&block(Vec::new())), None);
    }

    fn shape(rings: &[&[(f64, f64)]]) -> Vec<u8> {
        let polygons = rings
            .iter()
            .map(|ring| {
                let mut ring = ring.to_vec();
                ring.push(ring[0]);
                Polygon::new(LineString::from(ring), Vec::new())
            })
            .collect();
        let mut block = Vec::new();
        encode_shape(&MultiPolygon::new(polygons), &mut block).expect("encode outline");
        block
    }

    fn rectangle(west: f64, south: f64, east: f64, north: f64) -> Vec<u8> {
        shape(&[&[(west, south), (east, south), (east, north), (west, north)]])
    }

    #[test]
    fn an_outline_is_within_a_shape_it_never_leaves_by_more_than_the_tolerance() {
        let tolerance = 1e-6;
        let square = rectangle(0.0, 0.0, 10.0, 10.0);
        let within = |area: &[u8], zone: &[u8]| outline_within(area, zone, tolerance);
        assert!(within(&rectangle(2.0, 2.0, 4.0, 4.0), &square));
        assert!(
            !within(&rectangle(8.0, 2.0, 12.0, 4.0), &square),
            "crosses out"
        );
        assert!(
            !within(&rectangle(20.0, 20.0, 22.0, 22.0), &square),
            "apart"
        );
        assert!(!within(&rectangle(20.0, 2.0, 22.0, 4.0), &square), "beside");
        assert!(within(&rectangle(-0.000_000_5, 2.0, 3.0, 4.0), &square));
        assert!(!within(&rectangle(-0.000_002, 2.0, 3.0, 4.0), &square));
        assert!(within(
            &rectangle(-0.000_000_5, -0.000_000_4, 10.000_000_3, 10.000_000_6),
            &square
        ));
        let split = shape(&[&[
            (0.0, 0.0),
            (10.0, 0.0),
            (10.0, 10.0),
            (0.0, 10.0),
            (0.0, 5.0),
        ]]);
        assert!(within(&rectangle(-0.000_000_5, 2.0, 3.0, 8.0), &split));
        let notched = shape(&[&[
            (0.0, 0.0),
            (10.0, 0.0),
            (10.0, 10.0),
            (6.0, 10.0),
            (6.0, 5.0),
            (4.0, 5.0),
            (4.0, 10.0),
            (0.0, 10.0),
        ]]);
        let over = rectangle(3.0, 6.0, 7.0, 8.0);
        for (lon, lat) in [(3.0, 6.0), (7.0, 6.0), (7.0, 8.0), (3.0, 8.0)] {
            assert!(covers(&notched, lon, lat));
        }
        assert!(!within(&over, &notched));
        assert!(within(&rectangle(1.0, 6.0, 3.0, 8.0), &notched));
        let exterior = LineString::from(vec![(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0)]);
        let hole = LineString::from(vec![(4.0, 4.0), (6.0, 4.0), (6.0, 6.0), (4.0, 6.0)]);
        let mut holed = Vec::new();
        encode_shape(
            &MultiPolygon::new(vec![Polygon::new(exterior, vec![hole])]),
            &mut holed,
        )
        .expect("encode holed outline");
        assert!(within(&rectangle(3.0, 3.0, 7.0, 7.0), &holed));
        assert!(!within(&rectangle(3.0, 3.0, 5.0, 5.0), &holed));
    }

    #[test]
    fn a_point_is_near_an_outline_within_the_tolerance_of_an_edge_or_a_corner() {
        let square = rectangle(0.0, 0.0, 10.0, 10.0);
        let near = |lon: f64, lat: f64| near_outline(&square, [lon, lat], 1e-6);
        assert!(near(0.0, 5.0));
        assert!(near(0.000_000_9, 5.0));
        assert!(near(-0.000_000_9, 5.0));
        assert!(!near(0.000_001_1, 5.0));
        assert!(near(10.000_000_6, 10.000_000_6), "inside the corner's disc");
        assert!(!near(10.000_000_8, 10.000_000_8), "past the corner's disc");
        assert!(!near(5.0, 5.0));
        assert!(!near(5.0, 20.0));
    }

    #[test]
    fn an_interior_point_is_inside_an_area_whose_centre_is_not() {
        let c = shape(&[&[
            (0.0, 0.0),
            (10.0, 0.0),
            (10.0, 2.0),
            (2.0, 2.0),
            (2.0, 8.0),
            (10.0, 8.0),
            (10.0, 10.0),
            (0.0, 10.0),
        ]]);
        assert!(!covers(&c, 6.0, 5.0));
        assert_eq!(interior_point(&c), Some([5.0, 1.0]));
        let parts = shape(&[
            &[(0.0, 0.0), (1.0, 0.0), (1.0, 4.0), (0.0, 4.0)],
            &[(5.0, 0.0), (9.0, 0.0), (9.0, 4.0), (5.0, 4.0)],
        ]);
        assert_eq!(interior_point(&parts), Some([7.0, 2.0]));
        assert_eq!(interior_point(&shape(&[])), None);
        assert_eq!(
            ring_extents(&parts),
            [Some([0.0, 0.0, 1.0, 4.0]), Some([5.0, 0.0, 9.0, 4.0])]
        );
        assert_eq!(
            ring_vertices(&parts, 1).collect::<Vec<_>>(),
            [[5.0, 0.0], [9.0, 0.0], [9.0, 4.0], [5.0, 4.0], [5.0, 0.0]]
        );
        assert_eq!(ring_vertices(&parts, 2).count(), 0);
    }

    #[test]
    fn a_long_edge_is_found_from_every_band_it_spans() {
        let mut ring = vec![(0.0, 0.0)];
        ring.extend((1..=400).map(|step| (f64::from(step) * 0.0025, 0.0)));
        ring.extend([(1.0, 50.0), (0.0, 50.0), (0.0, 0.0)]);
        let geometry = MultiPolygon::new(vec![Polygon::new(LineString::from(ring), Vec::new())]);
        let mut block = Vec::new();
        encode_shape(&geometry, &mut block).expect("encode outline");
        for lat in [0.5, 12.0, 25.0, 49.5, 50.0] {
            assert!(covers(&block, 0.5, lat), "{lat}");
            assert!(!covers(&block, 1.5, lat), "{lat}");
        }
        assert!(covers(&block, 0.0, 30.0), "the west edge is covered");
    }

    #[test]
    fn shapes_read_back_from_the_file() {
        let dir = TempDir::new("shapes");
        let scratch = Scratch::create(dir.join("scratch")).expect("scratch");
        let square = |x: f64| {
            MultiPolygon::new(vec![Polygon::new(
                LineString::from(vec![(x, 0.0), (x + 1.0, 0.0), (x + 1.0, 1.0), (x, 0.0)]),
                Vec::new(),
            )])
        };
        let mut writer = ShapeWriter::create(&scratch, SHAPES_LABEL).expect("writer");
        let refs = [0.0, 5.0].map(|x| {
            let mut block = Vec::new();
            encode_shape(&square(x), &mut block).expect("encode outline");
            writer.write(&block).expect("write")
        });
        let shapes = writer.finish().expect("finish");
        assert!(refs.into_iter().all(|shape| shapes.block(shape).is_some()));
        assert!(shapes.covers(refs[0], 0.9, 0.5));
        assert!(!shapes.covers(refs[0], 5.9, 0.5));
        assert!(shapes.covers(refs[1], 5.9, 0.5));
    }
}
