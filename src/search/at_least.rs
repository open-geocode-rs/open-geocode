use tantivy::{
    DocId, DocSet, Score, SegmentReader, TERMINATED, TantivyError,
    query::{EmptyScorer, EnableScoring, Explanation, Query, Scorer, Weight},
    schema::Term,
};

#[derive(Debug)]
pub(super) struct AtLeast {
    clauses: Vec<Box<dyn Query>>,
    required: usize,
}

impl Clone for AtLeast {
    fn clone(&self) -> Self {
        Self {
            clauses: self
                .clauses
                .iter()
                .map(|clause| clause.box_clone())
                .collect(),
            required: self.required,
        }
    }
}

impl AtLeast {
    pub(super) fn new(clauses: Vec<Box<dyn Query>>, required: usize) -> Self {
        Self { clauses, required }
    }
}

impl Query for AtLeast {
    fn weight(&self, enable_scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(AtLeastWeight {
            weights: self
                .clauses
                .iter()
                .map(|clause| clause.weight(enable_scoring))
                .collect::<tantivy::Result<_>>()?,
            required: self.required,
        }))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        for clause in &self.clauses {
            clause.query_terms(visitor);
        }
    }
}

struct AtLeastWeight {
    weights: Vec<Box<dyn Weight>>,
    required: usize,
}

impl Weight for AtLeastWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let scorers = self
            .weights
            .iter()
            .map(|weight| weight.scorer(reader, boost))
            .collect::<tantivy::Result<Vec<_>>>()?;
        if self.required == 0 || self.required > scorers.len() {
            return Ok(Box::new(EmptyScorer));
        }
        Ok(Box::new(AtLeastScorer::new(scorers, self.required)))
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let mut scorer = self.scorer(reader, 1.0)?;
        if scorer.seek(doc) != doc {
            return Err(TantivyError::InvalidArgument(format!(
                "Document #({doc}) does not match"
            )));
        }
        Ok(Explanation::new("AtLeast", scorer.score()))
    }
}

struct AtLeastScorer {
    scorers: Vec<Box<dyn Scorer>>,
    leads: Vec<usize>,
    follows: Vec<usize>,
    required: usize,
    doc: DocId,
}

impl AtLeastScorer {
    fn new(scorers: Vec<Box<dyn Scorer>>, required: usize) -> Self {
        let mut order = (0..scorers.len()).collect::<Vec<_>>();
        order.sort_by_key(|&at| scorers[at].size_hint());
        let follows = order.split_off(scorers.len() - required + 1);
        let mut scorer = Self {
            scorers,
            leads: order,
            follows,
            required,
            doc: TERMINATED,
        };
        let first = scorer.lowest_lead();
        scorer.doc = scorer.settle(first);
        scorer
    }

    fn lowest_lead(&self) -> DocId {
        self.leads
            .iter()
            .map(|&at| self.scorers[at].doc())
            .min()
            .unwrap_or(TERMINATED)
    }

    fn settle(&mut self, mut candidate: DocId) -> DocId {
        while candidate != TERMINATED {
            let mut matched = self
                .leads
                .iter()
                .filter(|&&at| self.scorers[at].doc() == candidate)
                .count();
            for &at in &self.follows {
                let scorer = &mut self.scorers[at];
                if scorer.doc() < candidate {
                    scorer.seek(candidate);
                }
                if scorer.doc() == candidate {
                    matched += 1;
                }
            }
            if matched >= self.required {
                return candidate;
            }
            for &at in &self.leads {
                let scorer = &mut self.scorers[at];
                if scorer.doc() == candidate {
                    scorer.advance();
                }
            }
            candidate = self.lowest_lead();
        }
        TERMINATED
    }
}

impl DocSet for AtLeastScorer {
    fn advance(&mut self) -> DocId {
        if self.doc == TERMINATED {
            return TERMINATED;
        }
        for &at in &self.leads {
            let scorer = &mut self.scorers[at];
            if scorer.doc() == self.doc {
                scorer.advance();
            }
        }
        let candidate = self.lowest_lead();
        self.doc = self.settle(candidate);
        self.doc
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if self.doc >= target {
            return self.doc;
        }
        for &at in &self.leads {
            let scorer = &mut self.scorers[at];
            if scorer.doc() < target {
                scorer.seek(target);
            }
        }
        let candidate = self.lowest_lead();
        self.doc = self.settle(candidate);
        self.doc
    }

    fn doc(&self) -> DocId {
        self.doc
    }

    fn size_hint(&self) -> u32 {
        self.scorers
            .iter()
            .map(tantivy::DocSet::size_hint)
            .max()
            .unwrap_or(0)
    }
}

impl Scorer for AtLeastScorer {
    fn score(&mut self) -> Score {
        let doc = self.doc;
        let mut sum = 0.0;
        for scorer in &mut self.scorers {
            if scorer.doc() == doc {
                sum += scorer.score();
            }
        }
        sum
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::union::tests::{index, scored, term};
    use tantivy::query::{BooleanQuery, DisjunctionMaxQuery, Occur};

    #[test]
    fn matches_what_a_boolean_query_with_required_matches_does() {
        let (searcher, text, other) = index();
        let words: [&[&str]; 5] = [
            &["a", "b", "c"],
            &["rare", "d", "e", "f"],
            &["a", "zz", "rare", "g", "b"],
            &["c", "d", "e", "f", "g", "a"],
            &["zz", "yy", "a"],
        ];
        for words in words {
            let clauses = || -> Vec<Box<dyn Query>> {
                words
                    .iter()
                    .map(|word| -> Box<dyn Query> {
                        Box::new(DisjunctionMaxQuery::new(vec![
                            term(text, word),
                            term(other, word),
                        ]))
                    })
                    .collect()
            };
            for required in 2..words.len() {
                let expected = BooleanQuery::with_minimum_required_clauses(
                    clauses()
                        .into_iter()
                        .map(|clause| (Occur::Should, clause))
                        .collect(),
                    required,
                );
                let expected = scored(&searcher, &expected);
                let ours = scored(&searcher, &AtLeast::new(clauses(), required));
                let docs = |hits: &[(tantivy::DocAddress, u32)]| {
                    hits.iter().map(|(doc, _)| *doc).collect::<Vec<_>>()
                };
                assert_eq!(docs(&ours), docs(&expected), "{words:?} {required}");
                for ((_, ours), (_, expected)) in ours.iter().zip(&expected) {
                    let (ours, expected) = (f32::from_bits(*ours), f32::from_bits(*expected));
                    assert!(
                        (ours - expected).abs() <= expected * 1e-6,
                        "{words:?} {required}"
                    );
                }
                let after = |query: Box<dyn Query>| {
                    BooleanQuery::new(vec![(Occur::Must, term(other, "c")), (Occur::Must, query)])
                };
                let expected = BooleanQuery::with_minimum_required_clauses(
                    clauses()
                        .into_iter()
                        .map(|clause| (Occur::Should, clause))
                        .collect(),
                    required,
                );
                assert_eq!(
                    docs(&scored(
                        &searcher,
                        &after(Box::new(AtLeast::new(clauses(), required)))
                    )),
                    docs(&scored(&searcher, &after(Box::new(expected)))),
                    "{words:?} {required} sought",
                );
            }
        }
    }
}
