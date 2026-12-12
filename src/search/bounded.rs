use std::{collections::HashMap, fmt, sync::Arc};

use tantivy::{
    DocId, DocSet, Score, SegmentReader, TERMINATED, TantivyError,
    columnar::Column,
    index::SegmentId,
    query::{EmptyScorer, EnableScoring, Explanation, Query, Scorer, Weight},
    schema::Term,
};

use super::placement::{Area, Placer};
use super::{SegmentColumns, near::Ranges, top};
use crate::pack::{self, RowIndex, places};

type Columns = Arc<HashMap<SegmentId, SegmentColumns>>;

pub(super) struct Bounded {
    query: Box<dyn Query>,
    bounds: Arc<[[i64; 4]]>,
    columns: Columns,
    ranges: Ranges,
}

impl Clone for Bounded {
    fn clone(&self) -> Self {
        Self {
            query: self.query.box_clone(),
            bounds: Arc::clone(&self.bounds),
            columns: Arc::clone(&self.columns),
            ranges: self.ranges.clone(),
        }
    }
}

impl fmt::Debug for Bounded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Bounded")
            .field("query", &self.query)
            .field("bounds", &self.bounds)
            .finish_non_exhaustive()
    }
}

impl Bounded {
    pub(super) fn new(
        query: Box<dyn Query>,
        bounds: Vec<[i64; 4]>,
        columns: Columns,
        ranges: Ranges,
    ) -> Self {
        Self {
            query,
            bounds: bounds.into(),
            columns,
            ranges,
        }
    }
}

impl Query for Bounded {
    fn weight(&self, enable_scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(BoundedWeight {
            weight: self.query.weight(enable_scoring)?,
            bounds: Arc::clone(&self.bounds),
            columns: Arc::clone(&self.columns),
            ranges: self.ranges.clone(),
        }))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.query.query_terms(visitor);
    }
}

struct BoundedWeight {
    weight: Box<dyn Weight>,
    bounds: Arc<[[i64; 4]]>,
    columns: Columns,
    ranges: Ranges,
}

impl Weight for BoundedWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let runs = self.ranges.runs(&reader.segment_id());
        if runs.is_empty() {
            return Ok(Box::new(EmptyScorer));
        }
        let mut scorer = BoundedScorer {
            scorer: self.weight.scorer(reader, boost)?,
            extents: Extents::of(&self.columns, reader, Arc::clone(&self.bounds))?,
            runs: runs.to_vec(),
            at: 0,
            doc: TERMINATED,
        };
        scorer.settle();
        Ok(Box::new(scorer))
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let mut scorer = self.scorer(reader, 1.0)?;
        if scorer.seek(doc) != doc {
            return Err(TantivyError::InvalidArgument(format!(
                "Document #({doc}) does not match"
            )));
        }
        Ok(Explanation::new("Bounded", scorer.score()))
    }
}

struct Extents {
    columns: [Column<i64>; 4],
    bounds: Arc<[[i64; 4]]>,
}

impl Extents {
    fn of(
        columns: &Columns,
        reader: &SegmentReader,
        bounds: Arc<[[i64; 4]]>,
    ) -> tantivy::Result<Self> {
        let columns = columns.get(&reader.segment_id()).ok_or_else(|| {
            TantivyError::InternalError("text index segment has no fast fields".into())
        })?;
        Ok(Self {
            columns: [
                columns.extent.min_lon.clone(),
                columns.extent.min_lat.clone(),
                columns.extent.max_lon.clone(),
                columns.extent.max_lat.clone(),
            ],
            bounds,
        })
    }

    #[inline]
    fn overlaps(&self, doc: DocId) -> bool {
        let [min_lon, min_lat, max_lon, max_lat] = &self.columns;
        let (Some(min_lon), Some(min_lat), Some(max_lon), Some(max_lat)) = (
            min_lon.first(doc),
            min_lat.first(doc),
            max_lon.first(doc),
            max_lat.first(doc),
        ) else {
            return false;
        };
        self.bounds
            .iter()
            .any(|&[low_lon, low_lat, high_lon, high_lat]| {
                min_lon <= high_lon
                    && max_lon >= low_lon
                    && min_lat <= high_lat
                    && max_lat >= low_lat
            })
    }
}

struct BoundedScorer {
    scorer: Box<dyn Scorer>,
    extents: Extents,
    runs: Vec<(DocId, DocId)>,
    at: usize,
    doc: DocId,
}

impl BoundedScorer {
    fn settle(&mut self) -> DocId {
        let mut doc = self.scorer.doc();
        while doc != TERMINATED {
            while self.runs.get(self.at).is_some_and(|(_, end)| *end <= doc) {
                self.at += 1;
            }
            let Some(&(start, _)) = self.runs.get(self.at) else {
                doc = TERMINATED;
                break;
            };
            if doc < start {
                doc = self.scorer.seek(start);
            } else if self.extents.overlaps(doc) {
                break;
            } else if top::pass(1) {
                doc = self.scorer.advance();
            } else {
                doc = TERMINATED;
            }
        }
        self.doc = doc;
        doc
    }
}

