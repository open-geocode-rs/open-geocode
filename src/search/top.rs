use std::{cell::Cell, cmp::Ordering};

use tantivy::{DocAddress, DocId, DocSet, Score, Searcher, TERMINATED, query::Weight};

use super::{
    Request,
    near::Ranges,
    rank_window::{RankKey, RankKeys, SegmentFocus, SegmentRankKeys},
};
use crate::error::Result;

const CHECK_EVERY: usize = 4_096;

thread_local! {
    static PASSED: Cell<u64> = const { Cell::new(0) };
    static ROOM: Cell<u64> = const { Cell::new(u64::MAX) };
    static READ_LIMIT: Cell<u64> = const { Cell::new(u64::MAX) };
}

pub(super) fn pass(documents: u64) -> bool {
    let passed = PASSED.get().saturating_add(documents);
    PASSED.set(passed);
    passed < ROOM.get() && crate::pack::record_store::reads() < READ_LIMIT.get()
}

pub(super) struct Top<K> {
    entries: Vec<(K, DocAddress)>,
    worst: Option<K>,
    window: usize,
}

impl<K: PartialOrd + Clone> Top<K> {
    pub(super) fn new(window: usize) -> Self {
        Self {
            entries: Vec::new(),
            worst: None,
            window,
        }
    }

    pub(super) fn admits(&self, key: &K) -> bool {
        self.window > 0
            && self
                .worst
                .as_ref()
                .is_none_or(|worst| key.partial_cmp(worst) == Some(Ordering::Greater))
    }

    pub(super) fn offer(&mut self, key: K, address: DocAddress) {
        if !self.admits(&key) {
            return;
        }
        self.entries.push((key, address));
        if self.entries.len() >= 2 * self.window {
            self.settle();
            self.worst = self.entries.last().map(|(key, _)| key.clone());
        }
    }

    pub(super) fn into_sorted(mut self) -> Vec<(K, DocAddress)> {
        self.settle();
        self.entries
    }

    fn settle(&mut self) {
        self.entries.sort_by(|(left, left_at), (right, right_at)| {
            right
                .partial_cmp(left)
                .unwrap_or(Ordering::Equal)
                .then_with(|| left_at.cmp(right_at))
        });
        self.entries.truncate(self.window);
    }
}

pub(super) struct Ranked<'a> {
    keys: &'a RankKeys<'a>,
    searcher: &'a Searcher,
    top: Top<RankKey>,
    bound: Option<RankKey>,
    segment: Option<(u32, SegmentRankKeys, Option<SegmentFocus>)>,
}

impl<'a> Ranked<'a> {
    pub(super) fn new(keys: &'a RankKeys<'a>, searcher: &'a Searcher, window: usize) -> Self {
        let ranking = keys.ranking;
        let plain = !(ranking.near_first || ranking.fame_first);
        Self {
            keys,
            searcher,
            top: Top::new(window),
            bound: plain.then(|| bound(0.0, !ranking.postcode.forms.is_empty())),
            segment: None,
        }
    }

    pub(super) fn offer(&mut self, address: DocAddress, score: Score) -> Result<()> {
        if let Some(bound) = &mut self.bound {
            bound.text_score = score;
            if !self.top.admits(bound) {
                return Ok(());
            }
        }
        if self
            .segment
            .as_ref()
            .is_none_or(|(ord, _, _)| *ord != address.segment_ord)
        {
            let mut keys = self
                .keys
                .segment(self.searcher.segment_reader(address.segment_ord))?;
            let focus = if self.keys.ranking.near_first {
                None
            } else {
                keys.focus.take()
            };
            self.segment = Some((address.segment_ord, keys, focus));
        }
        let Some((_, keys, focus)) = &mut self.segment else {
            return Ok(());
        };
        let mut key = keys.score(address.doc_id, score);
        if let Some(focus) = focus {
            key.nearness = u8::MAX;
            if !self.top.admits(&key) {
                return Ok(());
            }
            key.nearness = focus.nearness(address.doc_id);
        }
        self.top.offer(key, address);
        Ok(())
    }

    pub(super) fn into_sorted(self) -> Vec<(RankKey, DocAddress)> {
        self.top.into_sorted()
    }
}

pub(super) fn bound(text_score: Score, postcode: bool) -> RankKey {
    let mut bound = RankKey::text(text_score);
    bound.postcode_agreement = if postcode { u8::MAX } else { 0 };
    bound.name_words = 0;
    bound.prominence = u64::MAX;
    bound.place_rank = 0;
    bound.nearness = u8::MAX;
    bound.poi_prominence = u64::MAX;
    bound
}

