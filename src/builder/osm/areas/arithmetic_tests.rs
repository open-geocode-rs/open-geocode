use std::{cmp::Ordering, collections::BTreeMap, path::Path};

use num_bigint::BigInt;
use num_rational::BigRational;
use num_traits::{One, ToPrimitive};

use crate::{record::ObjectType, test_support::TempDir, util::random::SplitMix64};

use super::{
    super::boundary::AssetOutline,
    fs,
    geometry::{Point, Segment, corner, integer},
    reference,
    scalar::Scalar,
    tests::{assembled, write_outlines},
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

fn fits(value: &BigRational) -> bool {
    value.numer().to_i128().is_some_and(|n| n != i128::MIN) && value.denom().to_i128().is_some()
}

#[test]
fn scalars_agree_with_big_fractions_past_128_bits() {
    let mut random = SplitMix64(0x5ca1a);
    let mut widened = 0;
    let mut narrowed = 0;
    for round in 0..2_000 {
        let a = fraction(&mut random);
        let b = match random.below(4) {
            0 => a.clone(),
            1 => &a * fraction(&mut random) * fraction(&mut random),
            _ => fraction(&mut random),
        };
        let [x, y] = [&a, &b].map(|value| Scalar::from(value.clone()));
        let mut results = vec![
            (x.clone(), a.clone()),
            (y.clone(), b.clone()),
            (&x + &y, &a + &b),
            (&x - &y, &a - &b),
            (&x * &y, &a * &b),
            (x.ceil(), a.ceil()),
        ];
        if b != BigRational::from_integer(0.into()) {
            results.push((&x / &y, &a / &b));
        }
        for (actual, expected) in results {
            assert_eq!(actual.big(), expected, "round {round}: {a} and {b}");
            let word = matches!(actual, Scalar::Word(_));
            assert_eq!(word, fits(&expected), "round {round}: {a} and {b}");
            widened += usize::from(!word && matches!((&x, &y), (Scalar::Word(_), Scalar::Word(_))));
            narrowed +=
                usize::from(word && !matches!((&x, &y), (Scalar::Word(_), Scalar::Word(_))));
            assert_eq!(actual.to_i32(), expected.to_i32(), "{expected}");
            assert_eq!(actual.is_integer(), expected.is_integer(), "{expected}");
            let [near, exact] = [actual.to_f64(), expected.to_f64()].map(Option::unwrap_or_default);
            assert!((near - exact).abs() <= exact.abs() * 1e-15, "{expected}");
        }
        assert_eq!(x.cmp(&y), a.cmp(&b), "round {round}: {a} and {b}");
        assert_eq!(x == y, a == b, "round {round}: {a} and {b}");
    }
    assert!(widened > 100 && narrowed > 100);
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
        let along = Scalar::from(fraction(&mut random));
        let mut point: Point = match random.below(5) {
            0 => line.point(&along),
            1 => other.point(&along),
            2 => line.point(&(Scalar::from(random.below(1 << 20) as i128) / integer(1 << 20))),
            3 => corner([other.0[0], other.0[1], other.1[0], other.1[1]]),
            _ => other.0.map(integer),
        };
        if random.below(4) == 0 {
            let axis = random.below(2);
            point[axis] = &point[axis] + Scalar::from(nudge.clone());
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

const LEVELS: [&[(&str, &str)]; 3] = [
    &[
        ("name", "Region"),
        ("boundary", "administrative"),
        ("admin_level", "4"),
    ],
    &[
        ("name", "County"),
        ("boundary", "administrative"),
        ("admin_level", "6"),
    ],
    &[
        ("name", "Town"),
        ("boundary", "administrative"),
        ("admin_level", "8"),
    ],
];

fn generated(
    random: &mut SplitMix64,
    count: i64,
    [west, south, east, north]: [f64; 4],
    steps: usize,
) -> Vec<AssetOutline> {
    let mut place = |[low, high]: [f64; 2]| {
        let snapped = random.below(steps + 1) as f64 / steps as f64;
        let shift = if random.chance(0.3) {
            random.below(100) as f64 * 1e-7
        } else {
            0.0
        };
        snapped.mul_add(high - low, low) + shift
    };
    (0..count)
        .map(|id| {
            let mut corner = || (place([west, east]), place([south, north]));
            let (a, b, c) = (corner(), corner(), corner());
            let ring = if id % 2 == 0 {
                vec![a, b, c]
            } else {
                vec![a, (b.0, a.1), b, (a.0, b.1)]
            };
            assembled(
                ObjectType::Way,
                id + 1,
                LEVELS[id as usize % 3],
                &[&ring],
                &[],
            )
        })
        .collect()
}

fn files(output: &Path) -> BTreeMap<String, Vec<u8>> {
    fs::read_dir(output)
        .expect("asset directory")
        .map(|entry| entry.expect("asset entry"))
        .filter(|entry| entry.path().is_file())
        .map(|entry| {
            let name = entry.file_name().into_string().expect("asset name");
            (name, fs::read(entry.path()).expect("asset file"))
        })
        .collect()
}

#[test]
fn generated_overlays_match_the_reference_byte_for_byte() {
    let temp = TempDir::new("atoms-reference");
    for (case, bounds, steps) in [
        (0, [9.99, 49.99, 10.02, 50.01], 4),
        (1, [9.99, 49.99, 10.02, 50.01], 40),
        (2, [-0.02, -0.01, 0.01, 0.02], 3),
        (3, [-179.0, 89.96, 179.0, 89.99], 50),
        (4, [-179.0, -89.99, 179.0, -89.96], 5),
    ] {
        let [current, original] =
            ["current", "original"].map(|name| temp.join(format!("{name}-{case}")));
        let outlines = || generated(&mut SplitMix64(case), 9, bounds, steps);
        write_outlines(&current, outlines(), 0);
        reference::run(|| write_outlines(&original, outlines(), 0));
        let [current, original] = [current, original].map(|path| files(&path));
        assert_eq!(current.len(), 4, "case {case}");
        assert!(current == original, "case {case}");
    }
}
