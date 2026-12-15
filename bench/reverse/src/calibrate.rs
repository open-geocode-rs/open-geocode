use std::cmp::Ordering;

use serde::{Deserialize, Serialize};

pub(crate) const PRECISION_TARGET: f64 = 0.95;
pub(crate) const WILSON_Z: f64 = 1.959_963_984_540_054;
pub(crate) const FOLDS: u32 = 5;
pub(crate) const FOLD_CELL_DEG: f64 = 0.25;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Doubt(Option<f64>);

impl Doubt {
    pub(crate) const UNKNOWN: Doubt = Doubt(None);

    pub(crate) fn known(value: f64) -> Option<Doubt> {
        let value = if value == 0.0 { 0.0 } else { value };
        value.is_finite().then_some(Doubt(Some(value)))
    }

    pub(crate) fn value(self) -> Option<f64> {
        self.0
    }
}

impl Eq for Doubt {}

impl PartialOrd for Doubt {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Doubt {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self.0, other.0) {
            (Some(a), Some(b)) => a.total_cmp(&b),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "keep", rename_all = "snake_case")]
pub(crate) enum Keep {
    Nothing,
    UpTo { doubt: f64 },
    Everything,
}

impl Keep {
    fn of(last_kept: Option<Doubt>) -> Keep {
        match last_kept {
            None => Keep::Nothing,
            Some(Doubt(Some(doubt))) => Keep::UpTo { doubt },
            Some(Doubt(None)) => Keep::Everything,
        }
    }

