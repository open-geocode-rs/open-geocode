use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
};

use num_bigint::BigInt;
use num_rational::{BigRational, Ratio};
use num_traits::{ToPrimitive, Zero};
use rustc_hash::FxHashMap;

use crate::{
    error::{Error, Result},
    search::structured::{cell, cell_box},
    util::codec::{get_i64, get_u8, get_u64, put_i64, put_u64},
};

pub(crate) type Bounds = [i32; 4];
type Point = [BigRational; 2];

pub(crate) const BLOCK_ROWS: u32 = 64;
pub(crate) const BLOCK_COLUMNS: u32 = 256;
pub(crate) const FRAME_ROWS: u32 = 8;
pub(crate) const FRAME_COLUMNS: u32 = 32;
pub(crate) const CACHE_SHARDS: usize = 16;
const MAX_DEPTH: u8 = 18;

pub(crate) fn block_of(cell: u32) -> [u32; 2] {
    [(cell >> 16) / BLOCK_ROWS, (cell & 0xFFFF) / BLOCK_COLUMNS]
}

pub(crate) fn frame_key(cell: u32) -> [u32; 2] {
    [(cell >> 16) / FRAME_ROWS, (cell & 0xffff) / FRAME_COLUMNS]
}

pub(crate) fn asset_key([row, column]: [u32; 2]) -> [u32; 2] {
    block_of(((row * FRAME_ROWS) << 16) | (column * FRAME_COLUMNS))
}

pub(crate) fn shard([row, column]: [u32; 2]) -> usize {
    (row ^ column) as usize % CACHE_SHARDS
}

pub(crate) fn quadrants([west, south, east, north]: Bounds) -> Option<[Bounds; 4]> {
    let mid = |lo, hi| i32::try_from((i64::from(lo) + i64::from(hi)).div_euclid(2)).ok();
    let x = mid(west, east)?;
    let y = mid(south, north)?;
    (west < x && south < y).then(|| quarters([west, south, east, north], [x, y]))
}

fn quarters([west, south, east, north]: Bounds, [x, y]: [i32; 2]) -> [Bounds; 4] {
    [
        [west, south, x, y],
        [x, south, east, y],
        [west, y, x, north],
        [x, y, east, north],
    ]
}

#[derive(Clone, Copy)]
pub(crate) enum CoordinateUse {
    Exact,
    Crossing,
    Distance,
}

#[derive(Clone)]
enum Coordinates {
    Exact(Box<[Point; 2]>),
    Distance(DistancePoints),
}

#[derive(Clone)]
struct DistancePoints {
    degrees: [[f64; 2]; 2],
    extent: Bounds,
}

impl DistancePoints {
    fn from_ratios<T: ToPrimitive>(points: &[[Ratio<T>; 2]; 2], extent: Bounds) -> Self {
        Self {
            degrees: points
                .each_ref()
                .map(|point| point.each_ref().map(ratio_degrees)),
            extent,
        }
    }

    fn clip(&self, line: [i64; 3], [west, south, east, north]: Bounds) -> Option<[[f64; 2]; 2]> {
        let [lo_lon, lo_lat, hi_lon, hi_lat] = self.extent;
        let [dx, dy, intercept] = line.map(i128::from);
        let longitude = [west, east];
        let outside_lon = [lo_lon < west, hi_lon > east];
        let latitude = [south, north];
        let outside_lat = [lo_lat < south, hi_lat > north];
        let mut clipped = self.degrees;
        for (end, point) in clipped.iter_mut().enumerate() {
            let lat_end = if dy < 0 { 1 - end } else { end };
            let x = longitude[end];
            let y = latitude[lat_end];
            if outside_lon[end] {
                if dx == 0 {
                    return None;
                }
                let latitude_at_x = dy * i128::from(x) - intercept;
                let bound = dx * i128::from(y);
                let past_bound = if lat_end == 0 {
                    latitude_at_x >= bound
                } else {
                    latitude_at_x <= bound
                };
                if !outside_lat[lat_end] || past_bound {
                    *point = [
                        f64::from(x) * 1e-7,
                        ratio_degrees(&Ratio::new(latitude_at_x, dx)),
                    ];
                    continue;
                }
            }
            if outside_lat[lat_end] {
                if dy == 0 {
                    return None;
                }
                let longitude_at_y = intercept + dx * i128::from(y);
                *point = [
                    ratio_degrees(&Ratio::new(longitude_at_y, dy)),
                    f64::from(y) * 1e-7,
                ];
            }
        }
        Some(clipped)
    }
}

fn ratio_degrees<T: ToPrimitive>(value: &Ratio<T>) -> f64 {
    value.numer().to_f64().unwrap_or_default() / value.denom().to_f64().unwrap_or(1.0) * 1e-7
}

impl CoordinateUse {
    fn rational(self, points: [Point; 2]) -> Result<Option<Box<Coordinates>>> {
        match self {
            Self::Exact => Ok(Some(Box::new(Coordinates::Exact(Box::new(points))))),
            Self::Crossing => Ok(None),
            Self::Distance => {
                let [a, b] = &points;
                let low = std::cmp::min(&a[1], &b[1]);
                let high = std::cmp::max(&a[1], &b[1]);
                let rounded = |value: BigRational| {
                    value
                        .to_i32()
                        .ok_or(Error::Decode("atom edge coordinate out of range"))
                };
                let extent = [
                    rounded(a[0].floor())?,
                    rounded(low.floor())?,
                    rounded(b[0].ceil())?,
                    rounded(high.ceil())?,
                ];
                Ok(Some(Box::new(Coordinates::Distance(
                    DistancePoints::from_ratios(&points, extent),
                ))))
            }
        }
    }

