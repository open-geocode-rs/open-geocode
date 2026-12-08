use std::collections::BTreeMap;

use crate::error::Result;

use super::geometry::{Bounds, Point, Scalar, corner, integer, midpoint};

type Chain = Vec<u32>;

pub(super) struct Faces {
    pub(super) chains: Vec<Chain>,
    pub(super) anchor: usize,
    pub(super) east: Vec<(Scalar, usize)>,
    pub(super) edges: Vec<([Point; 2], [usize; 2])>,
    pub(super) seams: Vec<Seam>,
}

pub(super) struct Seam {
    pub(super) axis: usize,
    pub(super) coordinate: i32,
    pub(super) interval: [Scalar; 2],
    pub(super) positive: bool,
    pub(super) face: usize,
}

#[derive(Default)]
pub(super) struct Unions(Vec<usize>);

impl Unions {
    pub(super) fn add(&mut self) -> usize {
        let id = self.0.len();
        self.0.push(id);
        id
    }

    pub(super) fn root(&mut self, mut id: usize) -> usize {
        while id != self.0[id] {
            self.0[id] = self.0[self.0[id]];
            id = self.0[id];
        }
        id
    }

    pub(super) fn connect(&mut self, a: usize, b: usize) {
        let (a, b) = (self.root(a), self.root(b));
        self.0[a.max(b)] = a.min(b);
    }

    pub(super) fn roots(&self) -> usize {
        self.0
            .iter()
            .enumerate()
            .filter(|&(index, root)| index == *root)
            .count()
    }
}

struct Strip {
    id: usize,
    lower: [Scalar; 2],
    upper: [Scalar; 2],
    chain: Chain,
}

pub(super) fn interior(bounds: Bounds, chain: Chain) -> Faces {
    let mut seams = Vec::new();
    for axis in 0..2 {
        let other = 1 - axis;
        let interval = [integer(bounds[other]), integer(bounds[other + 2])];
        for (coordinate, positive) in [(bounds[axis], true), (bounds[axis + 2], false)] {
            seams.push(Seam {
                axis,
                coordinate,
                interval: interval.clone(),
                positive,
                face: 0,
            });
        }
    }
    Faces {
        chains: vec![chain],
        anchor: 0,
        east: Vec::new(),
        edges: Vec::new(),
        seams,
    }
}

