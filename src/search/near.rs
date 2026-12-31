use std::{collections::HashMap, sync::Arc};

use rayon::prelude::*;
use tantivy::{
    DocId, Searcher,
    columnar::Column,
    index::SegmentId,
    query::{EnableScoring, Query, Weight},
};

use super::{
    Request, TOWN_RADIUS_M, TextSearchHit, bounds_around,
    documents::Documents,
    quantized_bounds,
    rank_window::{document_records, segment_columns},
    top,
};
use crate::{error::Result, geo::haversine_m, pack::spatial_index::Closest};

const BLOCK_DOCS: u32 = 1_024;

#[derive(Debug, Default)]
pub(super) struct Blocks {
    extents: HashMap<SegmentId, Vec<Option<[i64; 4]>>>,
}

impl Blocks {
    pub(super) fn add(&mut self, segment: SegmentId, max_doc: DocId, extent: [&Column<i64>; 4]) {
        let [min_lon, min_lat, max_lon, max_lat] = extent;
        let extents = (0..max_doc.div_ceil(BLOCK_DOCS))
            .into_par_iter()
            .map(|block| {
                let start = block * BLOCK_DOCS;
                let end = (start + BLOCK_DOCS).min(max_doc);
                let mut held: Option<[i64; 4]> = None;
                for doc in start..end {
                    let (Some(low_lon), Some(low_lat), Some(high_lon), Some(high_lat)) = (
                        min_lon.first(doc),
                        min_lat.first(doc),
                        max_lon.first(doc),
                        max_lat.first(doc),
                    ) else {
                        continue;
                    };
                    held = Some(match held {
                        Some([a, b, c, d]) => [
                            a.min(low_lon),
                            b.min(low_lat),
                            c.max(high_lon),
                            d.max(high_lat),
                        ],
                        None => [low_lon, low_lat, high_lon, high_lat],
                    });
                }
                held
            })
            .collect();
        self.extents.insert(segment, extents);
    }

    pub(super) fn overlapping(&self, bounds: [i64; 4]) -> Ranges {
        self.overlapping_any(&[bounds])
    }

    pub(super) fn overlapping_any(&self, boxes: &[[i64; 4]]) -> Ranges {
        let ranges = self
            .extents
            .iter()
            .map(|(segment, extents)| {
                let mut runs: Vec<(DocId, DocId)> = Vec::new();
                for (block, extent) in extents.iter().enumerate() {
                    let Some([min_lon, min_lat, max_lon, max_lat]) = *extent else {
                        continue;
                    };
                    if !boxes.iter().any(|&[low_lon, low_lat, high_lon, high_lat]| {
                        min_lon <= high_lon
                            && max_lon >= low_lon
                            && min_lat <= high_lat
                            && max_lat >= low_lat
                    }) {
                        continue;
                    }
                    let start = block as DocId * BLOCK_DOCS;
                    let end = start + BLOCK_DOCS;
                    match runs.last_mut() {
                        Some((_, held)) if *held == start => *held = end,
                        _ => runs.push((start, end)),
                    }
                }
                (*segment, runs)
            })
            .collect();
        Ranges(Arc::new(ranges))
    }
}

#[derive(Clone, Debug)]
pub(super) struct Ranges(Arc<HashMap<SegmentId, Vec<(DocId, DocId)>>>);

impl Ranges {
    pub(super) fn runs(&self, segment: &SegmentId) -> &[(DocId, DocId)] {
        self.0.get(segment).map_or(&[], Vec::as_slice)
    }
}

impl Documents<'_> {
    pub(super) fn nearest_hits(
        &self,
        query: &dyn Query,
        (focus, radius_m): ([f64; 2], f64),
        limit: usize,
        request: &Request,
        accept: &mut impl FnMut(&TextSearchHit) -> Result<bool>,
    ) -> Result<Vec<TextSearchHit>> {
        let searcher = self.queries.reader.searcher();
        let weight = query.weight(EnableScoring::disabled_from_searcher(&searcher))?;
        if radius_m > TOWN_RADIUS_M {
            let town = (focus, TOWN_RADIUS_M);
            let hits = self.nearest_within(&searcher, &*weight, town, limit, request, accept)?;
            if hits.len() >= limit {
                return Ok(hits);
            }
        }
        self.nearest_within(
            &searcher,
            &*weight,
            (focus, radius_m),
            limit,
            request,
            accept,
        )
    }

    fn nearest_within(
        &self,
        searcher: &Searcher,
        weight: &dyn Weight,
        (focus, radius_m): ([f64; 2], f64),
        limit: usize,
        request: &Request,
        accept: &mut impl FnMut(&TextSearchHit) -> Result<bool>,
    ) -> Result<Vec<TextSearchHit>> {
        let bounds = quantized_bounds(bounds_around(focus, radius_m));
        let around = self.queries.blocks.overlapping(bounds);
        let mut within = Vec::new();
        top::walk(searcher, weight, Some(&around), request, |doc, _| {
            let columns = segment_columns(self.columns, searcher, doc.segment_ord)?;
            let least = columns.extent.distance_m(doc.doc_id, focus);
            within.extend(
                least
                    .filter(|&least| least <= radius_m)
                    .map(|least| (least, doc)),
            );
            Ok(())
        })?;
        within.sort_unstable_by(|(left, _), (right, _)| left.total_cmp(right));

        let mut closest = Closest::new(limit);
        let mut hits = Vec::new();
        for (least, doc) in within {
            if closest.settled(least) {
                break;
            }
            crate::stop::check()?;
            let (record_id, _) = document_records(self.columns, searcher, doc)?;
            let hit = TextSearchHit::of_record(record_id, self.pack.record_summary(record_id)?);
            let away = hit
                .record
                .point
                .map(|point| haversine_m(focus[0], focus[1], point.lon, point.lat))
                .filter(|&away| away <= radius_m);
            if let Some(away) = away
                && accept(&hit)?
            {
                closest.add(away);
                hits.push((away, hit));
            }
        }
        hits.sort_by(|(left, _), (right, _)| left.total_cmp(right));
        hits.truncate(limit);
        Ok(hits.into_iter().map(|(_, hit)| hit).collect())
    }
}