    fn integer(self, points: [[i32; 2]; 2], extent: Bounds) -> Option<Box<Coordinates>> {
        match self {
            Self::Exact => Some(Box::new(Coordinates::Exact(Box::new(
                points.map(|point| point.map(whole)),
            )))),
            Self::Crossing => None,
            Self::Distance => Some(Box::new(Coordinates::Distance(DistancePoints {
                degrees: points.map(|point| point.map(|coordinate| f64::from(coordinate) * 1e-7)),
                extent,
            }))),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Edge {
    points: Option<Box<Coordinates>>,
    left: u32,
    right: u32,
    line: [i64; 3],
    touch: Bounds,
    north_ceil: i32,
}

#[derive(Clone)]
pub(crate) enum Cell {
    Interior(u32),
    Border {
        east: Vec<(i32, u32)>,
        edges: Vec<u32>,
    },
    Split {
        pivot: [i32; 2],
        children: Box<[Cell; 4]>,
    },
}

pub(crate) struct Span {
    pub(crate) first: u32,
    pub(crate) last: u32,
    pub(crate) cell: Cell,
}

pub(crate) struct Atom {
    pub(crate) id: u32,
    pub(crate) chain: u32,
}

enum Located {
    One(u32),
    Touching(BTreeSet<u32>),
}

pub(crate) struct AtomBlock<A> {
    pub(crate) key: [u32; 2],
    pub(crate) areas: Vec<A>,
    pub(crate) chains: Vec<Vec<u32>>,
    pub(crate) atoms: Vec<Atom>,
    pub(crate) vertices: Vec<([i32; 2], u32)>,
    pub(crate) edges: Vec<Edge>,
    pub(crate) cells: Vec<Span>,
}

impl<A> AtomBlock<A> {
    pub(crate) fn key(&self) -> [u32; 2] {
        self.key
    }

    pub(crate) fn areas(&self) -> &[A] {
        &self.areas
    }

    pub(crate) fn containing_areas(&self, lon_e7: i32, lat_e7: i32) -> Option<Vec<&A>> {
        self.containing_area_ids(lon_e7, lat_e7)
            .map(|ids| ids.iter().map(|&area| &self.areas[area as usize]).collect())
    }

    pub(crate) fn containing_area_ids(&self, lon_e7: i32, lat_e7: i32) -> Option<Cow<'_, [u32]>> {
        let chains = self.containing_chains(lon_e7, lat_e7)?;
        Some(match chains {
            Cow::Borrowed(chains) => self.area_ids_of(chains),
            Cow::Owned(chains) => Cow::Owned(self.area_ids_of(&chains).into_owned()),
        })
    }

    pub(crate) fn area_ids_of(&self, chains: &[u32]) -> Cow<'_, [u32]> {
        match chains {
            [] => Cow::Borrowed(&[]),
            [chain] => Cow::Borrowed(&self.chains[*chain as usize]),
            _ => Cow::Owned(
                self.area_ids_for(chains.iter().copied())
                    .into_iter()
                    .collect(),
            ),
        }
    }

    pub(crate) fn containing_chains(&self, lon_e7: i32, lat_e7: i32) -> Option<Cow<'_, [u32]>> {
        if !(-1_800_000_000..=1_800_000_000).contains(&lon_e7)
            || !(-900_000_000..=900_000_000).contains(&lat_e7)
        {
            return None;
        }
        let key = cell(lon_e7, lat_e7);
        if block_of(key) != self.key {
            return None;
        }
        if let Ok(vertex) = self
            .vertices
            .binary_search_by_key(&[lon_e7, lat_e7], |&(point, _)| point)
        {
            return Some(Cow::Borrowed(std::slice::from_ref(
                &self.vertices[vertex].1,
            )));
        }
        let Some(span) = self.span(key) else {
            return Some(Cow::Borrowed(&[]));
        };
        let chain = |atom: u32| &self.atoms[atom as usize].chain;
        Some(
            match span
                .cell
                .locate(&self.edges, cell_box(key), [lon_e7, lat_e7])
            {
                Located::One(atom) => Cow::Borrowed(std::slice::from_ref(chain(atom))),
                Located::Touching(atoms) => {
                    Cow::Owned(atoms.into_iter().map(chain).copied().collect())
                }
            },
        )
    }

    pub(crate) fn areas_in_cell(&self, key: u32) -> Option<Vec<&A>> {
        if block_of(key) != self.key {
            return None;
        }
        let mut atoms = BTreeSet::new();
        if let Some(span) = self.span(key) {
            span.cell.atoms(&self.edges, &mut atoms);
        }
        let [west, south, east, north] = cell_box(key);
        let start = self.vertices.partition_point(|&([lon, _], _)| lon < west);
        let end = self.vertices.partition_point(|&([lon, _], _)| lon <= east);
        let vertices = self.vertices[start..end]
            .iter()
            .filter_map(|&([_, lat], chain)| (south..=north).contains(&lat).then_some(chain));
        Some(
            self.area_ids_for(
                atoms
                    .into_iter()
                    .map(|atom| self.atoms[atom as usize].chain)
                    .chain(vertices),
            )
            .into_iter()
            .map(|area| &self.areas()[area as usize])
            .collect(),
        )
    }

    pub(crate) fn edges(
        &self,
        key: u32,
        mut visit: impl FnMut(&Edge, Bounds, usize, usize),
    ) -> Result<()> {
        let Some(span) = self.span(key) else {
            return Ok(());
        };
        let chain = |atom: u32| self.atoms[atom as usize].chain as usize;
        span.cell.visit_edges(cell_box(key), &mut |id, bounds| {
            let edge = &self.edges[id as usize];
            visit(edge, bounds, chain(edge.left), chain(edge.right));
            Ok(())
        })
    }

