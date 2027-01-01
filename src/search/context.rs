use std::sync::Arc;

use tantivy::{
    DocId, DocSet, Score, SegmentReader, TERMINATED, TantivyError, Term,
    query::{
        Bm25Weight, ConstScorer, EmptyScorer, EnableScoring, Explanation, Query, Scorer, Weight,
    },
};
use tantivy_fst::automaton::AlwaysMatch;

use crate::pack::context_postings::{ContextPostings, Cursor};

#[derive(Clone, Debug)]
pub(super) struct ContextTermQuery {
    postings: Arc<ContextPostings>,
    term: Term,
    freqs: bool,
}

impl ContextTermQuery {
    pub(super) fn new(postings: Arc<ContextPostings>, term: Term, freqs: bool) -> Self {
        Self {
            postings,
            term,
            freqs,
        }
    }
}

impl Query for ContextTermQuery {
    fn weight(&self, enable_scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let key = self.term.serialized_value_bytes();
        let bm25 = match enable_scoring {
            EnableScoring::Enabled {
                statistics_provider,
                ..
            } => {
                let documents = statistics_provider.total_num_docs()?;
                let found = self
                    .postings
                    .doc_freq(key)
                    .map_err(|error| internal(&error))?;
                if found > documents {
                    return Err(TantivyError::InternalError(format!(
                        "an area word is in {found} of {documents} documents"
                    )));
                }
                let average = self.postings.total_tokens() as Score / documents as Score;
                Some(Bm25Weight::for_one_term(found, documents, average))
            }
            EnableScoring::Disabled { .. } => None,
        };
        Ok(Box::new(ContextTermWeight {
            postings: Arc::clone(&self.postings),
            key: key.to_vec(),
            freqs: self.freqs && bm25.is_some(),
            bm25,
        }))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        visitor(&self.term, false);
    }
}

struct ContextTermWeight {
    postings: Arc<ContextPostings>,
    key: Vec<u8>,
    freqs: bool,
    bm25: Option<Bm25Weight>,
}

impl ContextTermWeight {
    fn context_scorer(
        &self,
        reader: &SegmentReader,
        boost: Score,
    ) -> tantivy::Result<Option<ContextScorer>> {
        check_segment(&self.postings, reader)?;
        let Some(value) = self.postings.get(&self.key) else {
            return Ok(None);
        };
        Ok(Some(ContextScorer {
            cursor: self
                .postings
                .cursor(value)
                .map_err(|error| internal(&error))?,
            bm25: self.bm25.as_ref().map(|bm25| bm25.boost_by(boost)),
            freqs: self.freqs,
            boost,
        }))
    }
}

impl Weight for ContextTermWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        Ok(match self.context_scorer(reader, boost)? {
            Some(scorer) => Box::new(scorer),
            None => Box::new(EmptyScorer),
        })
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let mut scorer = self
            .context_scorer(reader, 1.0)?
            .ok_or_else(|| does_not_match(doc))?;
        if scorer.seek(doc) != doc {
            return Err(does_not_match(doc));
        }
        Ok(Explanation::new("Area word", scorer.score()))
    }
}

struct ContextScorer {
    cursor: Cursor,
    bm25: Option<Bm25Weight>,
    freqs: bool,
    boost: Score,
}

impl DocSet for ContextScorer {
    fn advance(&mut self) -> DocId {
        self.cursor.advance()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        self.cursor.seek(target)
    }

    fn doc(&self) -> DocId {
        self.cursor.doc()
    }

    fn size_hint(&self) -> u32 {
        self.cursor.doc_freq()
    }
}

