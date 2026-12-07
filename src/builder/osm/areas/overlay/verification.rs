use std::collections::BTreeMap;

use rayon::prelude::*;
use rstar::{AABB, RTree};
use serde::Serialize;

use crate::search::structured::cell;

use super::{
    super::super::containment::{repaired_interior_point, sampled_edge},
    Area, AtomBlock, block_of, degrees, fixed, fixed_edges_between,
};

type Sample = ([i32; 2], usize);

#[derive(Default, Serialize)]
pub(in super::super) struct Report {
    pub(in super::super) global: Tally,
    pub(in super::super) by_area: Tally,
    pub(in super::super) near_boundary: Tally,
}

#[derive(Default, Serialize)]
pub(in super::super) struct Tally {
    pub(in super::super) checked: u64,
    pub(in super::super) mismatched: u64,
    pub(in super::super) examples_e7: Vec<[i32; 2]>,
}

pub(super) struct Verifier<'a> {
    index: &'a RTree<Area<'a>>,
    pending: BTreeMap<[u32; 2], Vec<Sample>>,
    tallies: [Tally; 3],
}

impl<'a> Verifier<'a> {
    pub(super) fn new(index: &'a RTree<Area<'a>>, count: u64) -> Self {
        let mut verifier = Self {
            index,
            pending: BTreeMap::new(),
            tallies: Default::default(),
        };
        if count == 0 {
            return verifier;
        }
        let mut seed = Sequence(0x6fb4_4abc_a993_d0a9);
        let mut sources = index.iter().collect::<Vec<_>>();
        sources.sort_unstable_by_key(|area| area.id);
        let per_group = if sources.is_empty() { 0 } else { count / 3 };
        for _ in 0..count - 2 * per_group {
            let lon = fixed(seed.uniform().mul_add(360.0, -180.0));
            let lat = fixed(seed.uniform().mul_add(2.0, -1.0).asin().to_degrees());
            verifier.push([lon, lat], 0);
        }
        for (position, area) in sources.iter().enumerate() {
            let shares = per_group / sources.len() as u64
                + u64::from((position as u64) < per_group % sources.len() as u64);
            if shares == 0 {
                continue;
            }
            let southwest = area.bounds.lower();
            let northeast = area.bounds.upper();
            let reference = area_reference(area.shape);
            for _ in 0..shares {
                let sampled = (0..8).find_map(|_| {
                    let point = std::array::from_fn(|axis| {
                        fixed(
                            seed.uniform()
                                .mul_add(northeast[axis] - southwest[axis], southwest[axis]),
                        )
                    });
                    contains(area.shape, point).then_some(point)
                });
                verifier.push(sampled.unwrap_or(reference), 1);
                let [a, b] = sampled_edge(area.shape, seed.next());
                let along = seed.uniform();
                let [lon, lat] = std::array::from_fn(|axis| {
                    along.mul_add(degrees(b[axis]) - degrees(a[axis]), degrees(a[axis]))
                });
                let angle = seed.uniform() * std::f64::consts::TAU;
                let arc = (seed.uniform() * 200.0) / crate::util::geo::EARTH_RADIUS_M;
                let [lat, lon] = [lat.to_radians(), lon.to_radians()];
                let y = (lat.sin() * arc.cos() + lat.cos() * arc.sin() * angle.cos())
                    .clamp(-1.0, 1.0)
                    .asin();
                let x = lon
                    + (angle.sin() * arc.sin() * lat.cos()).atan2(arc.cos() - lat.sin() * y.sin());
                let lon = (x.to_degrees() + 180.0).rem_euclid(360.0) - 180.0;
                verifier.push([fixed(lon), fixed(y.to_degrees())], 2);
            }
        }
        verifier
    }

    fn push(&mut self, point: [i32; 2], group: usize) {
        self.pending
            .entry(block_of(cell(point[0], point[1])))
            .or_default()
            .push((point, group));
    }

    pub(super) fn check(&mut self, block: &AtomBlock) {
        if let Some(samples) = self.pending.remove(&block.key) {
            self.observe(&samples, Some(block));
        }
    }