pub(super) fn walk(
    searcher: &Searcher,
    weight: &dyn Weight,
    ranges: Option<&Ranges>,
    request: &Request,
    mut visit: impl FnMut(DocAddress, Score) -> Result<()>,
) -> Result<bool> {
    struct Restore(u64, u64, u64);
    impl Drop for Restore {
        fn drop(&mut self) {
            PASSED.set(self.0);
            ROOM.set(self.1);
            READ_LIMIT.set(self.2);
        }
    }
    let _restore = Restore(
        PASSED.replace(0),
        ROOM.replace(room(request)),
        READ_LIMIT.replace(request.read_limit()),
    );
    let charge = |documents: usize| {
        request.walk(documents);
        request.walk(usize::try_from(PASSED.replace(0)).unwrap_or(usize::MAX));
        ROOM.set(room(request));
    };
    let every = [(0, TERMINATED)];
    let mut outside = false;
    let mut seen = 0usize;
    let mut charged = 0usize;
    'segments: {
        for (ord, reader) in searcher.segment_readers().iter().enumerate() {
            let runs: &[(DocId, DocId)] = match ranges {
                Some(ranges) => ranges.runs(&reader.segment_id()),
                None => &every,
            };
            if runs.is_empty() {
                outside = true;
                continue;
            }
            let alive = reader.alive_bitset();
            let mut scorer = weight.scorer(reader, 1.0)?;
            let mut doc = scorer.doc();
            for &(start, end) in runs {
                if doc < start {
                    outside = true;
                    doc = scorer.seek(start);
                }
                while doc < end {
                    if seen.is_multiple_of(CHECK_EVERY) {
                        crate::stop::check()?;
                        charge(seen - charged);
                        charged = seen;
                        if request.spent() {
                            break 'segments;
                        }
                    }
                    seen += 1;
                    if alive.is_none_or(|alive| alive.is_alive(doc)) {
                        visit(DocAddress::new(ord as u32, doc), scorer.score())?;
                    }
                    doc = scorer.advance();
                }
            }
            if doc != TERMINATED {
                outside = true;
            }
        }
    }
    charge(seen - charged);
    Ok(outside)
}

fn room(request: &Request) -> u64 {
    u64::try_from(request.room()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shuffled(count: u32) -> Vec<(u32, DocAddress)> {
        let mut seed = 0x9e37_79b9u32;
        let mut entries = (0..count)
            .map(|at| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed % 37, DocAddress::new(at / 500, at % 500))
            })
            .collect::<Vec<_>>();
        for at in (1..entries.len()).rev() {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            entries.swap(at, seed as usize % (at + 1));
        }
        entries
    }

    #[test]
    fn keeps_what_a_full_sort_keeps() {
        let entries = shuffled(3_000);
        let mut arrived = entries.clone();
        arrived.sort_by_key(|(_, address)| *address);
        for window in [1, 2, 7, 64, 1_024, 5_000] {
            let mut top = Top::new(window);
            for (key, address) in &arrived {
                top.offer(*key, *address);
            }
            let mut expected = entries.clone();
            expected.sort_by(|(left, left_at), (right, right_at)| {
                right.cmp(left).then_with(|| left_at.cmp(right_at))
            });
            expected.truncate(window);
            assert_eq!(top.into_sorted(), expected, "window {window}");
        }
    }

    #[test]
    fn an_empty_window_keeps_nothing() {
        let mut top = Top::new(0);
        top.offer(1u32, DocAddress::new(0, 0));
        assert!(top.into_sorted().is_empty());
    }

    #[test]
    fn the_text_bound_is_never_below_a_plain_key() {
        let mut seed = 0x2545_f491u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for numbered in [false, true] {
            for postcode in [false, true] {
                for _ in 0..20_000 {
                    let text_score = (next() % 1_000) as Score / 7.0;
                    let mut key = RankKey::text(text_score);
                    key.name_words = next() as u8;
                    key.place_rank = next() as u8;
                    key.nearness = next() as u8;
                    match next() % 2 {
                        0 => key.prominence = next() >> (next() % 64),
                        _ => key.poi_prominence = next() >> (next() % 64),
                    }
                    if numbered && next() % 2 == 0 {
                        key.house_level = next() % 2 == 0;
                        key.stated = false;
                    }
                    if postcode {
                        key.postcode_agreement = next() as u8;
                    }
                    let bound = bound(text_score, postcode);
                    assert!(
                        bound.partial_cmp(&key).is_some_and(Ordering::is_ge),
                        "{bound:?} is below {key:?}"
                    );
                }
            }
        }
    }
}