impl Scorer for ContextScorer {
    fn score(&mut self) -> Score {
        match &self.bm25 {
            Some(bm25) => {
                let term_freq = if self.freqs {
                    self.cursor.term_freq()
                } else {
                    1
                };
                bm25.score(1, term_freq)
            }
            None => self.boost,
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct ContextPrefixQuery {
    postings: Arc<ContextPostings>,
    prefix: Vec<u8>,
    max_expansions: u32,
}

impl ContextPrefixQuery {
    pub(super) fn new(postings: Arc<ContextPostings>, prefix: &Term, max_expansions: u32) -> Self {
        Self {
            postings,
            prefix: prefix.serialized_value_bytes().to_vec(),
            max_expansions,
        }
    }
}

impl Query for ContextPrefixQuery {
    fn weight(&self, _: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(self.clone()))
    }
}

impl Weight for ContextPrefixQuery {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        check_segment(&self.postings, reader)?;
        let max_doc = self.postings.max_doc();
        let mut words = vec![0u64; max_doc.div_ceil(64) as usize];
        let until = prefix_end(&self.prefix);
        let mut expanded = 0;
        self.postings
            .visit(
                AlwaysMatch,
                &self.prefix,
                until.as_deref(),
                &mut |_, value| {
                    if expanded >= self.max_expansions {
                        return Ok(false);
                    }
                    expanded += 1;
                    self.postings.cursor(value)?.fill(&mut words);
                    Ok(true)
                },
            )
            .map_err(|error| internal(&error))?;
        Ok(Box::new(ConstScorer::new(Bits::new(words, max_doc), boost)))
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let mut scorer = self.scorer(reader, 1.0)?;
        if scorer.seek(doc) != doc {
            return Err(does_not_match(doc));
        }
        Ok(Explanation::new("Area word prefix", 1.0))
    }
}

fn prefix_end(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut end = prefix.to_vec();
    while let Some(last) = end.pop() {
        if last < u8::MAX {
            end.push(last + 1);
            return Some(end);
        }
    }
    None
}

fn check_segment(postings: &ContextPostings, reader: &SegmentReader) -> tantivy::Result<()> {
    if postings.segment_matches(reader) {
        Ok(())
    } else {
        Err(TantivyError::InternalError(
            "area word postings belong to another segment".into(),
        ))
    }
}

fn internal(error: &crate::Error) -> TantivyError {
    TantivyError::InternalError(error.to_string())
}

pub(super) fn does_not_match(doc: DocId) -> TantivyError {
    TantivyError::InvalidArgument(format!("Document #({doc}) does not match"))
}

struct Bits {
    words: Vec<u64>,
    len: u32,
    word: usize,
    bits: u64,
    doc: DocId,
}

impl Bits {
    fn new(mut words: Vec<u64>, max_doc: DocId) -> Self {
        let tail = max_doc % 64;
        if tail != 0
            && let Some(last) = words.last_mut()
        {
            *last &= (1 << tail) - 1;
        }
        let len = words.iter().map(|word| word.count_ones()).sum();
        let bits = words.first().copied().unwrap_or(0);
        let mut set = Self {
            words,
            len,
            word: 0,
            bits,
            doc: 0,
        };
        set.find();
        set
    }

    fn find(&mut self) -> DocId {
        loop {
            if self.bits != 0 {
                let bit = self.bits.trailing_zeros();
                self.bits &= self.bits - 1;
                self.doc = (self.word as u32) * 64 + bit;
                return self.doc;
            }
            self.word += 1;
            if let Some(&bits) = self.words.get(self.word) {
                self.bits = bits;
            } else {
                self.doc = TERMINATED;
                return TERMINATED;
            }
        }
    }
}

impl DocSet for Bits {
    fn advance(&mut self) -> DocId {
        if self.doc == TERMINATED {
            return TERMINATED;
        }
        self.find()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if self.doc == TERMINATED || target <= self.doc {
            return self.doc;
        }
        let word = (target / 64) as usize;
        if word > self.word {
            let Some(&bits) = self.words.get(word) else {
                self.doc = TERMINATED;
                return TERMINATED;
            };
            self.word = word;
            self.bits = bits;
        }
        self.bits &= u64::MAX << (target % 64);
        self.find()
    }

    fn doc(&self) -> DocId {
        self.doc
    }