impl DocSet for BoundedScorer {
    fn advance(&mut self) -> DocId {
        if self.doc == TERMINATED {
            return TERMINATED;
        }
        self.scorer.advance();
        self.settle()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if self.doc == TERMINATED || target <= self.doc {
            return self.doc;
        }
        self.scorer.seek(target);
        self.settle()
    }

    fn doc(&self) -> DocId {
        self.doc
    }

    fn size_hint(&self) -> u32 {
        self.scorer.size_hint()
    }
}

impl Scorer for BoundedScorer {
    fn score(&mut self) -> Score {
        self.scorer.score()
    }
}

#[derive(Clone)]
pub(super) struct Extent {
    bounds: [i64; 4],
    columns: Columns,
    ranges: Ranges,
}

impl fmt::Debug for Extent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Extent")
            .field("bounds", &self.bounds)
            .finish_non_exhaustive()
    }
}

impl Extent {
    pub(super) fn new(bounds: [i64; 4], columns: Columns, ranges: Ranges) -> Self {
        Self {
            bounds,
            columns,
            ranges,
        }
    }
}

impl Query for Extent {
    fn weight(&self, _: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(self.clone()))
    }
}

impl Weight for Extent {
    fn scorer(&self, reader: &SegmentReader, _: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let runs = self.ranges.runs(&reader.segment_id());
        if runs.is_empty() {
            return Ok(Box::new(EmptyScorer));
        }
        let mut scorer = ExtentScorer {
            extents: Extents::of(&self.columns, reader, Arc::from([self.bounds]))?,
            runs: runs
                .iter()
                .map(|&(start, end)| (start, end.min(reader.max_doc())))
                .filter(|(start, end)| start < end)
                .collect(),
            at: 0,
            doc: TERMINATED,
        };
        scorer.doc = scorer.find(0);
        Ok(Box::new(scorer))
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let mut scorer = self.scorer(reader, 1.0)?;
        if scorer.seek(doc) != doc {
            return Err(TantivyError::InvalidArgument(format!(
                "Document #({doc}) does not match"
            )));
        }
        Ok(Explanation::new("Extent", scorer.score()))
    }
}

struct ExtentScorer {
    extents: Extents,
    runs: Vec<(DocId, DocId)>,
    at: usize,
    doc: DocId,
}

impl ExtentScorer {
    fn find(&mut self, target: DocId) -> DocId {
        while let Some(&(start, end)) = self.runs.get(self.at) {
            for doc in target.max(start)..end {
                if self.extents.overlaps(doc) {
                    return doc;
                }
                if !top::pass(1) {
                    self.at = self.runs.len();
                    return TERMINATED;
                }
            }
            self.at += 1;
        }
        TERMINATED
    }
}

impl DocSet for ExtentScorer {
    fn advance(&mut self) -> DocId {
        if self.doc != TERMINATED {
            self.doc = self.find(self.doc + 1);
        }
        self.doc
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if self.doc < target {
            self.doc = self.find(target);
        }
        self.doc
    }

    fn doc(&self) -> DocId {
        self.doc
    }

    fn size_hint(&self) -> u32 {
        self.runs.iter().map(|(start, end)| end - start).sum()
    }
}

impl Scorer for ExtentScorer {
    fn score(&mut self) -> Score {
        1.0
    }
}

#[derive(Clone)]
pub(super) struct Scope {
    pack: Arc<pack::Reader>,
    table: Arc<places::Reader>,
    levels: Arc<[Vec<Area>]>,
    boxes: Arc<[Arc<[[i64; 4]]>]>,
}

impl fmt::Debug for Scope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Scope")
            .field("levels", &self.levels)
            .finish_non_exhaustive()
    }
}

impl Scope {
    pub(super) fn new(
        pack: Arc<pack::Reader>,
        table: Arc<places::Reader>,
        levels: Vec<Vec<Area>>,
    ) -> Self {
        let boxes = levels
            .iter()
            .filter_map(|level| {
                level
                    .iter()
                    .map(|area| {
                        let entry = table.by_row(area.id).ok()??;
                        let [west, south, east, north] = table.entry(entry).ok()?.bbox;
                        (!area.point && west < east && south < north)
                            .then(|| [west, south, east, north].map(i64::from))
                    })
                    .collect::<Option<Arc<[_]>>>()
            })
            .collect();
        Self {
            pack,
            table,
            levels: levels.into(),
            boxes,
        }
    }

    pub(super) fn is_open(&self) -> bool {
        self.levels.is_empty()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.levels.iter().enumerate().any(|(at, level)| {
            self.levels[at + 1..].iter().any(|other| {
                !level.iter().any(|area| {
                    other.iter().any(|with| {
                        area.id == with.id
                            || match (self.extent(area), self.extent(with)) {
                                (Ok(Some(area)), Ok(Some(with))) => area.intersects(&with),
                                _ => true,
                            }
                    })
                })
            })
        })
    }

