use tantivy::{
    DocId, DocSet, Score, SegmentReader, TERMINATED, TantivyError,
    query::{EnableScoring, Explanation, Query, Scorer, Weight},
    schema::Term,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Combine {
    Sum,
    Max,
}

#[derive(Debug)]
pub(super) struct Union {
    clauses: Vec<Box<dyn Query>>,
    combine: Combine,
}

impl Clone for Union {
    fn clone(&self) -> Self {
        Self {
            clauses: self
                .clauses
                .iter()
                .map(|clause| clause.box_clone())
                .collect(),
            combine: self.combine,
        }
    }
}

impl Union {
    pub(super) fn sum(clauses: Vec<Box<dyn Query>>) -> Self {
        Self {
            clauses,
            combine: Combine::Sum,
        }
    }

    pub(super) fn max(clauses: Vec<Box<dyn Query>>) -> Self {
        Self {
            clauses,
            combine: Combine::Max,
        }
    }
}

impl Query for Union {
    fn weight(&self, enable_scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(UnionWeight {
            weights: self
                .clauses
                .iter()
                .map(|clause| clause.weight(enable_scoring))
                .collect::<tantivy::Result<_>>()?,
            combine: self.combine,
        }))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        for clause in &self.clauses {
            clause.query_terms(visitor);
        }
    }
}

struct UnionWeight {
    weights: Vec<Box<dyn Weight>>,
    combine: Combine,
}

impl Weight for UnionWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let mut scorers = self
            .weights
            .iter()
            .map(|weight| weight.scorer(reader, boost))
            .collect::<tantivy::Result<Vec<_>>>()?;
        if scorers.len() == 1 {
            return Ok(scorers.remove(0));
        }
        Ok(Box::new(UnionScorer::new(scorers, self.combine)))
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let mut scorer = self.scorer(reader, 1.0)?;
        if scorer.seek(doc) != doc {
            return Err(TantivyError::InvalidArgument(format!(
                "Document #({doc}) does not match"
            )));
        }
        Ok(Explanation::new("Union", scorer.score()))
    }
}

struct UnionScorer {
    scorers: Vec<Box<dyn Scorer>>,
    combine: Combine,
    doc: DocId,
}

impl UnionScorer {
    fn new(scorers: Vec<Box<dyn Scorer>>, combine: Combine) -> Self {
        let mut union = Self {
            scorers,
            combine,
            doc: TERMINATED,
        };
        union.doc = union.lowest();
        union
    }

    fn lowest(&self) -> DocId {
        self.scorers
            .iter()
            .map(tantivy::DocSet::doc)
            .min()
            .unwrap_or(TERMINATED)
    }
}

