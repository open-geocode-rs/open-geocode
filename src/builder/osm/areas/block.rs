use std::collections::{BTreeMap, BTreeSet};

use num_rational::BigRational;
use num_traits::{ToPrimitive, Zero};

use crate::{
    error::{Error, Result},
    search::structured::{cell, cell_box},
    util::codec::{get_i64, get_u8, get_u64, put_i64, put_u64},
};

use super::{
    super::{
        boundary::BoundaryCandidate,
        checkpoint::{get_f64, put_f64},
    },
    geometry::{Bounds, Point, integer},
};

pub(super) const BLOCK_ROWS: u32 = 64;
pub(super) const BLOCK_COLUMNS: u32 = 256;
const MAX_DEPTH: u8 = 18;

pub(in super::super) fn block_of(cell: u32) -> [u32; 2] {
    [(cell >> 16) / BLOCK_ROWS, (cell & 0xFFFF) / BLOCK_COLUMNS]
}

pub(super) fn quadrants([west, south, east, north]: Bounds) -> Option<[Bounds; 4]> {
    let mid = |lo, hi| i32::try_from((i64::from(lo) + i64::from(hi)).div_euclid(2)).ok();
    let x = mid(west, east)?;
    let y = mid(south, north)?;
    (west < x && south < y).then_some([
        [west, south, x, y],
        [x, south, east, y],
        [west, y, x, north],
        [x, y, east, north],
    ])
}

#[derive(Clone)]
pub(super) struct Edge {
    points: [Point; 2],
    left: u32,
    right: u32,
    line: [i128; 3],
    touch: Bounds,
    latitudes: [i32; 2],
}

#[derive(Clone)]
pub(super) enum Cell {
    Interior(u32),
    Border {
        east: Vec<(i32, u32)>,
        edges: Vec<Edge>,
    },
    Split(Box<[Cell; 4]>),
}

pub(super) struct Span {
    pub(super) first: u32,
    pub(super) last: u32,
    pub(super) cell: Cell,
}

pub(super) struct Atom {
    pub(super) id: u32,
    pub(super) chain: u32,
}

pub(crate) struct AtomBlock<A = BoundaryCandidate> {
    pub(super) key: [u32; 2],
    pub(super) areas: Vec<A>,
    pub(super) chains: Vec<Vec<u32>>,
    pub(super) atoms: Vec<Atom>,
    pub(super) vertices: Vec<([i32; 2], u32)>,
    pub(super) cells: Vec<Span>,
}

impl<A> AtomBlock<A> {
    pub(in super::super) fn key(&self) -> [u32; 2] {
        self.key
    }

    pub(in super::super) fn areas(&self) -> &[A] {
        &self.areas
    }

