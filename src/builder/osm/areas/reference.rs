use std::{cell::Cell, cmp::Ordering};

use num_bigint::BigInt;
use num_rational::BigRational;
use num_traits::{One, Zero};

use super::{
    geometry::{Piece, Point, Segment, midpoint},
    scalar::Scalar,
};

thread_local! {
    static ACTIVE: Cell<bool> = const { Cell::new(false) };
}

pub(super) fn active() -> bool {
    ACTIVE.get()
}

pub(super) fn run<T: Send>(work: impl FnOnce() -> T + Send) -> T {
    rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .expect("reference overlay thread")
        .install(|| {
            ACTIVE.set(true);
            assert!(matches!(Scalar::from(1), Scalar::Big(_)));
            work()
        })
}

pub(super) fn orientation(line: Segment, point: &Point) -> Ordering {
    let [dx, dy] = line.delta().map(|d| BigRational::from_integer(d.into()));
    let [x, y] = [0, 1]
        .map(|axis| point[axis].big() - BigRational::from_integer(BigInt::from(line.0[axis])));
    (dx * y - dy * x).cmp(&BigRational::zero())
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