    pub(crate) fn edge_chains(&self) -> impl Iterator<Item = [u32; 2]> + '_ {
        let chain = |atom: u32| self.atoms[atom as usize].chain;
        self.edges.iter().map(move |edge| {
            let (left, right) = (chain(edge.left), chain(edge.right));
            [left.min(right), left.max(right)]
        })
    }

    fn span(&self, key: u32) -> Option<&Span> {
        let at = self.cells.partition_point(|span| span.last < key);
        self.cells.get(at).filter(|span| key >= span.first)
    }

    pub(crate) fn cell_areas(&self) -> impl Iterator<Item = ([u32; 2], BTreeSet<u32>)> + '_ {
        self.cells.iter().map(|span| {
            let mut atoms = BTreeSet::new();
            span.cell.atoms(&self.edges, &mut atoms);
            let chains = atoms
                .into_iter()
                .map(|atom| self.atoms[atom as usize].chain);
            ([span.first, span.last], self.area_ids_for(chains))
        })
    }

    fn area_ids_for(&self, chains: impl Iterator<Item = u32>) -> BTreeSet<u32> {
        chains
            .flat_map(|id| &self.chains[id as usize])
            .copied()
            .collect()
    }

    pub(crate) fn encode_geometry(&self, out: &mut Vec<u8>) -> Result<()> {
        for side in self.key {
            put_u64(out, u64::from(side));
        }
        put_u64(out, self.chains.len() as u64);
        for chain in &self.chains {
            put_u64(out, chain.len() as u64);
            for area in chain {
                put_u64(out, u64::from(*area));
            }
        }
        put_u64(out, self.atoms.len() as u64);
        for atom in &self.atoms {
            put_u64(out, u64::from(atom.id));
            put_u64(out, u64::from(atom.chain));
        }
        put_u64(out, self.vertices.len() as u64);
        for ([lon, lat], chain) in &self.vertices {
            put_i64(out, i64::from(*lon));
            put_i64(out, i64::from(*lat));
            put_u64(out, u64::from(*chain));
        }
        put_u64(out, self.edges.len() as u64);
        let mut previous = [0; 2];
        for edge in &self.edges {
            for point in edge.exact_points() {
                for (coordinate, previous) in point.iter().zip(&mut previous) {
                    *previous = put_coordinate(out, coordinate, *previous)?;
                }
            }
            put_u64(out, u64::from(edge.left));
            put_u64(out, u64::from(edge.right));
        }
        put_u64(out, self.cells.len() as u64);
        let mut next_edge = 0;
        for span in &self.cells {
            put_u64(out, u64::from(span.first));
            put_u64(out, u64::from(span.last - span.first));
            span.cell.encode(out, &mut next_edge);
        }
        Ok(())
    }

    pub(crate) fn decode_geometry(
        mut input: &[u8],
        areas: Vec<A>,
        coordinates: CoordinateUse,
    ) -> Result<Self> {
        let key = [number(&mut input)?, number(&mut input)?];
        let chains = decode_list(&mut input, |input| {
            let chain = decode_list(input, |input| index(input, areas.len()))?;
            if chain.windows(2).any(|pair| pair[0] >= pair[1]) {
                return Err(Error::Decode("an atom chain is not ordered by area id"));
            }
            Ok(chain)
        })?;
        let atoms = decode_list(&mut input, |input| {
            Ok(Atom {
                id: number(input)?,
                chain: index(input, chains.len())?,
            })
        })?;
        let vertices = decode_list(&mut input, |input| {
            let point = [degrees_e7(input)?, degrees_e7(input)?];
            if block_of(cell(point[0], point[1])) != key {
                return Err(Error::Decode(
                    "an atom boundary vertex lies outside its block",
                ));
            }
            Ok((point, index(input, chains.len())?))
        })?;
        if vertices.windows(2).any(|pair| pair[0].0 >= pair[1].0) {
            return Err(Error::Decode("atom boundary vertices are not ordered"));
        }
        let mut previous = [0; 2];
        let edges = decode_list(&mut input, |input| {
            Edge::decode(input, &mut previous, atoms.len(), coordinates)
        })?;
        let mut next_edge = 0;
        let cells = decode_list(&mut input, |input| {
            let first = number(input)?;
            let last = first
                .checked_add(number(input)?)
                .ok_or(Error::Decode("atom cell span overflows"))?;
            if first >> 16 != last >> 16 || block_of(first) != key || block_of(last) != key {
                return Err(Error::Decode("an atom cell span lies outside its block"));
            }
            let cell = Cell::decode(
                input,
                atoms.len(),
                &edges,
                &mut next_edge,
                cell_box(first),
                0,
            )?;
            if first != last && !matches!(cell, Cell::Interior(_)) {
                return Err(Error::Decode("an atom cell span contains a border"));
            }
            Ok(Span { first, last, cell })
        })?;
        if !input.is_empty()
            || cells.windows(2).any(|pair| pair[0].last >= pair[1].first)
            || usize::try_from(next_edge).ok() != Some(edges.len())
        {
            return Err(Error::Decode("invalid atom block cell sequence"));
        }
        Ok(Self {
            key,
            areas,
            chains,
            atoms,
            vertices,
            edges,
            cells,
        })
    }
}

#[derive(Default)]
struct FrameParts<'a> {
    spans: Vec<(u32, u32, &'a Cell)>,
    vertices: Vec<([i32; 2], u32)>,
}

#[derive(Default)]
struct FrameEdges {
    ids: FxHashMap<u32, u32>,
    source: Vec<u32>,
    geometry: Vec<Edge>,
}

impl FrameEdges {
    fn index(&mut self, id: u32) -> Result<()> {
        if let std::collections::hash_map::Entry::Vacant(entry) = self.ids.entry(id) {
            let local = u32::try_from(self.source.len())
                .map_err(|_| Error::Decode("too many source edges in an atom frame"))?;
            self.source.push(id);
            entry.insert(local);
        }
        Ok(())
    }