    pub(in super::super) fn containing_areas(&self, lon_e7: i32, lat_e7: i32) -> Option<Vec<&A>> {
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
            let chain = self.vertices[vertex].1;
            return Some(
                self.chains[chain as usize]
                    .iter()
                    .map(|&area| &self.areas[area as usize])
                    .collect(),
            );
        }
        let Some(span) = self.span(key) else {
            return Some(Vec::new());
        };
        let ids = span.cell.locate(cell_box(key), [lon_e7, lat_e7]);
        Some(self.areas_for(ids.into_iter().map(|atom| self.atoms[atom as usize].chain)))
    }

    pub(in super::super) fn areas_in_cell(&self, key: u32) -> Option<Vec<&A>> {
        if block_of(key) != self.key {
            return None;
        }
        let mut atoms = BTreeSet::new();
        if let Some(span) = self.span(key) {
            span.cell.atoms(&mut atoms);
        }
        let [west, south, east, north] = cell_box(key);
        let start = self.vertices.partition_point(|&([lon, _], _)| lon < west);
        let end = self.vertices.partition_point(|&([lon, _], _)| lon <= east);
        let vertices = self.vertices[start..end]
            .iter()
            .filter_map(|&([_, lat], chain)| (south..=north).contains(&lat).then_some(chain));
        Some(
            self.areas_for(
                atoms
                    .into_iter()
                    .map(|atom| self.atoms[atom as usize].chain)
                    .chain(vertices),
            ),
        )
    }

    fn span(&self, key: u32) -> Option<&Span> {
        let at = self.cells.partition_point(|span| span.last < key);
        self.cells.get(at).filter(|span| key >= span.first)
    }

    fn areas_for(&self, chains: impl Iterator<Item = u32>) -> Vec<&A> {
        chains
            .flat_map(|id| &self.chains[id as usize])
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(|area| &self.areas()[area as usize])
            .collect()
    }

    pub(super) fn encode_geometry(&self, out: &mut Vec<u8>) -> Result<()> {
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
        put_u64(out, self.cells.len() as u64);
        for span in &self.cells {
            put_u64(out, u64::from(span.first));
            put_u64(out, u64::from(span.last - span.first));
            span.cell.encode(out, cell_box(span.first))?;
        }
        Ok(())
    }

    pub(super) fn decode_geometry(mut input: &[u8], areas: Vec<A>) -> Result<Self> {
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
        let cells = decode_list(&mut input, |input| {
            let first = number(input)?;
            let last = first
                .checked_add(number(input)?)
                .ok_or(Error::Decode("atom cell span overflows"))?;
            if first >> 16 != last >> 16 || block_of(first) != key || block_of(last) != key {
                return Err(Error::Decode("an atom cell span lies outside its block"));
            }
            let cell = Cell::decode(input, atoms.len(), cell_box(first), 0)?;
            if first != last && !matches!(cell, Cell::Interior(_)) {
                return Err(Error::Decode("an atom cell span contains a border"));
            }
            Ok(Span { first, last, cell })
        })?;
        if !input.is_empty() || cells.windows(2).any(|pair| pair[0].last >= pair[1].first) {
            return Err(Error::Decode("invalid atom block cell sequence"));
        }
        Ok(Self {
            key,
            areas,
            chains,
            atoms,
            vertices,
            cells,
        })
    }
}

#[derive(Default)]
struct FrameParts<'a> {
    spans: Vec<(u32, u32, &'a Cell)>,
    vertices: Vec<([i32; 2], u32)>,
}

impl AtomBlock {
    pub(super) fn encode_rows(&self, out: &mut Vec<u8>) -> u64 {
        put_u64(out, self.areas.len() as u64);
        let start = out.len();
        for area in &self.areas {
            area.encode_atom_row(out);
        }
        let bytes = out.len() - start;
        let count = self
            .areas
            .iter()
            .filter(|area| area.atom_coverage_centroid().is_some())
            .count();
        put_u64(out, count as u64);
        for (id, area) in self.areas.iter().enumerate() {
            if let Some([lon, lat]) = area.atom_coverage_centroid() {
                put_u64(out, id as u64);
                put_f64(out, lon);
                put_f64(out, lat);
            }
        }
        (bytes + count * 16) as u64
    }

    pub(super) fn decode_rows(mut input: &[u8]) -> Result<Vec<BoundaryCandidate>> {
        let mut areas = decode_list(&mut input, BoundaryCandidate::decode_atom_row)?;
        let mut previous = None;
        for (index, centroid) in decode_list(&mut input, |input| {
            let id = index(input, areas.len())?;
            let [lon, lat] = [get_f64(input)?, get_f64(input)?];
            if !(-180.0..=180.0).contains(&lon) || !(-90.0..=90.0).contains(&lat) {
                return Err(Error::Decode("invalid atom area coverage centroid"));
            }
            Ok((id, [lon, lat]))
        })? {
            if previous.is_some_and(|previous| index <= previous) {
                return Err(Error::Decode(
                    "atom coverage centroids are not ordered by area id",
                ));
            }
            areas[index as usize].set_atom_coverage_centroid(centroid);
            previous = Some(index);
        }
        if !input.is_empty() {
            return Err(Error::Decode("trailing atom area rows"));
        }
        Ok(areas)
    }