    fn size_hint(&self) -> u32 {
        self.len
    }
}

#[cfg(test)]
mod tests {
    use tantivy::{
        Index, IndexWriter, Searcher, TantivyDocument,
        collector::{Count, DocSetCollector, TopDocs},
        query::{
            BooleanQuery, BoostQuery, ConstScoreQuery, DisjunctionMaxQuery, Occur,
            PhrasePrefixQuery, TermQuery,
        },
        schema::{Field, IndexRecordOption, STRING, Schema, TextFieldIndexing, TextOptions},
    };

    use std::sync::LazyLock;

    use super::*;
    use crate::{container::Bytes, pack::context_postings};

    struct Fixture {
        searcher: Searcher,
        area: Field,
        layer: Field,
        postings: Arc<ContextPostings>,
    }

    static FIXTURE: LazyLock<Fixture> = LazyLock::new(|| {
        let mut builder = Schema::builder();
        let area = builder.add_text_field(
            "area",
            TextOptions::default().set_indexing_options(
                TextFieldIndexing::default()
                    .set_tokenizer("default")
                    .set_index_option(IndexRecordOption::WithFreqs)
                    .set_fieldnorms(false),
            ),
        );
        let layer = builder.add_text_field("layer", STRING);
        let index = Index::create_in_ram(builder.build());
        let mut writer: IndexWriter = index
            .writer_with_num_threads(1, 20_000_000)
            .expect("writer");
        for doc in 0..20_000u32 {
            let mut words = vec!["denmark"];
            match doc % 5 {
                0 => words.push("aarhus"),
                1 => words.extend(["odense", "odense"]),
                2 => words.extend(["aalborg", "aabenraa"]),
                _ => {}
            }
            if (4_000..9_000).contains(&doc) {
                words.push("jylland");
            }
            if doc == 4_321 {
                words.extend(["skagen", "skagen", "skagen"]);
            }
            let mut document = TantivyDocument::default();
            document.add_text(area, words.join(" "));
            document.add_text(layer, if doc % 2 == 0 { "address" } else { "street" });
            writer.add_document(document).expect("add");
        }
        writer.commit().expect("commit");
        let searcher = index.reader().expect("reader").searcher();
        let built = context_postings::build(Some(searcher.segment_reader(0)), area).expect("build");
        let postings =
            ContextPostings::from_bytes(Bytes::new(built.terms), &Bytes::new(built.postings))
                .expect("postings");
        Fixture {
            searcher,
            area,
            layer,
            postings: Arc::new(postings),
        }
    });

    impl Fixture {
        fn term(&self, word: &str) -> Term {
            Term::from_field_text(self.area, word)
        }

        fn both(&self, word: &str, option: IndexRecordOption) -> [Box<dyn Query>; 2] {
            [
                Box::new(TermQuery::new(self.term(word), option)),
                Box::new(ContextTermQuery::new(
                    Arc::clone(&self.postings),
                    self.term(word),
                    option.has_freq(),
                )),
            ]
        }

        fn same(&self, queries: [Box<dyn Query>; 2]) {
            let [theirs, ours] = queries;
            let top = TopDocs::with_limit(25_000);
            let expected = self.searcher.search(&theirs, &top).expect("theirs");
            let found = self.searcher.search(&ours, &top).expect("ours");
            assert_eq!(found.len(), expected.len());
            for ((score, doc), (expected_score, expected_doc)) in found.iter().zip(&expected) {
                assert_eq!(doc, expected_doc);
                assert_eq!(score.to_bits(), expected_score.to_bits(), "{doc:?}");
            }
            assert_eq!(
                self.searcher.search(&ours, &Count).expect("count"),
                self.searcher.search(&theirs, &Count).expect("count")
            );
            assert_eq!(
                self.searcher.search(&ours, &DocSetCollector).expect("docs"),
                self.searcher
                    .search(&theirs, &DocSetCollector)
                    .expect("docs")
            );
        }
    }

    #[test]
    fn term_scores_equal_tantivy_bm25() {
        let fixture = &*FIXTURE;
        for word in ["denmark", "aarhus", "odense", "jylland", "skagen", "absent"] {
            for option in [IndexRecordOption::Basic, IndexRecordOption::WithFreqs] {
                fixture.same(fixture.both(word, option));
            }
        }
    }

