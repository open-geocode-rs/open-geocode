use std::cmp::Ordering;

use num_bigint::BigInt;
use num_rational::BigRational;
use num_traits::Zero;

use super::geometry::{Point, Segment};

pub(super) fn orientation(line: Segment, point: &Point) -> Ordering {
    let [dx, dy] = line.delta().map(|d| BigRational::from_integer(d.into()));
    let [x, y] =
        [0, 1].map(|axis| &point[axis] - BigRational::from_integer(BigInt::from(line.0[axis])));
    (dx * y - dy * x).cmp(&BigRational::zero())
}