    pub(super) fn join_frames(
        areas: Vec<BoundaryCandidate>,
        frames: Vec<AtomBlock<()>>,
    ) -> Result<Self> {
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
            cells: Vec::new(),
        };
        for frame in frames {
            if frame.key != key {
                return Err(Error::Decode("mixed coarse keys in atom block"));
            }
            let chain =
                u32::try_from(result.chains.len()).map_err(|_| Error::Decode("too many chains"))?;
            let atom =
                u32::try_from(result.atoms.len()).map_err(|_| Error::Decode("too many atoms"))?;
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
            result.cells.extend(frame.cells.into_iter().map(|mut span| {
                span.cell.remap(|id| id + atom);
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

    pub(super) fn split_frames(&self) -> BTreeMap<[u32; 2], AtomBlock<()>> {
        const COLUMNS: u32 = super::frame::FRAME_COLUMNS;
        let mut groups: BTreeMap<_, FrameParts<'_>> = BTreeMap::new();
        for span in &self.cells {
            let mut first = span.first;
            while first <= span.last {
                let key = super::frame::frame_key(first);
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
            let key = super::frame::frame_key(cell(point[0], point[1]));
            groups.entry(key).or_default().vertices.push((point, chain));
        }
        groups
            .into_iter()
            .map(|(key, parts)| (key, self.frame_part(parts)))
            .collect()
    }

    fn frame_part(&self, parts: FrameParts<'_>) -> AtomBlock<()> {
        let mut used_atoms = BTreeSet::new();
        for (_, _, cell) in &parts.spans {
            cell.atoms(&mut used_atoms);
        }
        let used_chains = used_atoms
            .iter()
            .map(|&id| self.atoms[id as usize].chain)
            .chain(parts.vertices.iter().map(|&(_, chain)| chain))
            .collect::<BTreeSet<_>>();
        let table = |sources: &BTreeSet<u32>| {
            sources
                .iter()
                .enumerate()
                .map(|(ix, &id)| (id, ix as u32))
                .collect::<BTreeMap<_, _>>()
        };
        let chain_ids = table(&used_chains);
        let atom_ids = table(&used_atoms);
        AtomBlock {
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
            cells: parts
                .spans
                .into_iter()
                .map(|(first, last, original)| {
                    let mut cell = original.clone();
                    cell.remap(|id| atom_ids[&id]);
                    Span { first, last, cell }
                })
                .collect(),
        }
    }

    pub(super) fn resolve_atoms(&mut self, mut global: impl FnMut(u32) -> u32) -> Result<()> {
        let mut known = BTreeMap::new();
        let mut atoms = Vec::new();
        let mut remap = Vec::new();
        for mut atom in std::mem::take(&mut self.atoms) {
            atom.id = global(atom.id);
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
        for span in &mut self.cells {
            span.cell.remap(|atom| remap[atom as usize]);
        }
        Ok(())
    }
}

impl Edge {
    pub(super) fn new(points: [Point; 2], left: u32, right: u32) -> Result<Self> {
        let integer_point = |point: &Point| {
            let [x, y] = point;
            if x.is_integer() && y.is_integer() {
                Some([x.numer().to_i32()?, y.numer().to_i32()?])
            } else {
                None
            }
        };
        if let Some(([west, a], [east, b])) =
            integer_point(&points[0]).zip(integer_point(&points[1]))
        {
            let x = i128::from(east) - i128::from(west);
            let y = i128::from(b) - i128::from(a);
            let (dx, dy) = if x == 0 {
                (0, 1)
            } else {
                let mut divisor = x.abs();
                let mut other = y.abs();
                while other != 0 {
                    (divisor, other) = (other, divisor % other);
                }
                let signed = divisor * x.signum();
                (x / signed, y / signed)
            };
            let (south, north) = (a.min(b), a.max(b));
            return Ok(Self {
                points,
                left,
                right,
                line: [dx, dy, dy * i128::from(west) - dx * i128::from(a)],
                touch: [west, south, east, north],
                latitudes: [south, north],
            });
        }
        let [a, b] = &points;
        let dx = &b[0] - &a[0];
        let dy = &b[1] - &a[1];
        let (dx, dy) = if dx.is_zero() {
            (0, 1)
        } else {
            let slope = dy / dx;
            let coordinate_delta = |value: &num_bigint::BigInt| {
                value
                    .to_i128()
                    .filter(|value| (-3_600_000_000..=3_600_000_000).contains(value))
                    .ok_or(Error::Decode("atom edge has an invalid integer slope"))
            };
            (
                coordinate_delta(slope.denom())?,
                coordinate_delta(slope.numer())?,
            )
        };
        let rational = |value| BigRational::from_integer(num_bigint::BigInt::from(value));
        let intercept = rational(dy) * &a[0] - rational(dx) * &a[1];
        if !intercept.is_integer() {
            return Err(Error::Decode(
                "atom edge does not lie on an integer-source line",
            ));
        }
        let intercept = intercept
            .to_i128()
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
        let latitudes = [south, rounded(north.ceil())?];
        let touch = [
            rounded(a[0].ceil())?,
            south,
            rounded(b[0].floor())?,
            rounded(north.floor())?,
        ];
        Ok(Self {
            points,
            left,
            right,
            line: [dx, dy, intercept],
            touch,
            latitudes,
        })
    }
}

impl Cell {
    fn atoms(&self, atoms: &mut BTreeSet<u32>) {
        match self {
            Self::Interior(atom) => {
                atoms.insert(*atom);
            }
            Self::Border { east, edges } => {
                atoms.extend(east.iter().map(|&(_, atom)| atom));
                for edge in edges {
                    atoms.extend([edge.left, edge.right]);
                }
            }
            Self::Split(children) => {
                for child in children.as_ref() {
                    child.atoms(atoms);
                }
            }
        }
    }

    fn remap(&mut self, id: impl Fn(u32) -> u32 + Copy) {
        match self {
            Self::Interior(atom) => *atom = id(*atom),
            Self::Border { east, edges } => {
                for (_, atom) in east {
                    *atom = id(*atom);
                }
                for edge in edges {
                    edge.left = id(edge.left);
                    edge.right = id(edge.right);
                }
            }
            Self::Split(children) => {
                for child in children.as_mut() {
                    child.remap(id);
                }
            }
        }
    }

    fn locate(&self, bounds: Bounds, point: [i32; 2]) -> BTreeSet<u32> {
        match self {
            Self::Interior(chain) => BTreeSet::from([*chain]),
            Self::Border { east, edges } => {
                let [lon, lat] = point;
                let mut touching = BTreeSet::new();
                let mut nearest: Option<(i128, i128, i128, u32)> = None;
                for edge in edges {
                    let [dx, dy, intercept] = edge.line;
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
                    let [low, high] = edge.latitudes;
                    let direction = dy.signum();
                    if !(low..high).contains(&lat) || (at_lat - at_lon) * direction <= 0 {
                        continue;
                    }
                    let (x, denominator, tangent) = (at_lat * direction, dy.abs(), dx * direction);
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
                    touching.insert(atom);
                }
                touching
            }
            Self::Split(children) => {
                let quarters = quadrants(bounds).expect("validated atom cell subdivision");
                let east = usize::from(point[0] >= quarters[1][0]);
                let north = usize::from(point[1] >= quarters[2][1]);
                let quadrant = north * 2 + east;
                children[quadrant].locate(quarters[quadrant], point)
            }
        }
    }

    fn encode(&self, out: &mut Vec<u8>, bounds: Bounds) -> Result<()> {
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
                for edge in edges {
                    for point in &edge.points {
                        for (coordinate, origin) in point.iter().zip(bounds) {
                            put_local_coordinate(out, coordinate, origin)?;
                        }
                    }
                    put_u64(out, u64::from(edge.left));
                    put_u64(out, u64::from(edge.right));
                }
            }
            Self::Split(children) => {
                out.push(2);
                let quarters =
                    quadrants(bounds).ok_or(Error::Decode("an atom cell cannot subdivide"))?;
                for (child, bounds) in children.iter().zip(quarters) {
                    child.encode(out, bounds)?;
                }
            }
        }
        Ok(())
    }

    fn decode(input: &mut &[u8], chains: usize, bounds: Bounds, depth: u8) -> Result<Self> {
        match get_u8(input)? {
            0 => Ok(Self::Interior(index(input, chains)?)),
            1 => {
                let east = decode_list(input, |input| {
                    let upper = i32::try_from(get_i64(input)?)
                        .map_err(|_| Error::Decode("atom cell profile latitude out of range"))?;
                    Ok((upper, index(input, chains)?))
                })?;
                if east.is_empty() || east.windows(2).any(|pair| pair[0].0 > pair[1].0) {
                    return Err(Error::Decode("invalid atom cell boundary profile"));
                }
                let edges = decode_list(input, |input| {
                    let mut read = |axis: usize| local_coordinate(input, bounds[axis]);
                    let points = [[read(0)?, read(1)?], [read(0)?, read(1)?]];
                    if points[0] >= points[1] {
                        return Err(Error::Decode("an atom edge has unordered endpoints"));
                    }
                    for point in &points {
                        for axis in 0..2 {
                            if !(integer(bounds[axis])..=integer(bounds[axis + 2]))
                                .contains(&point[axis])
                            {
                                return Err(Error::Decode("an atom edge lies outside its cell"));
                            }
                        }
                    }
                    Edge::new(points, index(input, chains)?, index(input, chains)?)
                })?;
                Ok(Self::Border { east, edges })
            }
            2 if depth < MAX_DEPTH => {
                let [sw, se, nw, ne] =
                    quadrants(bounds).ok_or(Error::Decode("an atom cell cannot subdivide"))?;
                Ok(Self::Split(Box::new([
                    Self::decode(input, chains, sw, depth + 1)?,
                    Self::decode(input, chains, se, depth + 1)?,
                    Self::decode(input, chains, nw, depth + 1)?,
                    Self::decode(input, chains, ne, depth + 1)?,
                ])))
            }
            _ => Err(Error::Decode("unknown or excessively nested atom cell")),
        }
    }
}

fn decode_list<T>(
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

pub(super) fn number(input: &mut &[u8]) -> Result<u32> {
    u32::try_from(get_u64(input)?).map_err(|_| Error::Decode("atom number is out of range"))
}

fn degrees_e7(input: &mut &[u8]) -> Result<i32> {
    i32::try_from(get_i64(input)?)
        .map_err(|_| Error::Decode("atom latitude or longitude is out of range"))
}

fn put_local_coordinate(out: &mut Vec<u8>, coordinate: &BigRational, origin: i32) -> Result<()> {
    let floor = coordinate.floor().to_integer();
    let offset = (&floor - origin)
        .to_u64()
        .ok_or(Error::Decode("atom coordinate is before its cell"))?;
    let remainder = coordinate.numer() - &floor * coordinate.denom();
    let fractional = !remainder.is_zero();
    put_u64(out, (offset << 1) | u64::from(fractional));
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
    Ok(())
}

fn local_coordinate(input: &mut &[u8], origin: i32) -> Result<BigRational> {
    let flag = get_u64(input)?;
    let offset =
        i64::try_from(flag >> 1).map_err(|_| Error::Decode("atom coordinate offset overflows"))?;
    let whole = i32::try_from(i64::from(origin).saturating_add(offset))
        .map_err(|_| Error::Decode("atom coordinate overflows its cell"))?;
    if flag & 1 == 0 {
        return Ok(integer(whole));
    }
    let remainder = wide(input)?;
    let denominator = wide(input)?
        .checked_add(1)
        .ok_or(Error::Decode("atom coordinate denominator overflows"))?;
    if remainder == 0 || remainder >= denominator {
        return Err(Error::Decode("invalid atom coordinate remainder"));
    }
    Ok(integer(whole) + BigRational::new(remainder.into(), denominator.into()))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_offsets_preserve_fractional_intersections_wider_than_a_word() {
        let denominator = (1u128 << 92) + 3;
        let fraction = BigRational::new(((1u128 << 73) + 5).into(), denominator.into());
        let source = integer(-1_234_567_890) + fraction;
        let mut bytes = Vec::new();
        put_local_coordinate(&mut bytes, &source, -1_234_567_900).expect("encode exact offset");
        let mut input = bytes.as_slice();
        assert_eq!(
            local_coordinate(&mut input, -1_234_567_900).expect("decode exact offset"),
            source
        );
        assert!(input.is_empty());
    }
}