    #[test]
    fn combined_queries_score_and_order_as_tantivy() {
        let fixture = &*FIXTURE;
        let layer = |value: &str| -> Box<dyn Query> {
            Box::new(TermQuery::new(
                Term::from_field_text(fixture.layer, value),
                IndexRecordOption::Basic,
            ))
        };
        let shapes = |[odense, jylland, aarhus]: [Box<dyn Query>; 3]| -> Box<dyn Query> {
            Box::new(BooleanQuery::new(vec![
                (Occur::Must, layer("address")),
                (
                    Occur::Should,
                    Box::new(BoostQuery::new(odense, 1.7)) as Box<dyn Query>,
                ),
                (
                    Occur::Must,
                    Box::new(DisjunctionMaxQuery::new(vec![
                        jylland,
                        Box::new(ConstScoreQuery::new(aarhus, 0.4)),
                    ])),
                ),
                (Occur::MustNot, layer("street")),
            ]))
        };
        let [odense, odense_ours] = fixture.both("odense", IndexRecordOption::WithFreqs);
        let [jylland, jylland_ours] = fixture.both("jylland", IndexRecordOption::WithFreqs);
        let [aarhus, aarhus_ours] = fixture.both("aarhus", IndexRecordOption::Basic);
        fixture.same([
            shapes([odense, jylland, aarhus]),
            shapes([odense_ours, jylland_ours, aarhus_ours]),
        ]);
        let [denmark, denmark_ours] = fixture.both("denmark", IndexRecordOption::WithFreqs);
        let [skagen, skagen_ours] = fixture.both("skagen", IndexRecordOption::WithFreqs);
        fixture.same([
            Box::new(BooleanQuery::union(vec![denmark, skagen])),
            Box::new(BooleanQuery::union(vec![denmark_ours, skagen_ours])),
        ]);
    }

    #[test]
    fn prefixes_match_a_single_word_phrase_prefix() {
        let fixture = &*FIXTURE;
        for (prefix, expansions) in [
            ("a", 50),
            ("a", 2),
            ("aa", 1),
            ("j", 50),
            ("z", 50),
            ("", 3),
        ] {
            let mut theirs = PhrasePrefixQuery::new(vec![fixture.term(prefix)]);
            theirs.set_max_expansions(expansions);
            let ours = ContextPrefixQuery::new(
                Arc::clone(&fixture.postings),
                &fixture.term(prefix),
                expansions,
            );
            fixture.same([Box::new(theirs), Box::new(ours)]);
            let must = |query: Box<dyn Query>| -> Box<dyn Query> {
                Box::new(BooleanQuery::new(vec![
                    (Occur::Must, query),
                    (
                        Occur::Must,
                        Box::new(TermQuery::new(
                            Term::from_field_text(fixture.layer, "street"),
                            IndexRecordOption::Basic,
                        )),
                    ),
                ]))
            };
            let mut theirs = PhrasePrefixQuery::new(vec![fixture.term(prefix)]);
            theirs.set_max_expansions(expansions);
            fixture.same([
                must(Box::new(theirs)),
                must(Box::new(ContextPrefixQuery::new(
                    Arc::clone(&fixture.postings),
                    &fixture.term(prefix),
                    expansions,
                ))),
            ]);
        }
    }

    #[test]
    fn bits_seek_and_count_like_a_bitset() {
        let mut words = vec![0u64; 4];
        for doc in [0u32, 3, 64, 65, 190, 200] {
            words[(doc / 64) as usize] |= 1 << (doc % 64);
        }
        let mut bits = Bits::new(words, 195);
        assert_eq!(bits.size_hint(), 5);
        assert_eq!(bits.doc(), 0);
        assert_eq!(bits.seek(4), 64);
        assert_eq!(bits.advance(), 65);
        assert_eq!(bits.seek(65), 65);
        assert_eq!(bits.seek(100), 190);
        assert_eq!(bits.advance(), TERMINATED);
    }
}