impl DocSet for UnionScorer {
    fn advance(&mut self) -> DocId {
        if self.doc == TERMINATED {
            return TERMINATED;
        }
        for scorer in &mut self.scorers {
            if scorer.doc() == self.doc {
                scorer.advance();
            }
        }
        self.doc = self.lowest();
        self.doc
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if self.doc >= target {
            return self.doc;
        }
        for scorer in &mut self.scorers {
            if scorer.doc() < target {
                scorer.seek(target);
            }
        }
        self.doc = self.lowest();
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

impl Scorer for UnionScorer {
    fn score(&mut self) -> Score {
        let doc = self.doc;
        let mut sum = 0.0;
        let mut max: Score = 0.0;
        for scorer in &mut self.scorers {
            if scorer.doc() == doc {
                let score = scorer.score();
                sum += score;
                max = max.max(score);
            }
        }
        match self.combine {
            Combine::Sum => sum,
            Combine::Max => max,
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use tantivy::{
        DocAddress, Index, IndexWriter, Searcher, TantivyDocument,
        collector::TopDocs,
        query::{BooleanQuery, DisjunctionMaxQuery, Occur, TermQuery},
        schema::{Field, IndexRecordOption, Schema, TEXT},
    };

    pub(in crate::search) fn index() -> (Searcher, Field, Field) {
        let mut schema = Schema::builder();
        let text = schema.add_text_field("text", TEXT);
        let other = schema.add_text_field("other", TEXT);
        let index = Index::create_in_ram(schema.build());
        let mut writer: IndexWriter = index.writer_with_num_threads(1, 15_000_000).unwrap();
        let words = ["a", "b", "c", "d", "e", "f", "g"];
        for at in 0..20_000u32 {
            let pick = |seed: u32| words[((at.wrapping_mul(seed) >> 3) % 7) as usize];
            let mut doc = TantivyDocument::default();
            let mut value = String::new();
            for (seed, every) in [(7, 1), (13, 3), (29, 5), (31, 4001)] {
                if at % every == 0 {
                    value.push_str(pick(seed));
                    value.push(' ');
                }
            }
            if at % 997 == 0 {
                value.push_str("rare ");
            }
            doc.add_text(text, &value);
            doc.add_text(other, pick(17));
            writer.add_document(doc).unwrap();
        }
        writer.commit().unwrap();
        (index.reader().unwrap().searcher(), text, other)
    }

    pub(in crate::search) fn term(field: Field, word: &str) -> Box<dyn Query> {
        Box::new(TermQuery::new(
            Term::from_field_text(field, word),
            IndexRecordOption::WithFreqs,
        ))
    }

    pub(in crate::search) fn scored(
        searcher: &Searcher,
        query: &dyn Query,
    ) -> Vec<(DocAddress, u32)> {
        let mut hits = searcher
            .search(query, &TopDocs::with_limit(100_000))
            .unwrap()
            .into_iter()
            .map(|(score, address)| (address, score.to_bits()))
            .collect::<Vec<_>>();
        hits.sort();
        hits
    }

    fn clauses(text: Field, other: Field, words: &[&str]) -> Vec<Box<dyn Query>> {
        words
            .iter()
            .enumerate()
            .map(|(at, word)| match at % 2 {
                0 => term(text, word),
                _ => term(other, word),
            })
            .collect()
    }

    #[test]
    fn matches_and_scores_as_a_disjunction_max_query() {
        let (searcher, text, other) = index();
        let nested = |query: Box<dyn Query>| {
            BooleanQuery::new(vec![
                (Occur::Must, query),
                (Occur::MustNot, term(other, "zz")),
            ])
        };
        for words in [&["a"][..], &["a", "b"], &["rare", "c", "d"], &["zz", "e"]] {
            let expected = scored(
                &searcher,
                &nested(Box::new(DisjunctionMaxQuery::new(clauses(
                    text, other, words,
                )))),
            );
            let ours = scored(
                &searcher,
                &nested(Box::new(Union::max(clauses(text, other, words)))),
            );
            assert_eq!(ours, expected, "{words:?}");
        }
    }

    #[test]
    fn matches_and_scores_as_should_clauses() {
        let (searcher, text, other) = index();
        for words in [&["a", "b"][..], &["rare", "c"], &["zz", "e", "f"]] {
            let should = |words| {
                clauses(text, other, words)
                    .into_iter()
                    .map(|clause| (Occur::Should, clause))
                    .collect::<Vec<_>>()
            };
            let expected = scored(&searcher, &BooleanQuery::new(should(words)));
            let ours = scored(&searcher, &Union::sum(clauses(text, other, words)));
            assert_eq!(ours, expected, "{words:?}");
            let mut required = vec![(Occur::Must, term(text, "rare"))];
            required.extend(should(words));
            let expected = scored(&searcher, &BooleanQuery::new(required));
            let ours = scored(
                &searcher,
                &BooleanQuery::new(vec![
                    (Occur::Must, term(text, "rare")),
                    (
                        Occur::Should,
                        Box::new(Union::sum(clauses(text, other, words))),
                    ),
                ]),
            );
            assert_eq!(ours, expected, "{words:?} after a rare word");
        }
    }

    #[test]
    fn sums_three_and_four_shared_clauses_as_should_clauses_do() {
        let (searcher, text, other) = index();
        let close = |ours: Vec<(DocAddress, u32)>, expected: Vec<(DocAddress, u32)>| {
            assert_eq!(ours.len(), expected.len());
            for ((ours, our_bits), (expected, expected_bits)) in ours.into_iter().zip(expected) {
                assert_eq!(ours, expected);
                assert!(our_bits.abs_diff(expected_bits) <= 2, "{ours:?}");
            }
        };
        for words in [
            &["a", "c", "a"][..],
            &["b", "d", "f", "a"],
            &["c", "e", "g", "b"],
            &["rare", "a", "c", "g"],
        ] {
            let should = clauses(text, other, words)
                .into_iter()
                .map(|clause| (Occur::Should, clause))
                .collect::<Vec<_>>();
            let expected = scored(&searcher, &BooleanQuery::new(should));
            let ours = scored(&searcher, &Union::sum(clauses(text, other, words)));
            assert!(!expected.is_empty(), "{words:?}");
            close(ours, expected);
        }
    }

    #[test]
    fn seeks_to_what_the_union_holds() {
        let (searcher, text, other) = index();
        let words = ["rare", "g", "d"];
        let expected = scored(
            &searcher,
            &BooleanQuery::new(vec![
                (Occur::Must, term(text, "rare")),
                (
                    Occur::Must,
                    Box::new(DisjunctionMaxQuery::new(clauses(text, other, &words))),
                ),
            ]),
        );
        let ours = scored(
            &searcher,
            &BooleanQuery::new(vec![
                (Occur::Must, term(text, "rare")),
                (
                    Occur::Must,
                    Box::new(Union::max(clauses(text, other, &words))),
                ),
            ]),
        );
        assert!(!expected.is_empty());
        assert_eq!(ours, expected);
    }
}
