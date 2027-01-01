use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering as AtomicOrdering},
    },
};

use rayon::prelude::*;
use rstar::{AABB, RTree, RTreeObject};

use crate::{
    error::{Error, Result},
    extsort::{Scratch, Spill, Spool},
    geo::fixed,
    pack::areas::block::{
        Atom, AtomBlock, BLOCK_COLUMNS, BLOCK_ROWS, Bounds, Cell, Edge, Span, block_of, quadrants,
    },
    search::structured::{cell, cell_box},
    util::codec::{get_bytes, put_bytes},
};

use super::{
    super::{
        boundary::BoundaryCandidate,
        containment::{EdgeHit, Shapes, fixed_edges_between, outline_contains},
        locations::degrees,
    },
    faces::{self, Faces, Seam, Unions},
    geometry::{Piece, Point, Segment, corner, cross, integer, midpoint, node},
    scalar::Scalar,
};

const WEST: i32 = -1_800_000_000;
const EAST: i32 = 1_800_000_000;
const NORTH: i32 = 900_000_000;
pub(super) const MAX_BORDER_CELL_EDGES: usize = 64;

mod verification;
pub(super) use verification::Report as VerificationReport;

struct Area<'a> {
    id: u32,
    source: (u8, i64),
    bounds: AABB<[f64; 2]>,
    shape: &'a [u8],
    coverage_changed: AtomicBool,
}

impl RTreeObject for Area<'_> {
    type Envelope = AABB<[f64; 2]>;

    fn envelope(&self) -> Self::Envelope {
        self.bounds
    }
}

#[derive(Default)]
pub(super) struct Counts {
    pub(super) edges: u64,
    pub(super) border_cells: u64,
    pub(super) max_leaf_edges: usize,
}

enum Leaf {
    Faces {
        faces: Faces,
        vertices: Vec<([i32; 2], Vec<u32>)>,
    },
    Split {
        pivot: [i32; 2],
        children: Box<[Leaf; 4]>,
    },
}

struct RowSpan {
    first: u32,
    last: u32,
    leaf: Leaf,
}

