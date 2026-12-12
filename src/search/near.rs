use std::{collections::HashMap, sync::Arc};

use rayon::prelude::*;
use tantivy::{DocId, columnar::Column, index::SegmentId};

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