    fn extent(&self, area: &Area) -> crate::error::Result<Option<places::Extent<'_>>> {
        self.table
            .by_row(area.id)?
            .map(|id| self.table.extent(id))
            .transpose()
    }

    pub(super) fn holds_tuple(&self, tuple: u32) -> bool {
        self.levels
            .iter()
            .all(|level| Placer::holds_tuple(&self.table, level, tuple).unwrap_or(true))
    }

    pub(super) fn holds_record(&self, record: RowIndex) -> bool {
        if self.is_open() {
            return true;
        }
        match self.pack.records().header(record) {
            Ok(header) => header
                .context
                .is_none_or(|context| self.holds_tuple(context.tuple_id)),
            Err(_) => true,
        }
    }

    pub(super) fn wrap(&self, query: Box<dyn Query>, columns: Columns) -> Box<dyn Query> {
        if self.is_open() {
            return query;
        }
        Box::new(InScope {
            query,
            scope: self.clone(),
            columns,
        })
    }
}

struct InScope {
    query: Box<dyn Query>,
    scope: Scope,
    columns: Columns,
}

impl Clone for InScope {
    fn clone(&self) -> Self {
        Self {
            query: self.query.box_clone(),
            scope: self.scope.clone(),
            columns: Arc::clone(&self.columns),
        }
    }
}

impl fmt::Debug for InScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InScope")
            .field("query", &self.query)
            .field("scope", &self.scope)
            .finish_non_exhaustive()
    }
}

impl Query for InScope {
    fn weight(&self, enable_scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(InScopeWeight {
            weight: self.query.weight(enable_scoring)?,
            scope: self.scope.clone(),
            columns: Arc::clone(&self.columns),
        }))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.query.query_terms(visitor);
    }
}

struct InScopeWeight {
    weight: Box<dyn Weight>,
    scope: Scope,
    columns: Columns,
}

impl Weight for InScopeWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let columns = self.columns.get(&reader.segment_id()).ok_or_else(|| {
            TantivyError::InternalError("text index segment has no fast fields".into())
        })?;
        let extents = self
            .scope
            .boxes
            .iter()
            .map(|boxes| Extents::of(&self.columns, reader, Arc::clone(boxes)))
            .collect::<tantivy::Result<Vec<_>>>()?;
        let mut scorer = InScopeScorer {
            scorer: self.weight.scorer(reader, boost)?,
            extents,
            records: columns.record_id.clone(),
            counts: columns.record_count.clone(),
            scope: self.scope.clone(),
            held: HashMap::new(),
            read: 0,
            doc: TERMINATED,
        };
        scorer.settle();
        Ok(Box::new(scorer))
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let mut scorer = self.scorer(reader, 1.0)?;
        if scorer.seek(doc) != doc {
            return Err(TantivyError::InvalidArgument(format!(
                "Document #({doc}) does not match"
            )));
        }
        Ok(Explanation::new("InScope", scorer.score()))
    }
}

struct InScopeScorer {
    scorer: Box<dyn Scorer>,
    extents: Vec<Extents>,
    records: Column<u64>,
    counts: Column<u64>,
    scope: Scope,
    held: HashMap<u32, bool>,
    read: u64,
    doc: DocId,
}

impl InScopeScorer {
    fn holds(&mut self, doc: DocId) -> bool {
        if !self.extents.iter().all(|extents| extents.overlaps(doc)) {
            return false;
        }
        let Some(first) = self.records.first(doc) else {
            return true;
        };
        let last = first + self.counts.first(doc).unwrap_or(1).max(1) - 1;
        self.holds_record(first) || (last != first && self.holds_record(last))
    }

    fn holds_record(&mut self, record: RowIndex) -> bool {
        self.read += 1;
        let tuple = match self.scope.pack.records().header(record) {
            Ok(header) => match header.context {
                Some(context) => context.tuple_id,
                None => return true,
            },
            Err(_) => return true,
        };
        if let Some(&held) = self.held.get(&tuple) {
            return held;
        }
        let held = self.scope.holds_tuple(tuple);
        self.held.insert(tuple, held);
        held
    }

    fn settle(&mut self) -> DocId {
        let mut doc = self.scorer.doc();
        while doc != TERMINATED {
            let held = self.holds(doc);
            let read = std::mem::take(&mut self.read);
            if held {
                top::pass(read);
                break;
            }
            doc = if top::pass(read + 1) {
                self.scorer.advance()
            } else {
                TERMINATED
            };
        }
        self.doc = doc;
        doc
    }
}

impl DocSet for InScopeScorer {
    fn advance(&mut self) -> DocId {
        if self.doc == TERMINATED {
            return TERMINATED;
        }
        self.scorer.advance();
        self.settle()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if self.doc == TERMINATED || target <= self.doc {
            return self.doc;
        }
        self.scorer.seek(target);
        self.settle()
    }

    fn doc(&self) -> DocId {
        self.doc
    }

    fn size_hint(&self) -> u32 {
        self.scorer.size_hint()
    }
}

impl Scorer for InScopeScorer {
    fn score(&mut self) -> Score {
        self.scorer.score()
    }
}