pub(super) fn arrange(
    bounds: Bounds,
    edges: Vec<([Point; 2], [Chain; 2])>,
    chain_at: impl Fn(&Point) -> Result<Chain>,
) -> Result<Faces> {
    if edges.is_empty() {
        return Ok(interior(bounds, chain_at(&corner(bounds))?));
    }
    let west = integer(bounds[0]);
    let east = integer(bounds[2]);
    let south = integer(bounds[1]);
    let north = integer(bounds[3]);
    let mut cuts = vec![west.clone(), east.clone()];
    for (points, _) in &edges {
        cuts.extend(points.iter().map(|point| point[0].clone()));
    }
    cuts.sort_unstable();
    cuts.dedup();
    let mut unions = Unions::default();
    let mut seams = Vec::new();
    let mut edge_faces = vec![[None; 2]; edges.len()];
    let mut edge_ghosts = Vec::new();
    let mut previous = Vec::<Strip>::new();
    let mut anchor = None;
    for pair in cuts.windows(2) {
        let low_x = &pair[0];
        let high_x = &pair[1];
        let x = average(low_x, high_x);
        let sample = [x.clone(), average(&south, &north)];
        let mut active = edges
            .iter()
            .enumerate()
            .filter(|(_, (points, _))| points[0][0] <= *low_x && points[1][0] >= *high_x)
            .map(|(id, (points, _))| (at_x(points, &x), id))
            .collect::<Vec<_>>();
        active.sort_unstable();
        let mut strips = Vec::new();
        let mut bottom = [south.clone(), south.clone()];
        let mut below: Option<usize> = None;
        for (_, id) in &active {
            let (points, sides) = &edges[*id];
            let top = [at_x(points, low_x), at_x(points, high_x)];
            if bottom != top {
                let face = unions.add();
                if let Some(below) = below {
                    edge_faces[below][0].get_or_insert(face);
                }
                edge_faces[*id][1].get_or_insert(face);
                strips.push(Strip {
                    id: face,
                    lower: bottom,
                    upper: top.clone(),
                    chain: sides[1].clone(),
                });
            }
            bottom = top;
            below = Some(*id);
        }
        let top = [north.clone(), north.clone()];
        if bottom != top {
            let face = unions.add();
            let chain = if let Some(id) = below {
                edge_faces[id][0].get_or_insert(face);
                edges[id].1[0].clone()
            } else {
                chain_at(&sample)?
            };
            strips.push(Strip {
                id: face,
                lower: bottom,
                upper: top,
                chain,
            });
        }
        for a in &previous {
            for b in &strips {
                if a.chain == b.chain && a.lower[1] < b.upper[0] && b.lower[0] < a.upper[1] {
                    unions.connect(a.id, b.id);
                }
            }
        }
        for (id, (points, _)) in edges
            .iter()
            .enumerate()
            .filter(|(_, (points, _))| points[0][0] == points[1][0])
        {
            let y = midpoint(&points[0], &points[1])[1].clone();
            let find = |strips: &[Strip], side| {
                strips
                    .iter()
                    .find(|strip| strip.lower[side] < y && y < strip.upper[side])
                    .map(|strip| strip.id)
            };
            if points[0][0] == *low_x {
                edge_faces[id][1] = find(&strips, 0);
            }
            if points[0][0] == *high_x {
                edge_faces[id][0] = find(&strips, 1);
            }
        }
        let interval = [low_x.clone(), high_x.clone()];
        let first = &strips[0];
        let last = &strips[strips.len() - 1];
        seams.push(Seam {
            axis: 1,
            coordinate: bounds[1],
            interval: interval.clone(),
            positive: true,
            face: first.id,
        });
        seams.push(Seam {
            axis: 1,
            coordinate: bounds[3],
            interval,
            positive: false,
            face: last.id,
        });
        if *low_x == west {
            anchor = Some(first.id);
            extend_vertical(&mut seams, &strips, bounds[0], true);
        }
        if *high_x == east {
            extend_vertical(&mut seams, &strips, bounds[2], false);
        }
        edge_ghosts.extend(previous.drain(..).map(|strip| (strip.id, strip.chain)));
        previous = strips;
    }
    edge_ghosts.extend(previous.into_iter().map(|strip| (strip.id, strip.chain)));
    let mut roots = BTreeMap::new();
    let mut chains = Vec::new();
    for (local, chain) in edge_ghosts {
        let root = unions.root(local);
        roots.entry(root).or_insert_with(|| {
            let id = chains.len();
            chains.push(chain);
            id
        });
    }
    let mut remap = |id| roots[&unions.root(id)];
    let anchor = remap(anchor.expect("a nonempty atom cell has a westmost strip"));
    for seam in &mut seams {
        seam.face = remap(seam.face);
    }
    let east = seams
        .iter()
        .filter(|seam| seam.axis == 0 && seam.coordinate == bounds[2] && !seam.positive)
        .map(|seam| (seam.interval[1].clone(), seam.face))
        .collect();
    let edges = edges
        .into_iter()
        .zip(edge_faces)
        .map(|((points, [left_chain, right_chain]), [left, right])| {
            let mut side = |face, chain| {
                if let Some(face) = face {
                    remap(face)
                } else {
                    let id = chains.len();
                    chains.push(chain);
                    for axis in 0..2 {
                        if points[0][axis] != points[1][axis] {
                            continue;
                        }
                        let other = 1 - axis;
                        for (coordinate, positive) in
                            [(bounds[axis], true), (bounds[axis + 2], false)]
                        {
                            if points[0][axis] == integer(coordinate) {
                                seams.push(Seam {
                                    axis,
                                    coordinate,
                                    interval: [points[0][other].clone(), points[1][other].clone()],
                                    positive,
                                    face: id,
                                });
                            }
                        }
                    }
                    id
                }
            };
            let left = side(left, left_chain);
            let right = side(right, right_chain);
            (points, [left, right])
        })
        .collect();
    Ok(Faces {
        chains,
        anchor,
        east,
        edges,
        seams,
    })
}

fn extend_vertical(seams: &mut Vec<Seam>, strips: &[Strip], coordinate: i32, positive: bool) {
    let side = usize::from(!positive);
    seams.extend(strips.iter().filter_map(|strip| {
        let lower = &strip.lower[side];
        let upper = &strip.upper[side];
        (lower < upper).then(|| Seam {
            axis: 0,
            coordinate,
            interval: [lower.clone(), upper.clone()],
            positive,
            face: strip.id,
        })
    }));
}

fn average(a: &Scalar, b: &Scalar) -> Scalar {
    (a + b) / num_bigint::BigInt::from(2)
}

fn at_x([a, b]: &[Point; 2], x: &Scalar) -> Scalar {
    &a[1] + (x - &a[0]) * (&b[1] - &a[1]) / (&b[0] - &a[0])
}