    fn merge(&mut self, geometry: &[Edge]) -> Result<()> {
        let mut groups = FxHashMap::<_, Vec<usize>>::default();
        for (local, &id) in self.source.iter().enumerate() {
            let edge = &geometry[id as usize];
            groups
                .entry((edge.line, edge.left, edge.right))
                .or_default()
                .push(local);
        }
        let mut merged = vec![None; self.source.len()];
        let mut representative = (0..self.source.len()).collect::<Vec<_>>();
        let edge = |local: usize| &geometry[self.source[local] as usize];
        for group in groups.values_mut().filter(|group| group.len() > 1) {
            group.sort_unstable_by(|&a, &b| edge(a).exact_points().cmp(edge(b).exact_points()));
            let mut from = 0;
            while from < group.len() {
                let first = edge(group[from]);
                let mut last = first;
                let mut until = from + 1;
                let mut keep = group[from];
                while let Some(&local) = group.get(until) {
                    let candidate = edge(local);
                    if candidate.exact_points()[0] > last.exact_points()[1] {
                        break;
                    }
                    if candidate.exact_points()[1] > last.exact_points()[1] {
                        last = candidate;
                    }
                    keep = keep.min(local);
                    until += 1;
                }
                if until > from + 1 {
                    for &local in &group[from..until] {
                        representative[local] = keep;
                    }
                    merged[keep] = Some(Edge::new(
                        [
                            first.exact_points()[0].clone(),
                            last.exact_points()[1].clone(),
                        ],
                        first.left,
                        first.right,
                    )?);
                }
                from = until;
            }
        }
        let mut ids = vec![0; self.source.len()];
        for (local, &keep) in representative.iter().enumerate() {
            if local == keep {
                ids[keep] = u32::try_from(self.geometry.len())
                    .map_err(|_| Error::Decode("too many merged edges in an atom frame"))?;
                self.geometry
                    .push(merged[keep].take().unwrap_or_else(|| edge(keep).clone()));
            }
            self.ids.insert(self.source[local], ids[keep]);
        }
        Ok(())
    }
}

impl<A> AtomBlock<A> {
    pub(crate) fn join_frames(areas: Vec<A>, frames: Vec<AtomBlock<()>>) -> Result<Self> {
        let key = frames
            .first()
            .ok_or(Error::Decode("atom block has no frames"))?
            .key;
        let mut result = Self {
            key,
            areas,
            chains: Vec::new(),
            atoms: Vec::new(),
            vertices: Vec::new(),
            edges: Vec::new(),
            cells: Vec::new(),
        };
        for frame in frames {
            if frame.key != key {
                return Err(Error::Decode("mixed coarse keys in atom block"));
            }
            let chain = frame_base(result.chains.len(), frame.chains.len(), "too many chains")?;
            let atom = frame_base(result.atoms.len(), frame.atoms.len(), "too many atoms")?;
            let edge = frame_base(
                result.edges.len(),
                frame.edges.len(),
                "too many edges in an atom block",
            )?;
            result.chains.extend(frame.chains);
            result.atoms.extend(frame.atoms.into_iter().map(|mut row| {
                row.chain += chain;
                row
            }));
            result.vertices.extend(
                frame
                    .vertices
                    .into_iter()
                    .map(|(point, id)| (point, id + chain)),
            );
            result.edges.extend(frame.edges.into_iter().map(|mut edge| {
                edge.left += atom;
                edge.right += atom;
                edge
            }));
            result.cells.extend(frame.cells.into_iter().map(|mut span| {
                span.cell.remap_atoms(|id| id + atom);
                span.cell.remap_edges(|id| id + edge);
                span
            }));
        }
        result.vertices.sort_unstable();
        result.cells.sort_unstable_by_key(|span| span.first);
        if result
            .vertices
            .windows(2)
            .any(|pair| pair[0].0 >= pair[1].0)
            || result
                .cells
                .windows(2)
                .any(|pair| pair[0].last >= pair[1].first)
        {
            return Err(Error::Decode("overlapping atom frames"));
        }
        Ok(result)
    }
}

impl<A> AtomBlock<A> {
    pub(crate) fn split_frames(&self) -> Result<BTreeMap<[u32; 2], AtomBlock<()>>> {
        const COLUMNS: u32 = FRAME_COLUMNS;
        let mut groups: BTreeMap<_, FrameParts<'_>> = BTreeMap::new();
        for span in &self.cells {
            let mut first = span.first;
            while first <= span.last {
                let key = frame_key(first);
                let last = (((first / COLUMNS) + 1) * COLUMNS - 1).min(span.last);
                groups
                    .entry(key)
                    .or_default()
                    .spans
                    .push((first, last, &span.cell));
                first = last + 1;
            }
        }
        for &(point, chain) in &self.vertices {
            let key = frame_key(cell(point[0], point[1]));
            groups.entry(key).or_default().vertices.push((point, chain));
        }
        groups
            .into_iter()
            .map(|(key, parts)| Ok((key, self.frame_part(parts)?)))
            .collect()
    }

    fn frame_part(&self, parts: FrameParts<'_>) -> Result<AtomBlock<()>> {
        let mut used_atoms = BTreeSet::new();
        let mut edges = FrameEdges::default();
        for &(first, _, cell) in &parts.spans {
            cell.atoms(&self.edges, &mut used_atoms);
            cell.visit_edges(cell_box(first), &mut |id, _| edges.index(id))?;
        }
        edges.merge(&self.edges)?;
        let used_chains = used_atoms
            .iter()
            .map(|&id| self.atoms[id as usize].chain)
            .chain(parts.vertices.iter().map(|&(_, chain)| chain))
            .collect::<BTreeSet<_>>();
        let table = |sources: &BTreeSet<u32>| {
            sources
                .iter()
                .enumerate()
                .map(|(index, &id)| {
                    let local = u32::try_from(index)
                        .map_err(|_| Error::Decode("too many rows in an atom frame table"))?;
                    Ok((id, local))
                })
                .collect::<Result<BTreeMap<_, _>>>()
        };
        let chain_ids = table(&used_chains)?;
        let atom_ids = table(&used_atoms)?;
        Ok(AtomBlock {
            key: self.key,
            areas: vec![(); self.areas.len()],
            chains: used_chains
                .into_iter()
                .map(|id| self.chains[id as usize].clone())
                .collect(),
            atoms: used_atoms
                .into_iter()
                .map(|id| {
                    let atom = &self.atoms[id as usize];
                    Atom {
                        id: atom.id,
                        chain: chain_ids[&atom.chain],
                    }
                })
                .collect(),
            vertices: parts
                .vertices
                .into_iter()
                .map(|(point, chain)| (point, chain_ids[&chain]))
                .collect(),
            edges: edges
                .geometry
                .into_iter()
                .map(|mut edge| {
                    edge.left = atom_ids[&edge.left];
                    edge.right = atom_ids[&edge.right];
                    edge
                })
                .collect(),
            cells: parts
                .spans
                .into_iter()
                .map(|(first, last, original)| {
                    let mut cell = original.clone();
                    cell.remap_atoms(|id| atom_ids[&id]);
                    cell.remap_edges(|id| edges.ids[&id]);
                    Span { first, last, cell }
                })
                .collect(),
        })
    }