    fn observe(&mut self, samples: &[Sample], block: Option<&AtomBlock>) {
        let local = samples
            .par_iter()
            .fold(Tallies::default, |mut tally, &(point, group)| {
                let expected = oracle(self.index, point);
                let actual = block
                    .and_then(|block| block.containing_areas(point[0], point[1]))
                    .unwrap_or_default();
                let row = &mut tally.0[group];
                row.checked += 1;
                if !actual
                    .into_iter()
                    .map(super::BoundaryCandidate::atom_source)
                    .eq(expected)
                {
                    row.mismatched += 1;
                    if row.examples_e7.len() < 8 {
                        row.examples_e7.push(point);
                    }
                }
                tally
            })
            .reduce(Tallies::default, |mut left, right| {
                merge(&mut left.0, right.0);
                left
            });
        merge(&mut self.tallies, local.0);
    }

    pub(super) fn finish(mut self) -> Report {
        for (_, samples) in std::mem::take(&mut self.pending) {
            self.observe(&samples, None);
        }
        let [global, by_area, near_boundary] = self.tallies;
        Report {
            global,
            by_area,
            near_boundary,
        }
    }
}

#[derive(Default)]
struct Tallies([Tally; 3]);

fn merge(left: &mut [Tally; 3], right: [Tally; 3]) {
    for (left, right) in left.iter_mut().zip(right) {
        left.checked += right.checked;
        left.mismatched += right.mismatched;
        left.examples_e7.extend(
            right
                .examples_e7
                .into_iter()
                .take(8 - left.examples_e7.len()),
        );
    }
}

fn oracle(index: &RTree<Area<'_>>, point: [i32; 2]) -> Vec<(u8, i64)> {
    let bounds = AABB::from_point(point.map(degrees));
    let mut result = index
        .locate_in_envelope_intersecting(bounds)
        .filter(|area| contains(area.shape, point))
        .map(|area| area.source)
        .collect::<Vec<_>>();
    result.sort_unstable();
    result
}

pub(super) fn closed_chain(index: &RTree<Area<'_>>, point: [i32; 2]) -> Vec<u32> {
    let bounds = AABB::from_point(point.map(degrees));
    let mut result = index
        .locate_in_envelope_intersecting(bounds)
        .filter(|area| contains(area.shape, point))
        .map(|area| area.id)
        .collect::<Vec<_>>();
    result.sort_unstable();
    result
}

fn contains(shape: &[u8], [x, y]: [i32; 2]) -> bool {
    let lat = degrees(y);
    let mut inside = false;
    for (_, [[a, b], [c, d]]) in fixed_edges_between(shape, lat, lat) {
        let diff = |to, from| i128::from(to) - i128::from(from);
        let side = diff(c, a) * diff(y, b) - diff(d, b) * diff(x, a);
        if side == 0 && (a.min(c)..=a.max(c)).contains(&x) && (b.min(d)..=b.max(d)).contains(&y) {
            return true;
        }
        if (b > y) != (d > y) && (side > 0) == (d > b) {
            inside = !inside;
        }
    }
    inside
}

fn area_reference(shape: &[u8]) -> [i32; 2] {
    repaired_interior_point(shape)
        .map(|point| point.map(fixed))
        .filter(|&point| contains(shape, point))
        .unwrap_or_else(|| sampled_edge(shape, 0)[0])
}

struct Sequence(u64);

impl Sequence {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^ (value >> 31)
    }

    fn uniform(&mut self) -> f64 {
        (self.next() >> 32) as f64 / 4_294_967_296.0
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::{
        builder::osm::{areas::build_verified, containment::encode_rings},
        error::Error,
    };

    #[test]
    fn verification_rejects_larger_counts_before_reading_the_input() {
        let input = Path::new("missing.osm.pbf");
        let output = Path::new("unused");
        assert!(matches!(
            build_verified(input, output, None, 100_000_001),
            Err(Error::BadInput(message)) if message == "--verify-points must be at most 100000000"
        ));
        assert!(matches!(
            build_verified(input, output, Some("bad date"), 100_000_000),
            Err(Error::BadInput(message)) if message == "use YYYY-MM-DD for --date"
        ));
    }

    #[test]
    fn area_reference_stays_covered_at_integer_coordinates() {
        let mut narrow = Vec::new();
        encode_rings(&[[0, 0], [-2, -1], [2, 0], [0, 0]], &[4], &mut narrow);
        let old = repaired_interior_point(&narrow)
            .expect("interior point")
            .map(fixed);
        assert!(!contains(&narrow, old));
        let point = area_reference(&narrow);
        assert!(contains(&narrow, point));

        let mut wide = Vec::new();
        encode_rings(&[[0, 0], [8, 0], [8, 8], [0, 8], [0, 0]], &[5], &mut wide);
        let old = repaired_interior_point(&wide)
            .expect("interior point")
            .map(fixed);
        assert_eq!(area_reference(&wide), old);
    }
}
