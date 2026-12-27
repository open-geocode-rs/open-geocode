use std::{cmp::Ordering, collections::BTreeMap};

use num_bigint::BigInt;
use num_rational::{BigRational, Ratio};
use num_traits::{CheckedMul, CheckedSub, One};
use rstar::{AABB, RTree, RTreeObject};

use super::scalar::Scalar;

pub(super) type Point = [Scalar; 2];
pub(super) type Bounds = [i32; 4];

pub(super) fn integer(value: i32) -> Scalar {
    i128::from(value).into()
}

fn ratio(numerator: i128, denominator: i128) -> Scalar {
    Scalar::from(numerator) / Scalar::from(denominator)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Segment(pub [i32; 2], pub [i32; 2]);

impl Segment {
    pub(super) fn delta(self) -> [i128; 2] {
        difference(self.1, self.0)
    }

    pub(super) fn point(self, t: &Scalar) -> Point {
        let delta = self.delta();
        std::array::from_fn(|axis| integer(self.0[axis]) + t * Scalar::from(delta[axis]))
    }

    pub(super) fn clip(self, bounds: Bounds) -> Option<[Scalar; 2]> {
        self.clip_closed(bounds).filter(|[start, end]| start < end)
    }

    pub(super) fn clip_closed(self, bounds: Bounds) -> Option<[Scalar; 2]> {
        if (0..2).any(|axis| {
            self.0[axis].max(self.1[axis]) < bounds[axis]
                || self.0[axis].min(self.1[axis]) > bounds[axis + 2]
        }) {
            return None;
        }
        if (0..2).all(|axis| {
            self.0[axis].min(self.1[axis]) >= bounds[axis]
                && self.0[axis].max(self.1[axis]) <= bounds[axis + 2]
        }) {
            return Some([integer(0), integer(1)]);
        }
        let mut start = integer(0);
        let mut end = integer(1);
        for (axis, delta) in self.delta().into_iter().enumerate() {
            let low = bounds[axis];
            let high = bounds[axis + 2];
            let origin = self.0[axis];
            if delta == 0 {
                if !(low..=high).contains(&origin) {
                    return None;
                }
                continue;
            }
            let a = ratio(i128::from(low) - i128::from(origin), delta);
            let b = ratio(i128::from(high) - i128::from(origin), delta);
            let (low, high) = if delta > 0 { (a, b) } else { (b, a) };
            start = start.max(low);
            end = end.min(high);
            if start > end {
                return None;
            }
        }
        Some([start, end])
    }

    pub(super) fn orientation(self, point: &Point) -> Ordering {
        #[cfg(test)]
        if super::reference::active() {
            return super::reference::orientation(self, point);
        }
        let [x, y] = point;
        if let (Scalar::Word(x), Scalar::Word(y)) = (x, y)
            && let Some(orientation) = self.turn([x, y])
        {
            return orientation;
        }
        let [x, y] = [x, y].map(Scalar::big);
        self.turn([&x, &y])
            .expect("big integers multiply without overflow")
    }

    fn turn<T: From<i128> + CheckedMul + CheckedSub + Ord>(
        self,
        [x, y]: [&Ratio<T>; 2],
    ) -> Option<Ordering> {
        let along = |delta: i128, value: &Ratio<T>, origin: i32, other: &Ratio<T>| {
            let origin = T::from(origin.into()).checked_mul(value.denom())?;
            T::from(delta)
                .checked_mul(&value.numer().checked_sub(&origin)?)?
                .checked_mul(other.denom())
        };
        let [dx, dy] = self.delta();
        Some(along(dx, y, self.0[1], x)?.cmp(&along(dy, x, self.0[0], y)?))
    }

    pub(super) fn orientation_near(self, point: &Point, [x, y]: [f64; 2]) -> Ordering {
        let dx = f64::from(self.1[0]) - f64::from(self.0[0]);
        let dy = f64::from(self.1[1]) - f64::from(self.0[1]);
        let left = dx * (y - f64::from(self.0[1]));
        let right = dy * (x - f64::from(self.0[0]));
        let error = 2.0 * (dx.abs() + dy.abs()) + 8.0 * f64::EPSILON * (left.abs() + right.abs());
        let difference = left - right;
        if difference.abs() > error {
            difference.total_cmp(&0.0)
        } else {
            self.orientation(point)
        }
    }
}

fn difference(to: [i32; 2], from: [i32; 2]) -> [i128; 2] {
    std::array::from_fn(|axis| i128::from(to[axis]) - i128::from(from[axis]))
}

fn cross([ax, ay]: [i128; 2], [bx, by]: [i128; 2]) -> i128 {
    ax * by - ay * bx
}

struct RingEdge {
    at: usize,
    segment: Segment,
}

impl RTreeObject for RingEdge {
    type Envelope = AABB<[f64; 2]>;

    fn envelope(&self) -> Self::Envelope {
        AABB::from_corners(self.segment.0.map(f64::from), self.segment.1.map(f64::from))
    }
}

pub(in super::super) fn ring_self_intersects(vertices: &[[i32; 2]]) -> bool {
    let edges = vertices
        .windows(2)
        .enumerate()
        .map(|(at, pair)| RingEdge {
            at,
            segment: Segment(pair[0], pair[1]),
        })
        .collect::<Vec<_>>();
    let count = edges.len();
    let intersects = |a: &RingEdge, b: &RingEdge| {
        if b.at <= a.at {
            return false;
        }
        let adjacent = b.at == a.at + 1 || (a.at == 0 && b.at + 1 == count);
        let a_delta = a.segment.delta();
        let b_delta = b.segment.delta();
        let a_first = cross(a_delta, difference(b.segment.0, a.segment.0));
        let a_second = cross(a_delta, difference(b.segment.1, a.segment.0));
        let b_first = cross(b_delta, difference(a.segment.0, b.segment.0));
        let b_second = cross(b_delta, difference(a.segment.1, b.segment.0));
        if a_first == 0 && a_second == 0 && b_first == 0 && b_second == 0 {
            let axis = usize::from(a_delta[0] == 0);
            let range = |edge: Segment| {
                let [start, end] = [edge.0[axis], edge.1[axis]];
                (start.min(end), start.max(end))
            };
            let (a_lo, a_hi) = range(a.segment);
            let (b_lo, b_hi) = range(b.segment);
            let (low, high) = (a_lo.max(b_lo), a_hi.min(b_hi));
            return low < high || (low == high && !adjacent);
        }
        !adjacent && a_first.signum() != a_second.signum() && b_first.signum() != b_second.signum()
    };
    if count <= 16 {
        return edges.iter().any(|a| edges.iter().any(|b| intersects(a, b)));
    }
    let tree = RTree::bulk_load(edges);
    tree.iter().any(|a| {
        tree.locate_in_envelope_intersecting(a.envelope())
            .any(|b| intersects(a, b))
    })
}

#[derive(Debug)]
pub(super) struct Piece {
    pub(super) line: Segment,
    pub(super) points: [Point; 2],
}

pub(super) fn node(segments: &[Segment], bounds: Bounds) -> Vec<Piece> {
    let mut lines = segments
        .iter()
        .filter_map(|&line| {
            let [lo, hi] = line.clip(bounds)?;
            Some((line, vec![lo, hi]))
        })
        .collect::<Vec<_>>();
    for index in 0..lines.len() {
        let (previous, remaining) = lines.split_at_mut(index);
        let (a, cuts_a) = &mut remaining[0];
        for (b, cuts_b) in previous {
            intersections(*a, *b, cuts_a, cuts_b);
        }
    }
    let mut unique = BTreeMap::new();
    for (line, mut cuts) in lines {
        cuts.sort_unstable();
        cuts.dedup();
        for pair in cuts.windows(2) {
            unique
                .entry([line.point(&pair[0]), line.point(&pair[1])])
                .or_insert(line);
        }
    }
    unique
        .into_iter()
        .map(|(points, line)| Piece { line, points })
        .collect()
}

fn intersections(a: Segment, b: Segment, cuts_a: &mut Vec<Scalar>, cuts_b: &mut Vec<Scalar>) {
    if (0..2).any(|axis| {
        a.0[axis].max(a.1[axis]) < b.0[axis].min(b.1[axis])
            || b.0[axis].max(b.1[axis]) < a.0[axis].min(a.1[axis])
    }) {
        return;
    }
    let delta_a = a.delta();
    let delta_b = b.delta();
    let between = difference(b.0, a.0);
    let det = cross(delta_a, delta_b);
    if det != 0 {
        let ta = cross(between, delta_b);
        let tb = cross(between, delta_a);
        let range = det.min(0)..=det.max(0);
        if !range.contains(&ta) || !range.contains(&tb) {
            return;
        }
        let at_a = ratio(ta, det);
        let at_b = ratio(tb, det);
        if in_cuts(&at_a, cuts_a) && in_cuts(&at_b, cuts_b) {
            cuts_a.push(at_a);
            cuts_b.push(at_b);
        }
    } else if cross(between, delta_a) == 0 {
        let axis = usize::from(delta_a[0] == 0);
        for (from, to, cuts) in [(a, b, cuts_a), (b, a, cuts_b)] {
            for vertex in [to.0, to.1] {
                let t = ratio(difference(vertex, from.0)[axis], from.delta()[axis]);
                if in_cuts(&t, cuts) {
                    cuts.push(t);
                }
            }
        }
    }
}

fn in_cuts(value: &Scalar, cuts: &[Scalar]) -> bool {
    (&cuts[0]..=&cuts[1]).contains(&value)
}

pub(super) fn average(a: &Scalar, b: &Scalar) -> Scalar {
    (a + b) / integer(2)
}

pub(super) fn midpoint(a: &Point, b: &Point) -> Point {
    std::array::from_fn(|axis| average(&a[axis], &b[axis]))
}

pub(super) fn corner(bounds: Bounds) -> Point {
    let small = Scalar::from(BigRational::new(BigInt::one(), BigInt::one() << 256));
    [
        integer(bounds[0]) + &small,
        integer(bounds[1]) + &small * &small,
    ]
}

pub(super) fn edge_sides(piece: &Piece) -> [Point; 2] {
    let center = midpoint(&piece.points[0], &piece.points[1]);
    let [dx, dy] = piece.line.delta();
    let step = BigInt::one() << 256u32;
    let offset = [-dy, dx].map(|d| Scalar::from(BigRational::new(d.into(), step.clone())));
    [
        std::array::from_fn(|axis| &center[axis] + &offset[axis]),
        std::array::from_fn(|axis| &center[axis] - &offset[axis]),
    ]
}