    pub(crate) fn keeps(self, doubt: Doubt) -> bool {
        match self {
            Keep::Nothing => false,
            Keep::UpTo { doubt: limit } => Doubt::known(limit).is_some_and(|limit| doubt <= limit),
            Keep::Everything => true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Judged {
    pub fold: u32,
    pub doubt: Doubt,
    pub right: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Block {
    right: usize,
    given: usize,
    last: Doubt,
}

impl Block {
    fn share(self) -> f64 {
        self.right as f64 / self.given as f64
    }
}

fn tied(judged: &[&Judged]) -> Vec<Block> {
    let mut sorted: Vec<&&Judged> = judged.iter().collect();
    sorted.sort_by_key(|j| j.doubt);
    let mut ties: Vec<Block> = Vec::new();
    for j in sorted {
        let right = usize::from(j.right);
        match ties.last_mut() {
            Some(last) if last.last == j.doubt => {
                last.right += right;
                last.given += 1;
            }
            _ => ties.push(Block {
                right,
                given: 1,
                last: j.doubt,
            }),
        }
    }
    ties
}

fn monotone_blocks(judged: &[&Judged]) -> Vec<Block> {
    let mut blocks: Vec<Block> = Vec::new();
    for tie in tied(judged) {
        blocks.push(tie);
        while let [.., before, after] = blocks.as_slice()
            && after.share() >= before.share()
        {
            let merged = Block {
                right: before.right + after.right,
                given: before.given + after.given,
                last: after.last,
            };
            blocks.truncate(blocks.len() - 2);
            blocks.push(merged);
        }
    }
    blocks
}

pub(crate) fn fit(judged: &[&Judged], target: f64) -> Keep {
    Keep::of(
        monotone_blocks(judged)
            .iter()
            .take_while(|b| b.share() >= target)
            .last()
            .map(|b| b.last),
    )
}

pub(crate) fn wilson_lower(right: usize, given: usize) -> Option<f64> {
    if given == 0 {
        return None;
    }
    let n = given as f64;
    let p = right as f64 / n;
    let z2 = WILSON_Z * WILSON_Z;
    let centre = p + z2 / (2.0 * n);
    let spread = WILSON_Z * (p * (1.0 - p) / n + z2 / (4.0 * n * n)).sqrt();
    Some(((centre - spread) / (1.0 + z2 / n)).max(0.0))
}

pub(crate) fn fold_of(lon: f64, lat: f64) -> u32 {
    let column = (lon / FOLD_CELL_DEG).floor() as i64;
    let row = (lat / FOLD_CELL_DEG).floor() as i64;
    let cell = ((column as u64) << 32) ^ (row as u64 & 0xffff_ffff);
    (splitmix64(cell) % u64::from(FOLDS)) as u32
}

fn splitmix64(seed: u64) -> u64 {
    let mut z = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct FoldCheck {
    pub fold: u32,
    pub cutoff: Keep,
    pub held_out: usize,
    pub kept: usize,
    pub right: usize,
    pub lower: Option<f64>,
    pub passes: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Calibration {
    pub cutoff: Keep,
    pub folds: Vec<FoldCheck>,
}

pub(crate) fn calibrate(judged: &[Judged], target: f64) -> Calibration {
    let all: Vec<&Judged> = judged.iter().collect();
    let folds = (0..FOLDS)
        .filter_map(|fold| {
            let (held, train): (Vec<&Judged>, Vec<&Judged>) =
                judged.iter().partition(|j| j.fold == fold);
            if held.is_empty() {
                return None;
            }
            let cutoff = fit(&train, target);
            let kept: Vec<&&Judged> = held.iter().filter(|j| cutoff.keeps(j.doubt)).collect();
            let right = kept.iter().filter(|j| j.right).count();
            let lower = wilson_lower(right, kept.len());
            Some(FoldCheck {
                fold,
                cutoff,
                held_out: held.len(),
                kept: kept.len(),
                right,
                lower,
                passes: lower.is_some_and(|l| l >= target),
            })
        })
        .collect();
    Calibration {
        cutoff: fit(&all, target),
        folds,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn judged(fold: u32, doubt: Option<f64>, right: bool) -> Judged {
        Judged {
            fold,
            doubt: doubt.map_or(Doubt::UNKNOWN, |d| Doubt::known(d).unwrap()),
            right,
        }
    }

    fn refs(v: &[Judged]) -> Vec<&Judged> {
        v.iter().collect()
    }

    #[test]
    fn wilson_lower_bound_matches_the_closed_form() {
        assert_eq!(wilson_lower(0, 0), None);
        assert!((wilson_lower(95, 100).unwrap() - 0.888_249_5).abs() < 1e-6);
        assert!((wilson_lower(10, 10).unwrap() - 0.722_467_2).abs() < 1e-6);
        assert!((wilson_lower(0, 10).unwrap()).abs() < 1e-12);
    }

    #[test]
    fn the_fit_keeps_answers_up_to_the_last_doubt_whose_pooled_share_reaches_the_target() {
        let mut v = Vec::new();
        for i in 0..30 {
            v.push(judged(0, Some(f64::from(i)), i != 10 && i < 20));
        }
        assert_eq!(fit(&refs(&v), 0.9), Keep::UpTo { doubt: 19.0 });
        assert_eq!(fit(&refs(&v), 0.95), Keep::UpTo { doubt: 9.0 });
    }

    #[test]
    fn a_wrong_answer_at_low_doubt_pools_with_the_right_ones_after_it() {
        let v = [
            judged(0, Some(1.0), false),
            judged(0, Some(2.0), true),
            judged(0, Some(3.0), true),
            judged(0, Some(4.0), false),
        ];
        assert_eq!(fit(&refs(&v), 0.6), Keep::UpTo { doubt: 3.0 });
        assert_eq!(fit(&refs(&v), 0.7), Keep::Nothing);
    }

    #[test]
    fn answers_with_one_doubt_are_kept_or_dropped_together() {
        let v = [
            judged(0, Some(1.0), true),
            judged(0, Some(2.0), true),
            judged(0, Some(2.0), false),
        ];
        assert_eq!(fit(&refs(&v), 0.9), Keep::UpTo { doubt: 1.0 });
    }

    #[test]
    fn an_answer_without_a_doubt_is_trusted_least() {
        let v = [judged(0, None, true), judged(0, Some(9.0), false)];
        assert_eq!(fit(&refs(&v), 0.5), Keep::Everything);
        let v = [judged(0, None, false), judged(0, Some(9.0), true)];
        assert_eq!(fit(&refs(&v), 0.9), Keep::UpTo { doubt: 9.0 });
        assert!(!Keep::UpTo { doubt: 9.0 }.keeps(Doubt::UNKNOWN));
        assert!(Keep::Everything.keeps(Doubt::UNKNOWN));
        assert!(!Keep::Nothing.keeps(Doubt::known(0.0).unwrap()));
    }

    #[test]
    fn non_finite_doubts_are_refused() {
        assert_eq!(Doubt::known(f64::NAN), None);
        assert_eq!(Doubt::known(f64::INFINITY), None);
    }

    #[test]
    fn signed_zero_doubts_have_the_same_order_and_cutoff() {
        let negative = Doubt::known(-0.0).unwrap();
        let positive = Doubt::known(0.0).unwrap();
        assert_eq!(negative, positive);
        assert_eq!(negative.cmp(&positive), Ordering::Equal);
        assert_eq!(negative.value().unwrap().to_bits(), 0);
        assert!(Keep::UpTo { doubt: -0.0 }.keeps(positive));
    }

    #[test]
    fn each_fold_is_checked_with_a_cutoff_fit_without_it() {
        let mut v = Vec::new();
        for i in 0..40 {
            v.push(judged(0, Some(f64::from(i)), true));
            v.push(judged(1, Some(f64::from(i)), i < 30));
        }
        let c = calibrate(&v, 0.85);
        assert_eq!(c.folds.len(), 2);
        let held0 = &c.folds[0];
        assert_eq!(held0.fold, 0);
        assert_eq!(held0.cutoff, Keep::UpTo { doubt: 29.0 });
        assert_eq!((held0.held_out, held0.kept, held0.right), (40, 30, 30));
        assert!(held0.passes);
        let held1 = &c.folds[1];
        assert_eq!(held1.cutoff, Keep::UpTo { doubt: 39.0 });
        assert_eq!((held1.held_out, held1.kept, held1.right), (40, 40, 30));
        assert_eq!(held1.lower, wilson_lower(30, 40));
        assert!(wilson_lower(30, 30).unwrap() >= 0.85);
        assert!(!held1.passes);
        assert_eq!(c.cutoff, Keep::UpTo { doubt: 29.0 });
    }

    #[test]
    fn a_fold_is_a_cell_of_the_map_and_every_point_of_a_cell_shares_it() {
        assert_eq!(fold_of(4.89, 52.37), fold_of(4.76, 52.26));
        let folds: std::collections::BTreeSet<u32> = (0..40)
            .map(|i| fold_of(3.0 + f64::from(i) * FOLD_CELL_DEG, 51.0))
            .collect();
        assert_eq!(folds, (0..FOLDS).collect());
        assert_eq!(fold_of(-0.1, -0.1), fold_of(-0.2, -0.2));
        assert_ne!(fold_of(-0.1, 0.1), fold_of(0.1, 0.1));
    }
}
