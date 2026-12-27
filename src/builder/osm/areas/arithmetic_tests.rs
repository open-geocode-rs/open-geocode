use std::{cmp::Ordering, collections::BTreeMap};

use num_bigint::BigInt;
use num_rational::BigRational;
use num_traits::{One, ToPrimitive};

use crate::util::random::SplitMix64;

use super::{
    geometry::{Point, Segment, corner, integer},
    reference,
};

fn wide(random: &mut SplitMix64) -> i128 {
    let value = ((u128::from(random.next()) << 64) | u128::from(random.next())) as i128;
    match random.below(12) {
        0 => 0,
        1 => i128::MIN,
        2 => i128::MAX,
        3 => -i128::MAX,
        _ => value >> random.below(127),
    }
}

fn fraction(random: &mut SplitMix64) -> BigRational {
    let [numerator, denominator] = [wide(random), wide(random)];
    BigRational::new(numerator.into(), denominator.max(1).into())
}

fn vertex(random: &mut SplitMix64) -> [i32; 2] {
    let reach = [8, 90_000, 1_800_000_000][random.below(3)];
    std::array::from_fn(|_| (random.below(2 * reach + 1) as i64 - reach as i64) as i32)
}

#[test]
fn orientation_agrees_with_the_reduced_determinant() {
    let mut random = SplitMix64(0x0c1e);
    let mut seen = BTreeMap::<Ordering, usize>::new();
    let nudge = BigRational::new(BigInt::one(), BigInt::one() << 256);
    for round in 0..2_000 {
        let from = vertex(&mut random);
        let line = Segment(
            from,
            if round % 50 == 0 {
                from
            } else {
                vertex(&mut random)
            },
        );
        let other = Segment(vertex(&mut random), vertex(&mut random));
        let along = fraction(&mut random);
        let mut point: Point = match random.below(5) {
            0 => line.point(&along),
            1 => other.point(&along),
            2 => line.point(&(integer(random.below(1 << 20) as i32) / integer(1 << 20))),
            3 => corner([other.0[0], other.0[1], other.1[0], other.1[1]]),
            _ => other.0.map(integer),
        };
        if random.below(4) == 0 {
            let axis = random.below(2);
            point[axis] = &point[axis] + &nudge;
        }
        let expected = reference::orientation(line, &point);
        assert_eq!(line.orientation(&point), expected, "{line:?} {point:?}");
        *seen.entry(expected).or_default() += 1;
        let approx = [0, 1].map(|axis| point[axis].to_f64().expect("finite sample"));
        if approx.iter().all(|value| value.abs() < 2e9) {
            assert_eq!(
                line.orientation_near(&point, approx),
                expected,
                "{line:?} {point:?}"
            );
        }
    }
    assert!(seen.len() == 3 && seen.values().all(|&count| count > 100));
}