    pub(crate) fn resolve_atoms(
        &mut self,
        mut global: impl FnMut(u32) -> Result<u32>,
    ) -> Result<()> {
        let mut known = BTreeMap::new();
        let mut atoms = Vec::new();
        let mut remap = Vec::new();
        for mut atom in std::mem::take(&mut self.atoms) {
            atom.id = global(atom.id)?;
            let id = if let Some(&index) = known.get(&atom.id) {
                let previous: &Atom = &atoms[index];
                if previous.chain != atom.chain {
                    return Err(Error::Decode("an atom spans two different area chains"));
                }
                index
            } else {
                let index = atoms.len();
                known.insert(atom.id, index);
                atoms.push(atom);
                index
            };
            remap.push(u32::try_from(id).map_err(|_| Error::Decode("too many atoms in a block"))?);
        }
        self.atoms = atoms;
        for edge in &mut self.edges {
            edge.left = remap[edge.left as usize];
            edge.right = remap[edge.right as usize];
        }
        for span in &mut self.cells {
            span.cell.remap_atoms(|atom| remap[atom as usize]);
        }
        Ok(())
    }
}

impl Edge {
    pub(crate) fn coordinate_bytes(&self) -> usize {
        match self.points.as_deref() {
            Some(Coordinates::Exact(_)) => {
                std::mem::size_of::<Coordinates>()
                    + std::mem::size_of::<[Point; 2]>()
                    + 16 * std::mem::size_of::<u64>()
            }
            Some(Coordinates::Distance(_)) => std::mem::size_of::<Coordinates>(),
            None => 0,
        }
    }

    pub(crate) fn distance_in_leaf(&self, bounds: Bounds) -> Option<[[f64; 2]; 2]> {
        match self.points.as_deref() {
            Some(Coordinates::Distance(points)) => points.clip(self.line, bounds),
            _ => None,
        }
    }

    fn intersects(&self, [west, south, east, north]: Bounds) -> bool {
        let [left, bottom, right, top] = self.touch;
        if west > right || east < left || south > top || north < bottom {
            return false;
        }
        let [dx, dy, intercept] = self.line.map(i128::from);
        let [first, last] = if dy >= 0 { [east, west] } else { [west, east] };
        let side = |x, y| intercept + dx * i128::from(y) - dy * i128::from(x);
        side(first, south) <= 0 && side(last, north) >= 0
    }

    fn exact_points(&self) -> &[Point; 2] {
        self.points
            .as_deref()
            .and_then(|points| match points {
                Coordinates::Exact(points) => Some(points.as_ref()),
                Coordinates::Distance(_) => None,
            })
            .expect("producer keeps exact edge endpoints")
    }

    fn decode(
        input: &mut &[u8],
        previous: &mut [i32; 2],
        atoms: usize,
        coordinates: CoordinateUse,
    ) -> Result<Self> {
        let mut read = |axis: usize| -> Result<EncodedCoordinate> {
            let value = EncodedCoordinate::decode(input, previous[axis])?;
            previous[axis] = value.whole;
            Ok(value)
        };
        let points = [[read(0)?, read(1)?], [read(0)?, read(1)?]];
        let left = index(input, atoms)?;
        let right = index(input, atoms)?;
        if points
            .iter()
            .flatten()
            .all(|value| value.fraction.is_none())
        {
            let points = points.map(|point| point.map(|value| value.whole));
            if points[0] >= points[1] {
                return Err(Error::Decode("an atom edge has unordered endpoints"));
            }
            return Self::integer(points, left, right, coordinates);
        }
        if let Some(edge) = Self::fractional_word(&points, left, right, coordinates) {
            return Ok(edge);
        }
        let points = points.map(|point| point.map(EncodedCoordinate::rational));
        if points[0] >= points[1] {
            return Err(Error::Decode("an atom edge has unordered endpoints"));
        }
        Self::rational(points, left, right, coordinates)
    }

    pub(crate) fn new(points: [Point; 2], left: u32, right: u32) -> Result<Self> {
        let integer_point = |point: &Point| {
            let [x, y] = point;
            if x.is_integer() && y.is_integer() {
                Some([x.numer().to_i32()?, y.numer().to_i32()?])
            } else {
                None
            }
        };
        if let Some((a, b)) = integer_point(&points[0]).zip(integer_point(&points[1])) {
            return Self::integer([a, b], left, right, CoordinateUse::Exact);
        }
        Self::rational(points, left, right, CoordinateUse::Exact)
    }

    fn integer(
        [[west, a], [east, b]]: [[i32; 2]; 2],
        left: u32,
        right: u32,
        coordinates: CoordinateUse,
    ) -> Result<Self> {
        let x = i64::from(east) - i64::from(west);
        let y = i64::from(b) - i64::from(a);
        let (dx, dy) = if x == 0 {
            (0, 1)
        } else if matches!(coordinates, CoordinateUse::Exact) {
            let mut divisor = x.abs();
            let mut other = y.abs();
            while other != 0 {
                (divisor, other) = (other, divisor % other);
            }
            let signed = divisor * x.signum();
            (x / signed, y / signed)
        } else {
            (x.abs(), y * x.signum())
        };
        let (south, north) = (a.min(b), a.max(b));
        let extent = [west, south, east, north];
        let intercept = i128::from(dy) * i128::from(west) - i128::from(dx) * i128::from(a);
        Ok(Self {
            points: coordinates.integer([[west, a], [east, b]], extent),
            left,
            right,
            line: [
                dx,
                dy,
                i64::try_from(intercept)
                    .map_err(|_| Error::Decode("atom edge intercept overflows"))?,
            ],
            touch: extent,
            north_ceil: north,
        })
    }