pub(super) fn blocks(
    candidates: &[BoundaryCandidate],
    shapes: &Shapes,
    scratch: &Arc<Scratch>,
    verify_points: u64,
    mut emit: impl FnMut(AtomBlock<BoundaryCandidate>, Counts) -> Result<AtomBlock<BoundaryCandidate>>,
) -> Result<Totals> {
    let areas = candidates
        .iter()
        .enumerate()
        .map(|(id, candidate)| {
            let rect = candidate.bounds();
            let id = u32::try_from(id)
                .map_err(|_| Error::Decode("too many areas for the atom asset"))?;
            Ok(Area {
                id,
                source: candidate.atom_source(),
                bounds: AABB::from_corners(
                    [rect.min().x, rect.min().y],
                    [rect.max().x, rect.max().y],
                ),
                shape: candidate.atom_shape(shapes)?,
                coverage_changed: AtomicBool::new(false),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let index = RTree::bulk_load(areas);
    let mut verifier = verification::Verifier::new(&index, verify_points);
    let mut global = Topology::default();
    let mut spool = Spool::create(scratch, "atom-blocks")?;
    let row_end = (cell(WEST, NORTH) >> 16) + 1;
    let rows = candidates
        .iter()
        .fold(None::<[u32; 2]>, |limits, candidate| {
            let bounds = candidate.bounds();
            let low = cell(WEST, fixed(bounds.min().y)) >> 16;
            let high = cell(WEST, fixed(bounds.max().y)) >> 16;
            Some(limits.map_or([low, high], |[south, north]| {
                [south.min(low), north.max(high)]
            }))
        });
    let Some([south, north]) = rows else {
        return Ok(Totals {
            coverage_changed: Vec::new(),
            atoms: 1,
            chains: 1,
            verification: verifier.finish(),
        });
    };
    let begin = south.saturating_sub(1) / BLOCK_ROWS * BLOCK_ROWS;
    let end = ((north + 2).div_ceil(BLOCK_ROWS) * BLOCK_ROWS).min(row_end);
    let (ocean, empty) = global.allocate(&[])?;
    eprintln!("Overlaying {} source areas", candidates.len());
    for first_row in (begin..end).step_by(BLOCK_ROWS as usize) {
        let last_row = (first_row + BLOCK_ROWS).min(end);
        let rows = (first_row..last_row)
            .into_par_iter()
            .map(|row| row_spans(&index, row))
            .collect::<Result<Vec<_>>>()?;
        let mut blocks = BTreeMap::<[u32; 2], Vec<RowSpan>>::new();
        for span in rows.into_iter().flatten() {
            blocks.entry(block_of(span.first)).or_default().push(span);
        }
        for (key, spans) in blocks {
            let block = assemble(key, spans, candidates, &mut global)?;
            if !block.areas.is_empty() {
                let mut encoded = Vec::new();
                super::frame::stage(&block, &mut encoded)?;
                spool.write(&Staged(encoded))?;
            }
        }
        let north = cell_box((last_row - 1) << 16)[3];
        if first_row == begin && begin > 0 {
            let south = cell_box(first_row << 16)[1];
            global.connect_exterior(south, empty, ocean, true);
        }
        if last_row == end && end < row_end {
            global.connect_exterior(north, empty, ocean, false);
        }
        global.connect_band(north);
        if (last_row - begin).is_multiple_of(16 * BLOCK_ROWS) || last_row == end {
            eprintln!(
                "Overlaid {} of {} latitude rows",
                last_row - begin,
                end - begin
            );
        }
    }
    eprintln!("Resolving atom ids across block boundaries");
    for staged in spool.into_reader()? {
        let mut block = super::frame::unstage(&staged?.0)?;
        block.resolve_atoms(|id| {
            u32::try_from(global.unions.root(id as usize))
                .map_err(|_| Error::Decode("global atom id exceeds the atom format"))
        })?;
        let mut counts = Counts::default();
        for span in &block.cells {
            count(&span.cell, &mut counts);
        }
        let decoded = emit(block, counts)?;
        verifier.check(&decoded);
    }
    let mut coverage_changed = index
        .iter()
        .filter(|area| area.coverage_changed.load(AtomicOrdering::Relaxed))
        .map(|area| candidates[area.id as usize].atom_source_name())
        .collect::<Vec<_>>();
    coverage_changed.sort_unstable();
    Ok(Totals {
        coverage_changed,
        atoms: global.unions.roots() as u64,
        chains: global.chains.len() as u64,
        verification: verifier.finish(),
    })
}

pub(super) struct Totals {
    pub(super) coverage_changed: Vec<String>,
    pub(super) atoms: u64,
    pub(super) chains: u64,
    pub(super) verification: verification::Report,
}

struct Staged(Vec<u8>);

impl Spill for Staged {
    fn encode(&self, out: &mut Vec<u8>) {
        put_bytes(out, &self.0);
    }

    fn decode(input: &mut &[u8]) -> Result<Self> {
        Ok(Self(get_bytes(input)?.to_vec()))
    }
}

fn count(cell: &Cell, counts: &mut Counts) {
    match cell {
        Cell::Interior(_) => (),
        Cell::Border { edges, .. } => {
            counts.border_cells += 1;
            counts.edges += edges.len() as u64;
            counts.max_leaf_edges = counts.max_leaf_edges.max(edges.len());
        }
        Cell::Split { children, .. } => {
            for child in children.as_ref() {
                count(child, counts);
            }
        }
    }
}

fn row_spans(index: &RTree<Area<'_>>, row: u32) -> Result<Vec<RowSpan>> {
    let first_key = row << 16;
    let [_, south, _, north] = cell_box(first_key);
    let last_key = cell(EAST, south);
    let row_bounds = [WEST, south, EAST, north];
    let envelope = AABB::from_corners(
        [degrees(WEST), degrees(south)],
        [degrees(EAST), degrees(north)],
    );
    let mut clipped = BTreeMap::<u32, Vec<Segment>>::new();
    for area in index.locate_in_envelope_intersecting(envelope) {
        for (_, [a, b]) in fixed_edges_between(area.shape, degrees(south), degrees(north)) {
            if a == b || a[1].max(b[1]) < south || a[1].min(b[1]) > north {
                continue;
            }
            let line = if a < b { Segment(a, b) } else { Segment(b, a) };
            let Some([start, end]) = line.clip_closed(row_bounds) else {
                continue;
            };
            let longitude = |t| {
                line.point(t)[0].to_i32().ok_or(Error::Decode(
                    "clipped row edge longitude exceeds the atom grid",
                ))
            };
            let start_cell = cell(longitude(&start)?.saturating_sub(1), south);
            let end_cell = cell(longitude(&end)?.saturating_add(1), south);
            for key in start_cell..=end_cell {
                clipped.entry(key).or_default().push(line);
            }
        }
    }
    let mut spans = Vec::new();
    let mut start = first_key;
    for (key, mut edges) in clipped {
        if start < key {
            interior_spans(index, start, key - 1, &mut spans)?;
        }
        edges.sort_unstable();
        edges.dedup();
        let leaf = partition(index, cell_box(key), &edges)?;
        spans.push(RowSpan {
            first: key,
            last: key,
            leaf,
        });
        start = key + 1;
    }
    if start <= last_key {
        interior_spans(index, start, last_key, &mut spans)?;
    }
    Ok(spans)
}

fn interior_spans(
    index: &RTree<Area<'_>>,
    mut first: u32,
    last: u32,
    spans: &mut Vec<RowSpan>,
) -> Result<()> {
    let chain = chain_at(index, &corner(cell_box(first)))?;
    while first <= last {
        let block_end = (first | (BLOCK_COLUMNS - 1)).min(last);
        let [west, south, _, north] = cell_box(first);
        let east = cell_box(block_end)[2];
        spans.push(RowSpan {
            first,
            last: block_end,
            leaf: Leaf::Faces {
                faces: faces::interior([west, south, east, north], chain.clone()),
                vertices: Vec::new(),
            },
        });
        first = block_end + 1;
    }
    Ok(())
}

fn partition(index: &RTree<Area<'_>>, bounds: Bounds, segments: &[Segment]) -> Result<Leaf> {
    let selected = segments
        .iter()
        .copied()
        .filter(|segment| segment.clip_closed(bounds).is_some())
        .collect::<Vec<_>>();
    let split = |parts: [Bounds; 4]| {
        let [a, b, c, d] = parts.map(|part| partition(index, part, &selected));
        Ok(Leaf::Split {
            pivot: [parts[1][0], parts[2][1]],
            children: Box::new([a?, b?, c?, d?]),
        })
    };
    if selected.len() > MAX_BORDER_CELL_EDGES
        && let Some(parts) = quadrants(bounds)
    {
        return split(parts);
    }
    let mut edges = Vec::new();
    for piece in node(&selected, bounds) {
        let [left, right] = chains_beside(index, &piece)?;
        if left != right {
            edges.push((piece.points, [left, right]));
        }
    }
    if edges.len() > MAX_BORDER_CELL_EDGES
        && let Some(parts) = quadrants(bounds)
    {
        return split(parts);
    }
    let vertices = selected
        .iter()
        .filter_map(|segment| {
            let [start, end] = segment.clip_closed(bounds)?;
            if start != end {
                return None;
            }
            let [x, y] = segment.point(&start);
            if x.is_integer() && y.is_integer() {
                Some([x.to_i32()?, y.to_i32()?])
            } else {
                None
            }
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|point| (point, verification::closed_chain(index, point)))
        .collect();
    Ok(Leaf::Faces {
        faces: faces::arrange(bounds, edges, |point| chain_at(index, point))?,
        vertices,
    })
}

fn chain_at(index: &RTree<Area<'_>>, point: &Point) -> Result<Vec<u32>> {
    let sample = Sample::new(point)?;
    let mut chain = sample
        .areas(index)
        .filter(|area| sample.hit(area, [0, 0]).covered)
        .map(|area| area.id)
        .collect::<Vec<_>>();
    chain.sort_unstable();
    Ok(chain)
}

fn chains_beside(index: &RTree<Area<'_>>, piece: &Piece) -> Result<[Vec<u32>; 2]> {
    #[cfg(test)]
    if super::reference::active() {
        let [left, right] = super::reference::edge_sides(piece);
        return Ok([chain_at(index, &left)?, chain_at(index, &right)?]);
    }
    let center = midpoint(&piece.points[0], &piece.points[1]);
    let sample = Sample::new(&center)?;
    let [dx, dy] = piece.line.delta();
    let mut chains = [Vec::new(), Vec::new()];
    for area in sample.areas(index) {
        let left = sample.hit(area, [-dy, dx]);
        let right = if left.depends_on_step {
            sample.hit(area, [dy, -dx])
        } else {
            left
        };
        for (chain, hit) in chains.iter_mut().zip([left, right]) {
            if hit.covered {
                chain.push(area.id);
            }
        }
    }
    for chain in &mut chains {
        chain.sort_unstable();
    }
    Ok(chains)
}

struct Sample<'a> {
    point: &'a Point,
    approx: [f64; 2],
    latitudes: [f64; 2],
}

#[derive(Clone, Copy)]
struct SampleHit {
    covered: bool,
    depends_on_step: bool,
}

impl<'a> Sample<'a> {
    fn new(point: &'a Point) -> Result<Self> {
        let convert = |coordinate: &Scalar| {
            coordinate
                .to_f64()
                .filter(|value| value.is_finite())
                .ok_or(Error::Decode(
                    "atom sample coordinate exceeds floating-point range",
                ))
        };
        let approx = [convert(&point[0])?, convert(&point[1])?];
        Ok(Self {
            point,
            approx,
            latitudes: [-2.0, 2.0].map(|margin| degrees(fixed((approx[1] + margin) / 1e7))),
        })
    }

    fn areas<'i, 's>(&self, index: &'i RTree<Area<'s>>) -> impl Iterator<Item = &'i Area<'s>> {
        let [south, north] = self.latitudes;
        index.locate_in_envelope_intersecting(AABB::from_corners(
            [(self.approx[0] - 2.0) / 1e7, south],
            [(self.approx[0] + 2.0) / 1e7, north],
        ))
    }

    fn hit(&self, area: &Area<'_>, step: [i128; 2]) -> SampleHit {
        let depends_on_step = std::cell::Cell::new(false);
        let above = |latitude| {
            let gap = f64::from(latitude) - self.approx[1];
            if gap.abs() > 2.0 {
                return gap > 0.0;
            }
            match integer(latitude).cmp(&self.point[1]) {
                Ordering::Equal => {
                    depends_on_step.set(true);
                    step[1] < 0
                }
                order => order.is_gt(),
            }
        };
        let [south, north] = self.latitudes;
        let hit = outline_contains(area.shape, south, north, |[a, b]| {
            let above_a = above(a[1]);
            let above_b = above(b[1]);
            if above_a == above_b {
                return EdgeHit::Miss;
            }
            let line = Segment(a, b);
            let side = line
                .orientation_near(self.point, self.approx)
                .then_with(|| {
                    depends_on_step.set(true);
                    cross(line.delta(), step).cmp(&0)
                });
            if side.is_gt() && above_b || side.is_lt() && above_a {
                EdgeHit::Cross
            } else {
                EdgeHit::Miss
            }
        });
        if hit.covered != hit.odd {
            area.coverage_changed.store(true, AtomicOrdering::Relaxed);
        }
        SampleHit {
            covered: hit.covered,
            depends_on_step: depends_on_step.get(),
        }
    }
}

fn assemble(
    key: [u32; 2],
    spans: Vec<RowSpan>,
    candidates: &[BoundaryCandidate],
    global: &mut Topology,
) -> Result<AtomBlock<BoundaryCandidate>> {
    let mut assembly = Assembly::default();
    let mut cells = Vec::with_capacity(spans.len());
    for span in spans {
        cells.push(Span {
            first: span.first,
            last: span.last,
            cell: assembly.finish_leaf(span.leaf, global, key)?,
        });
    }
    let used = assembly
        .chains
        .iter()
        .flatten()
        .copied()
        .collect::<BTreeSet<_>>();
    let remap = used
        .iter()
        .enumerate()
        .map(|(local, &global)| {
            let id = u32::try_from(local)
                .map_err(|_| Error::Decode("too many areas in an atom block"))?;
            Ok((global, id))
        })
        .collect::<Result<BTreeMap<_, _>>>()?;
    let areas = used
        .into_iter()
        .map(|area| candidates[area as usize].clone())
        .collect();
    for chain in &mut assembly.chains {
        for area in chain {
            *area = remap[area];
        }
    }
    Ok(AtomBlock {
        key,
        areas,
        chains: assembly.chains,
        atoms: assembly.atoms,
        vertices: assembly.vertices.into_iter().collect(),
        edges: assembly.edges,
        cells,
    })
}

#[derive(Default)]
struct Assembly {
    by_chain: BTreeMap<Vec<u32>, u32>,
    chains: Vec<Vec<u32>>,
    atoms: Vec<Atom>,
    vertices: BTreeMap<[i32; 2], u32>,
    edges: Vec<Edge>,
}

impl Assembly {
    fn chain(&mut self, chain: Vec<u32>) -> Result<u32> {
        let next = u32::try_from(self.chains.len())
            .map_err(|_| Error::Decode("too many chains in an atom block"))?;
        let id = *self.by_chain.entry(chain.clone()).or_insert_with(|| {
            self.chains.push(chain);
            next
        });
        Ok(id)
    }

    fn finish_leaf(&mut self, leaf: Leaf, global: &mut Topology, key: [u32; 2]) -> Result<Cell> {
        match leaf {
            Leaf::Faces {
                faces:
                    Faces {
                        chains,
                        anchor,
                        east,
                        edges,
                        seams,
                    },
                vertices,
            } => {
                for (point, chain) in vertices {
                    if block_of(cell(point[0], point[1])) == key {
                        let chain = self.chain(chain)?;
                        self.vertices.insert(point, chain);
                    }
                }
                let offset = self.atoms.len();
                let resolve = |id| {
                    u32::try_from(offset + id)
                        .map_err(|_| Error::Decode("too many atoms in a block"))
                };
                let mut ids = Vec::with_capacity(chains.len());
                for chain in chains {
                    let (id, key) = global.allocate(&chain)?;
                    let chain = self.chain(chain)?;
                    self.atoms.push(Atom {
                        id: u32::try_from(id)
                            .map_err(|_| Error::Decode("too many atoms in the overlay"))?,
                        chain,
                    });
                    ids.push((id, key));
                }
                for seam in seams {
                    global.seam(seam, &ids);
                }
                let anchor = resolve(anchor)?;
                if edges.is_empty() {
                    Ok(Cell::Interior(anchor))
                } else {
                    let east =
                        east.into_iter()
                            .map(|(upper, face)| {
                                let upper = upper.ceil().to_i32().ok_or(Error::Decode(
                                    "atom profile latitude is out of range",
                                ))?;
                                Ok((upper, resolve(face)?))
                            })
                            .collect::<Result<Vec<_>>>()?;
                    let edges = edges
                        .into_iter()
                        .map(|(points, [left, right])| {
                            let id = u32::try_from(self.edges.len())
                                .map_err(|_| Error::Decode("too many edges in an atom block"))?;
                            let points = points.map(|point| point.map(|value| value.big()));
                            self.edges
                                .push(Edge::new(points, resolve(left)?, resolve(right)?)?);
                            Ok(id)
                        })
                        .collect::<Result<Vec<_>>>()?;
                    Ok(Cell::Border { east, edges })
                }
            }
            Leaf::Split { pivot, children } => {
                let [sw, se, nw, ne] = *children;
                Ok(Cell::Split {
                    pivot,
                    children: Box::new([
                        self.finish_leaf(sw, global, key)?,
                        self.finish_leaf(se, global, key)?,
                        self.finish_leaf(nw, global, key)?,
                        self.finish_leaf(ne, global, key)?,
                    ]),
                })
            }
        }
    }
}

#[derive(Default)]
struct Topology {
    chains: BTreeMap<Vec<u32>, u32>,
    unions: Unions,
    seams: BTreeMap<(usize, i32, u32), [Vec<FaceInterval>; 2]>,
}

struct FaceInterval {
    face: usize,
    interval: [Scalar; 2],
}

impl Topology {
    fn connect_exterior(&mut self, latitude: i32, empty: u32, ocean: usize, positive: bool) {
        if let Some(sides) = self.seams.get(&(1, latitude, empty)) {
            for interval in &sides[usize::from(positive)] {
                self.unions.connect(ocean, interval.face);
            }
        }
    }
    fn allocate(&mut self, chain: &[u32]) -> Result<(usize, u32)> {
        let next = u32::try_from(self.chains.len())
            .map_err(|_| Error::Decode("too many distinct atom chains"))?;
        let key = *self.chains.entry(chain.to_vec()).or_insert(next);
        Ok((self.unions.add(), key))
    }

    fn seam(&mut self, seam: Seam, ids: &[(usize, u32)]) {
        let (face, chain) = ids[seam.face];
        let coordinate = if seam.axis == 0 && seam.coordinate == EAST {
            WEST
        } else {
            seam.coordinate
        };
        self.seams
            .entry((seam.axis, coordinate, chain))
            .or_default()[usize::from(seam.positive)]
        .push(FaceInterval {
            face,
            interval: seam.interval,
        });
    }

    fn connect_band(&mut self, north: i32) {
        let mut next = BTreeMap::new();
        for (key, [mut negative, mut positive]) in std::mem::take(&mut self.seams) {
            if !negative.is_empty() && !positive.is_empty() {
                for side in [&mut negative, &mut positive] {
                    side.sort_unstable_by(|a, b| a.interval.cmp(&b.interval));
                }
                let mut start = 0;
                for left in &negative {
                    for (at, right) in positive.iter().enumerate().skip(start) {
                        if right.interval[1] <= left.interval[0] {
                            if at == start {
                                start += 1;
                            }
                            continue;
                        }
                        if right.interval[0] >= left.interval[1] {
                            break;
                        }
                        self.unions.connect(left.face, right.face);
                    }
                }
            }
            if key.0 == 1 && key.1 == north && !negative.is_empty() {
                next.insert(key, [negative, Vec::new()]);
            }
        }
        self.seams = next;
    }
}