    fn rational(
        points: [Point; 2],
        left: u32,
        right: u32,
        coordinates: CoordinateUse,
    ) -> Result<Self> {
        let [a, b] = &points;
        let diff = |axis: usize| {
            (
                b[axis].numer() * a[axis].denom() - a[axis].numer() * b[axis].denom(),
                b[axis].denom() * a[axis].denom(),
            )
        };
        let (x, x_den) = diff(0);
        let (dx, dy) = if x.is_zero() {
            (0, 1)
        } else {
            let (y, y_den) = diff(1);
            let slope = BigRational::new(y * x_den, x * y_den);
            let coordinate_delta = |value: &BigInt| {
                value
                    .to_i64()
                    .filter(|value| (-3_600_000_000..=3_600_000_000).contains(value))
                    .ok_or(Error::Decode("atom edge has an invalid integer slope"))
            };
            (
                coordinate_delta(slope.denom())?,
                coordinate_delta(slope.numer())?,
            )
        };
        let intercept = BigRational::new(
            a[0].numer() * dy * a[1].denom() - a[1].numer() * dx * a[0].denom(),
            a[0].denom() * a[1].denom(),
        );
        if !intercept.is_integer() {
            return Err(Error::Decode(
                "atom edge does not lie on an integer-source line",
            ));
        }
        let intercept = intercept
            .to_i64()
            .ok_or(Error::Decode("atom edge intercept overflows"))?;
        let (south, north) = if a[1] <= b[1] {
            (&a[1], &b[1])
        } else {
            (&b[1], &a[1])
        };
        let rounded = |value: BigRational| {
            value
                .to_i32()
                .ok_or(Error::Decode("atom edge coordinate out of range"))
        };
        let south = rounded(south.ceil())?;
        let north_ceil = rounded(north.ceil())?;
        let touch = [
            rounded(a[0].ceil())?,
            south,
            rounded(b[0].floor())?,
            rounded(north.floor())?,
        ];
        Ok(Self {
            points: coordinates.rational(points)?,
            left,
            right,
            line: [dx, dy, intercept],
            touch,
            north_ceil,
        })
    }

    fn fractional_word(
        points: &[[EncodedCoordinate; 2]; 2],
        left: u32,
        right: u32,
        coordinates: CoordinateUse,
    ) -> Option<Self> {
        if matches!(coordinates, CoordinateUse::Exact) {
            return None;
        }
        let [a, b] = points;
        let ratios = |point: &[EncodedCoordinate; 2]| {
            Some([point[0].ratio_in_word()?, point[1].ratio_in_word()?])
        };
        let [start, end] = [ratios(a)?, ratios(b)?];
        let diff = |axis: usize| {
            let [a, b] = [&start[axis], &end[axis]];
            let (a_num, a_den) = (i128::from(*a.numer()), i128::from(*a.denom()));
            let (b_num, b_den) = (i128::from(*b.numer()), i128::from(*b.denom()));
            (b_num * a_den - a_num * b_den, a_den * b_den)
        };
        let (x, x_den) = diff(0);
        let (y, y_den) = diff(1);
        if (x, y) <= (0, 0) {
            return None;
        }
        let (dx, dy) = if x == 0 {
            (0, 1)
        } else {
            let numerator = y.checked_mul(x_den)?;
            let slope = Ratio::new(numerator.checked_abs()?, x.checked_mul(y_den)?);
            let delta = |value: i128| {
                i64::try_from(value)
                    .ok()
                    .filter(|&value| value <= 3_600_000_000)
            };
            (
                delta(*slope.denom())?,
                delta(*slope.numer())? * if numerator < 0 { -1 } else { 1 },
            )
        };
        let [lon, lat] = &start;
        let numerator = i128::from(*lon.numer()) * i128::from(dy) * i128::from(*lat.denom())
            - i128::from(*lat.numer()) * i128::from(dx) * i128::from(*lon.denom());
        let denominator = i128::from(*lon.denom()) * i128::from(*lat.denom());
        if numerator % denominator != 0 {
            return None;
        }
        let intercept = i64::try_from(numerator / denominator).ok()?;
        let [ay, by] = [&a[1], &b[1]];
        let lat_floor = ay.whole.min(by.whole);
        let lat_ceil = ay.ceil()?.max(by.ceil()?);
        let points = match coordinates {
            CoordinateUse::Distance => Some(Box::new(Coordinates::Distance(
                DistancePoints::from_ratios(
                    &[start, end],
                    [a[0].whole, lat_floor, b[0].ceil()?, lat_ceil],
                ),
            ))),
            CoordinateUse::Exact | CoordinateUse::Crossing => None,
        };
        Some(Self {
            points,
            left,
            right,
            line: [dx, dy, intercept],
            touch: [
                a[0].ceil()?,
                ay.ceil()?.min(by.ceil()?),
                b[0].whole,
                ay.whole.max(by.whole),
            ],
            north_ceil: lat_ceil,
        })
    }
}

impl Cell {
    fn visit_edges(
        &self,
        bounds: Bounds,
        visit: &mut impl FnMut(u32, Bounds) -> Result<()>,
    ) -> Result<()> {
        match self {
            Self::Interior(_) => Ok(()),
            Self::Border { edges, .. } => edges.iter().try_for_each(|&id| visit(id, bounds)),
            Self::Split { pivot, children } => {
                for (child, bounds) in children.iter().zip(quarters(bounds, *pivot)) {
                    child.visit_edges(bounds, visit)?;
                }
                Ok(())
            }
        }
    }

    fn atoms(&self, geometry: &[Edge], atoms: &mut BTreeSet<u32>) {
        match self {
            Self::Interior(atom) => {
                atoms.insert(*atom);
            }
            Self::Border { east, edges } => {
                atoms.extend(east.iter().map(|&(_, atom)| atom));
                for &edge in edges {
                    let edge = &geometry[edge as usize];
                    atoms.extend([edge.left, edge.right]);
                }
            }
            Self::Split { children, .. } => {
                for child in children.as_ref() {
                    child.atoms(geometry, atoms);
                }
            }
        }
    }

    fn remap_atoms(&mut self, id: impl Fn(u32) -> u32 + Copy) {
        match self {
            Self::Interior(atom) => *atom = id(*atom),
            Self::Border { east, .. } => {
                for (_, atom) in east {
                    *atom = id(*atom);
                }
            }
            Self::Split { children, .. } => {
                for child in children.as_mut() {
                    child.remap_atoms(id);
                }
            }
        }
    }

    fn remap_edges(&mut self, id: impl Fn(u32) -> u32 + Copy) {
        match self {
            Self::Interior(_) => {}
            Self::Border { edges, .. } => {
                for edge in edges {
                    *edge = id(*edge);
                }
            }
            Self::Split { children, .. } => {
                for child in children.as_mut() {
                    child.remap_edges(id);
                }
            }
        }
    }

    fn locate(&self, geometry: &[Edge], bounds: Bounds, point: [i32; 2]) -> Located {
        match self {
            Self::Interior(atom) => Located::One(*atom),
            Self::Border { east, edges } => {
                let [lon, lat] = point;
                let mut touching = BTreeSet::new();
                let mut nearest: Option<(i128, i128, i128, u32)> = None;
                for &edge in edges {
                    let edge = &geometry[edge as usize];
                    let [dx, dy, intercept] = edge.line.map(i128::from);
                    let at_lat = intercept + dx * i128::from(lat);
                    let at_lon = dy * i128::from(lon);
                    let [west, south, east, north] = edge.touch;
                    if at_lat == at_lon
                        && (west..=east).contains(&lon)
                        && (south..=north).contains(&lat)
                    {
                        touching.extend([edge.left, edge.right]);
                        continue;
                    }
                    let low = edge.touch[1];
                    let high = edge.north_ceil;
                    let direction = dy.signum();
                    if !(low..high.min(bounds[3])).contains(&lat)
                        || (at_lat - at_lon) * direction <= 0
                    {
                        continue;
                    }
                    let (x, denominator, tangent) = (at_lat * direction, dy.abs(), dx * direction);
                    let east = i128::from(bounds[2]) * denominator;
                    if x > east || (x == east && dx != 0 && dy > 0) {
                        continue;
                    }
                    if nearest.is_none_or(|(previous, divisor, previous_tangent, _)| {
                        (x * divisor, tangent * divisor)
                            < (previous * denominator, previous_tangent * denominator)
                    }) {
                        let atom = if direction > 0 { edge.left } else { edge.right };
                        nearest = Some((x, denominator, tangent, atom));
                    }
                }
                if touching.is_empty() {
                    let atom = nearest.map_or_else(
                        || {
                            let index = east.partition_point(|(upper, _)| *upper <= lat);
                            east[index.min(east.len() - 1)].1
                        },
                        |(_, _, _, atom)| atom,
                    );
                    Located::One(atom)
                } else {
                    Located::Touching(touching)
                }
            }
            Self::Split { pivot, children } => {
                let east = usize::from(point[0] >= pivot[0]);
                let north = usize::from(point[1] >= pivot[1]);
                let quadrant = north * 2 + east;
                children[quadrant].locate(geometry, quarters(bounds, *pivot)[quadrant], point)
            }
        }
    }

    fn encode(&self, out: &mut Vec<u8>, next_edge: &mut u32) {
        match self {
            Self::Interior(chain) => {
                out.push(0);
                put_u64(out, u64::from(*chain));
            }
            Self::Border { east, edges } => {
                out.push(1);
                put_u64(out, east.len() as u64);
                for (latitude, atom) in east {
                    put_i64(out, i64::from(*latitude));
                    put_u64(out, u64::from(*atom));
                }
                put_u64(out, edges.len() as u64);
                for &edge in edges {
                    put_u64(out, u64::from(*next_edge - edge));
                    *next_edge += u32::from(edge == *next_edge);
                }
            }
            Self::Split { children, .. } => {
                out.push(2);
                for child in children.as_ref() {
                    child.encode(out, next_edge);
                }
            }
        }
    }

    fn decode(
        input: &mut &[u8],
        atoms: usize,
        geometry: &[Edge],
        next_edge: &mut u32,
        bounds: Bounds,
        depth: u8,
    ) -> Result<Self> {
        match get_u8(input)? {
            0 => Ok(Self::Interior(index(input, atoms)?)),
            1 => {
                let east = decode_list(input, |input| {
                    let upper = i32::try_from(get_i64(input)?)
                        .map_err(|_| Error::Decode("atom cell profile latitude out of range"))?;
                    Ok((upper, index(input, atoms)?))
                })?;
                if east.is_empty() || east.windows(2).any(|pair| pair[0].0 > pair[1].0) {
                    return Err(Error::Decode("invalid atom cell boundary profile"));
                }
                let edges = decode_list(input, |input| {
                    let id = next_edge
                        .checked_sub(number(input)?)
                        .ok_or(Error::Decode("invalid atom edge reference"))?;
                    let edge = geometry
                        .get(id as usize)
                        .ok_or(Error::Decode("atom edge reference out of range"))?;
                    if !edge.intersects(bounds) {
                        return Err(Error::Decode("an atom edge lies outside its cell"));
                    }
                    *next_edge += u32::from(id == *next_edge);
                    Ok(id)
                })?;
                Ok(Self::Border { east, edges })
            }
            2 if depth < MAX_DEPTH => {
                let bounds =
                    quadrants(bounds).ok_or(Error::Decode("an atom cell cannot subdivide"))?;
                let mut decode =
                    |bounds| Self::decode(input, atoms, geometry, next_edge, bounds, depth + 1);
                Ok(Self::Split {
                    pivot: [bounds[1][0], bounds[2][1]],
                    children: Box::new([
                        decode(bounds[0])?,
                        decode(bounds[1])?,
                        decode(bounds[2])?,
                        decode(bounds[3])?,
                    ]),
                })
            }
            _ => Err(Error::Decode("unknown or excessively nested atom cell")),
        }
    }
}

pub(crate) fn decode_list<T>(
    input: &mut &[u8],
    mut decode: impl FnMut(&mut &[u8]) -> Result<T>,
) -> Result<Vec<T>> {
    let len = usize::try_from(get_u64(input)?)
        .map_err(|_| Error::Decode("atom list length overflows"))?;
    if len > input.len() {
        return Err(Error::Decode("atom list is truncated"));
    }
    (0..len).map(|_| decode(input)).collect()
}

fn index(input: &mut &[u8], len: usize) -> Result<u32> {
    let id = number(input)?;
    if id as usize >= len {
        return Err(Error::Decode("atom table index out of range"));
    }
    Ok(id)
}

fn frame_base(existing: usize, incoming: usize, message: &'static str) -> Result<u32> {
    let existing = u32::try_from(existing).map_err(|_| Error::Decode(message))?;
    let incoming = u32::try_from(incoming).map_err(|_| Error::Decode(message))?;
    existing
        .checked_add(incoming)
        .ok_or(Error::Decode(message))?;
    Ok(existing)
}

pub(crate) fn number(input: &mut &[u8]) -> Result<u32> {
    u32::try_from(get_u64(input)?).map_err(|_| Error::Decode("atom number is out of range"))
}

fn degrees_e7(input: &mut &[u8]) -> Result<i32> {
    i32::try_from(get_i64(input)?)
        .map_err(|_| Error::Decode("atom latitude or longitude is out of range"))
}

fn whole(value: i32) -> BigRational {
    BigRational::from_integer(value.into())
}

fn put_coordinate(out: &mut Vec<u8>, coordinate: &BigRational, previous: i32) -> Result<i32> {
    let floor = coordinate.floor().to_integer();
    let whole = floor
        .to_i32()
        .ok_or(Error::Decode("atom edge coordinate out of range"))?;
    let remainder = coordinate.numer() - &floor * coordinate.denom();
    let fractional = !remainder.is_zero();
    let delta = i64::from(whole) - i64::from(previous);
    put_i64(out, (delta << 1) | i64::from(fractional));
    if fractional {
        put_wide(
            out,
            remainder
                .to_u128()
                .ok_or(Error::Decode("atom coordinate remainder overflows"))?,
        );
        let denominator = coordinate
            .denom()
            .to_u128()
            .ok_or(Error::Decode("atom coordinate denominator overflows"))?;
        put_wide(out, denominator - 1);
    }
    Ok(whole)
}

struct EncodedCoordinate {
    whole: i32,
    fraction: Option<(u128, u128)>,
}

impl EncodedCoordinate {
    fn ceil(&self) -> Option<i32> {
        self.whole.checked_add(i32::from(self.fraction.is_some()))
    }

    fn ratio_in_word(&self) -> Option<Ratio<i64>> {
        let Some((remainder, denominator)) = self.fraction else {
            return Some(Ratio::from_integer(i64::from(self.whole)));
        };
        let denominator = i64::from(i32::try_from(denominator).ok()?);
        let remainder = i64::try_from(remainder).ok()?;
        let reduced = Ratio::new(remainder, denominator);
        Some(Ratio::new_raw(
            i64::from(self.whole) * reduced.denom() + reduced.numer(),
            *reduced.denom(),
        ))
    }

    fn decode(input: &mut &[u8], previous: i32) -> Result<Self> {
        let flag = get_i64(input)?;
        let whole = i32::try_from(i64::from(previous).saturating_add(flag >> 1))
            .map_err(|_| Error::Decode("atom edge coordinate out of range"))?;
        if flag & 1 == 0 {
            return Ok(Self {
                whole,
                fraction: None,
            });
        }
        let remainder = wide(input)?;
        let denominator = wide(input)?
            .checked_add(1)
            .ok_or(Error::Decode("atom coordinate denominator overflows"))?;
        if remainder == 0 || remainder >= denominator {
            return Err(Error::Decode("invalid atom coordinate remainder"));
        }
        Ok(Self {
            whole,
            fraction: Some((remainder, denominator)),
        })
    }

    fn rational(self) -> BigRational {
        let Some((remainder, denominator)) = self.fraction else {
            return whole(self.whole);
        };
        let denominator = BigInt::from(denominator);
        BigRational::new(
            BigInt::from(self.whole) * &denominator + remainder,
            denominator,
        )
    }
}

fn put_wide(out: &mut Vec<u8>, mut value: u128) {
    while value >= 128 {
        out.push((value as u8) | 128);
        value >>= 7;
    }
    out.push(value as u8);
}

fn wide(input: &mut &[u8]) -> Result<u128> {
    let mut value = 0;
    for shift in (0..128).step_by(7) {
        let byte = get_u8(input)?;
        let digit = u128::from(byte & 127);
        if digit > u128::MAX >> shift {
            return Err(Error::Decode("atom coordinate integer overflows"));
        }
        value |= digit << shift;
        if byte < 128 {
            return Ok(value);
        }
    }
    Err(Error::Decode("atom coordinate integer is truncated"))
}

pub(crate) fn geometry_bytes<A>(block: &AtomBlock<A>) -> usize {
    fn cell_bytes(cell: &Cell) -> usize {
        match cell {
            Cell::Interior(_) => 0,
            Cell::Split { children, .. } => {
                std::mem::size_of_val(children.as_ref())
                    + children.iter().map(cell_bytes).sum::<usize>()
            }
            Cell::Border { east, edges } => {
                east.capacity() * std::mem::size_of::<(i32, u32)>()
                    + edges.capacity() * std::mem::size_of::<u32>()
            }
        }
    }
    std::mem::size_of::<AtomBlock<A>>()
        + block.areas.capacity() * std::mem::size_of::<A>()
        + block.chains.capacity() * std::mem::size_of::<Vec<u32>>()
        + block
            .chains
            .iter()
            .map(|chain| chain.capacity() * std::mem::size_of::<u32>())
            .sum::<usize>()
        + block.atoms.capacity() * std::mem::size_of::<Atom>()
        + block.vertices.capacity() * std::mem::size_of::<([i32; 2], u32)>()
        + block.edges.capacity() * std::mem::size_of::<Edge>()
        + block
            .edges
            .iter()
            .map(Edge::coordinate_bytes)
            .sum::<usize>()
        + block.cells.capacity() * std::mem::size_of::<Span>()
        + block
            .cells
            .iter()
            .map(|span| cell_bytes(&span.cell))
            .sum::<usize>()
}
