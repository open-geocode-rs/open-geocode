use std::cmp::Reverse;
use std::collections::{BinaryHeap, binary_heap::PeekMut};

use tantivy::{
    DocId, DocSet, Score, SegmentReader, TERMINATED, TantivyError, Term,
    fieldnorm::FieldNormReader,
    index::InvertedIndexReader,
    postings::{Postings, SegmentPostings, TermInfo},
    query::{
        Bm25Weight, ConstScorer, EmptyScorer, EnableScoring, Explanation, Query, Scorer, Weight,
    },
    schema::{Field, IndexRecordOption},
};

use super::context::does_not_match;

#[derive(Clone, Debug)]
pub(super) struct PhrasePrefix {
    head: Vec<Term>,
    prefix: Term,
    max_expansions: u32,
    expanded_in: Option<Field>,
    grams: Option<Field>,
}

impl PhrasePrefix {
    pub(super) fn new(head: Vec<Term>, prefix: Term, max_expansions: u32) -> Self {
        assert!(!head.is_empty(), "a phrase prefix needs a head word");
        Self::expanded_in(head, prefix, max_expansions, None, None)
    }

    pub(super) fn expanded_in(
        head: Vec<Term>,
        prefix: Term,
        max_expansions: u32,
        expanded_in: Option<Field>,
        grams: Option<Field>,
    ) -> Self {
        assert!(
            head.iter().all(|term| term.field() == prefix.field()),
            "a phrase prefix reads one field"
        );
        Self {
            head,
            prefix,
            max_expansions,
            expanded_in,
            grams,
        }
    }

    fn suffixes(
        &self,
        reader: &SegmentReader,
        index: &InvertedIndexReader,
        option: IndexRecordOption,
    ) -> tantivy::Result<Vec<SegmentPostings>> {
        let prefix = self.prefix.serialized_value_bytes();
        if let Some(grams) = self.grams
            && std::str::from_utf8(prefix).is_ok_and(|prefix| {
                prefix.chars().count() <= crate::pack::text_index::PREFIX_GRAM_CHARS
            })
        {
            return Ok(reader
                .inverted_index(grams)?
                .read_postings(&Term::from_field_bytes(grams, prefix), option)?
                .into_iter()
                .collect());
        }
        let infos = expansions(
            reader,
            index,
            &self.prefix,
            self.max_expansions,
            self.expanded_in,
        )?;
        let mut suffixes = Vec::with_capacity(infos.len());
        for info in &infos {
            suffixes.push(index.read_postings_from_terminfo(info, option)?);
        }
        Ok(suffixes)
    }

    fn any_followed(
        &self,
        reader: &SegmentReader,
        index: &InvertedIndexReader,
    ) -> tantivy::Result<Option<bool>> {
        let prefix = self.prefix.serialized_value_bytes();
        let Some(grams) = self.grams else {
            return Ok(None);
        };
        if !std::str::from_utf8(prefix).is_ok_and(|prefix| {
            prefix.chars().count() <= crate::pack::text_index::PREFIX_GRAM_CHARS
        }) {
            return Ok(None);
        }
        let option = IndexRecordOption::WithFreqsAndPositions;
        let Some(mut gram) = reader
            .inverted_index(grams)?
            .read_postings(&Term::from_field_bytes(grams, prefix), option)?
        else {
            return Ok(Some(false));
        };
        let mut head = Vec::with_capacity(self.head.len());
        for term in &self.head {
            match index.read_postings(term, option)? {
                Some(postings) => head.push(postings),
                None => return Ok(Some(false)),
            }
        }
        let next = self.head.len() as u32;
        let (mut starts, mut positions) = (Vec::new(), Vec::new());
        let mut doc = 0;
        'docs: loop {
            for postings in head.iter_mut().chain(std::iter::once(&mut gram)) {
                let found = seek(postings, doc);
                if found == TERMINATED {
                    return Ok(Some(false));
                }
                if found > doc {
                    doc = found;
                    continue 'docs;
                }
            }
            let (first, rest) = head.split_first_mut().expect("head is never empty");
            first.positions(&mut starts);
            for (shift, postings) in (1..).zip(rest) {
                postings.positions(&mut positions);
                starts.retain(|start| positions.binary_search(&(start + shift)).is_ok());
            }
            gram.positions(&mut positions);
            if starts
                .iter()
                .any(|start| positions.binary_search(&(start + next)).is_ok())
            {
                return Ok(Some(true));
            }
            doc += 1;
        }
    }
}

fn expansions(
    reader: &SegmentReader,
    index: &InvertedIndexReader,
    prefix: &Term,
    max_expansions: u32,
    expanded_in: Option<Field>,
) -> tantivy::Result<Vec<TermInfo>> {
    let prefix = prefix.serialized_value_bytes();
    let mut infos = Vec::new();
    match expanded_in {
        None => {
            let mut stream = index.terms().range().ge(prefix).into_stream()?;
            while (infos.len() as u32) < max_expansions
                && stream.advance()
                && stream.key().starts_with(prefix)
            {
                infos.push(stream.value().clone());
            }
        }
        Some(field) => {
            let words = reader.inverted_index(field)?;
            let mut stream = words.terms().range().ge(prefix).into_stream()?;
            let mut taken = 0u32;
            while taken < max_expansions && stream.advance() && stream.key().starts_with(prefix) {
                taken += 1;
                if let Some(info) = index.terms().get(stream.key())? {
                    infos.push(info);
                }
            }
        }
    }
    Ok(infos)
}

impl Query for PhrasePrefix {
    fn weight(&self, enable_scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let field = self.prefix.field();
        let entry = enable_scoring.schema().get_field_entry(field);
        let has_positions = entry
            .field_type()
            .get_index_record_option()
            .is_some_and(IndexRecordOption::has_positions);
        if !has_positions {
            return Err(TantivyError::SchemaError(format!(
                "Applied phrase prefix query on field {:?}, which does not have positions \
                 indexed",
                entry.name()
            )));
        }
        let bm25 = match enable_scoring {
            EnableScoring::Enabled {
                statistics_provider,
                ..
            } if self.head.len() > 1 => {
                Some(Bm25Weight::for_terms(statistics_provider, &self.head)?)
            }
            _ => None,
        };
        if self.head.is_empty() {
            return Ok(Box::new(PrefixWeight {
                query: self.clone(),
            }));
        }
        Ok(Box::new(PhrasePrefixWeight {
            query: self.clone(),
            bm25,
        }))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        for term in &self.head {
            visitor(term, true);
        }
    }
}

struct PhrasePrefixWeight {
    query: PhrasePrefix,
    bm25: Option<Bm25Weight>,
}

impl PhrasePrefixWeight {
    fn phrase_scorer(
        &self,
        reader: &SegmentReader,
        boost: Score,
    ) -> tantivy::Result<Option<PhrasePrefixScorer>> {
        let field = self.query.prefix.field();
        let index = reader.inverted_index(field)?;
        let head_len = self.query.head.len() as u32;
        let mut head = Vec::with_capacity(self.query.head.len());
        for (at, term) in (0..).zip(&self.query.head) {
            match index.read_postings(term, IndexRecordOption::WithFreqsAndPositions)? {
                Some(postings) => head.push((head_len - at, postings)),
                None => return Ok(None),
            }
        }
        if self.query.any_followed(reader, &index)? == Some(false) {
            return Ok(None);
        }
        let suffixes =
            self.query
                .suffixes(reader, &index, IndexRecordOption::WithFreqsAndPositions)?;
        let scoring = match &self.bm25 {
            Some(bm25) => Some((
                bm25.boost_by(boost),
                reader
                    .fieldnorms_readers()
                    .get_field(field)?
                    .unwrap_or_else(|| FieldNormReader::constant(reader.max_doc(), 1)),
            )),
            None => None,
        };
        Ok(Some(PhrasePrefixScorer::new(head, suffixes, scoring)))
    }
}

impl Weight for PhrasePrefixWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        Ok(match self.phrase_scorer(reader, boost)? {
            Some(scorer) => Box::new(scorer),
            None => Box::new(EmptyScorer),
        })
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let mut scorer = self
            .phrase_scorer(reader, 1.0)?
            .ok_or_else(|| does_not_match(doc))?;
        if scorer.seek(doc) != doc {
            return Err(does_not_match(doc));
        }
        Ok(Explanation::new("Phrase Prefix Scorer", scorer.score()))
    }
}

struct PrefixWeight {
    query: PhrasePrefix,
}

impl Weight for PrefixWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let index = reader.inverted_index(self.query.prefix.field())?;
        let mut suffixes = self
            .query
            .suffixes(reader, &index, IndexRecordOption::Basic)?;
        if suffixes.len() == 1
            && let Some(postings) = suffixes.pop()
        {
            return Ok(Box::new(ConstScorer::new(postings, boost)));
        }
        let mut docs = Vec::new();
        for mut postings in suffixes {
            while postings.doc() != TERMINATED {
                docs.push(postings.doc());
                postings.advance();
            }
        }
        docs.sort_unstable();
        docs.dedup();
        Ok(Box::new(ConstScorer::new(
            SortedDocs { docs, at: 0 },
            boost,
        )))
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let mut scorer = self.scorer(reader, 1.0)?;
        if scorer.seek(doc) != doc {
            return Err(TantivyError::InvalidArgument(format!(
                "Document #({doc}) does not match"
            )));
        }
        Ok(Explanation::new("Prefix Scorer", 1.0))
    }
}

struct SortedDocs {
    docs: Vec<DocId>,
    at: usize,
}

impl DocSet for SortedDocs {
    fn advance(&mut self) -> DocId {
        self.at = (self.at + 1).min(self.docs.len());
        self.doc()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if self.doc() < target {
            self.at += self.docs[self.at..].partition_point(|doc| *doc < target);
        }
        self.doc()
    }

    fn doc(&self) -> DocId {
        self.docs.get(self.at).copied().unwrap_or(TERMINATED)
    }

    fn size_hint(&self) -> u32 {
        (self.docs.len() - self.at) as u32
    }
}

struct PhrasePrefixScorer {
    head: Vec<(u32, SegmentPostings)>,
    suffixes: Vec<SegmentPostings>,
    queue: BinaryHeap<Reverse<(DocId, usize)>>,
    here: Vec<usize>,
    doc: DocId,
    scoring: Option<(Bm25Weight, FieldNormReader)>,
    phrase_count: u32,
    head_positions: Vec<u32>,
    positions: Vec<u32>,
}

impl PhrasePrefixScorer {
    fn new(
        mut head: Vec<(u32, SegmentPostings)>,
        suffixes: Vec<SegmentPostings>,
        scoring: Option<(Bm25Weight, FieldNormReader)>,
    ) -> Self {
        head.sort_by_key(|(_, postings)| postings.size_hint());
        let queue = suffixes
            .iter()
            .enumerate()
            .filter(|(_, postings)| postings.doc() != TERMINATED)
            .map(|(at, postings)| Reverse((postings.doc(), at)))
            .collect();
        let mut scorer = Self {
            head,
            suffixes,
            queue,
            here: Vec::new(),
            doc: 0,
            scoring,
            phrase_count: 0,
            head_positions: Vec::new(),
            positions: Vec::new(),
        };
        scorer.doc = scorer.find(0);
        scorer
    }

    fn find(&mut self, mut target: DocId) -> DocId {
        loop {
            let head = self.seek_head(target);
            if head == TERMINATED {
                return TERMINATED;
            }
            let suffix = self.seek_suffixes(head);
            if suffix == TERMINATED {
                return TERMINATED;
            }
            if suffix > head {
                target = suffix;
                continue;
            }
            while let Some(top) = self.queue.peek_mut() {
                if top.0.0 != head {
                    break;
                }
                self.here.push(PeekMut::pop(top).0.1);
            }
            if self.head_phrase() && self.completes() {
                return head;
            }
            target = head + 1;
        }
    }

    fn seek_head(&mut self, mut target: DocId) -> DocId {
        'agree: loop {
            for (_, postings) in &mut self.head {
                let doc = seek(postings, target);
                if doc == TERMINATED {
                    return TERMINATED;
                }
                if doc > target {
                    target = doc;
                    continue 'agree;
                }
            }
            return target;
        }
    }

    fn seek_suffixes(&mut self, target: DocId) -> DocId {
        for at in self.here.drain(..) {
            let doc = seek(&mut self.suffixes[at], target);
            if doc != TERMINATED {
                self.queue.push(Reverse((doc, at)));
            }
        }
        let len = self.queue.len();
        let mut sifts = len / (len.max(1).ilog2() as usize + 1);
        loop {
            let Some(mut top) = self.queue.peek_mut() else {
                return TERMINATED;
            };
            let Reverse((doc, at)) = *top;
            if doc >= target {
                return doc;
            }
            if sifts == 0 {
                break;
            }
            sifts -= 1;
            let doc = self.suffixes[at].seek(target);
            if doc == TERMINATED {
                PeekMut::pop(top);
            } else {
                *top = Reverse((doc, at));
            }
        }
        let mut entries = std::mem::take(&mut self.queue).into_vec();
        entries.retain_mut(|Reverse((doc, at))| {
            *doc = seek(&mut self.suffixes[*at], target);
            *doc != TERMINATED
        });
        self.queue = entries.into();
        self.queue.peek().map_or(TERMINATED, |top| top.0.0)
    }

    fn head_phrase(&mut self) -> bool {
        let (first, rest) = self.head.split_first_mut().expect("head is never empty");
        first
            .1
            .positions_with_offset(first.0, &mut self.head_positions);
        for (shift, postings) in rest {
            postings.positions_with_offset(*shift, &mut self.positions);
            retain_common(&mut self.head_positions, &self.positions);
        }
        self.phrase_count = self.head_positions.len() as u32;
        !self.head_positions.is_empty()
    }

    fn completes(&mut self) -> bool {
        self.here.iter().any(|&at| {
            self.suffixes[at].positions(&mut self.positions);
            any_common(&self.head_positions, &self.positions)
        })
    }
}

fn seek(postings: &mut SegmentPostings, target: DocId) -> DocId {
    if postings.doc() < target {
        postings.seek(target)
    } else {
        postings.doc()
    }
}

fn retain_common(left: &mut Vec<u32>, right: &[u32]) {
    let mut at = 0;
    left.retain(|position| {
        while at < right.len() && right[at] < *position {
            at += 1;
        }
        at < right.len() && right[at] == *position
    });
}

fn any_common(left: &[u32], right: &[u32]) -> bool {
    let (mut l, mut r) = (0, 0);
    while l < left.len() && r < right.len() {
        match left[l].cmp(&right[r]) {
            std::cmp::Ordering::Less => l += 1,
            std::cmp::Ordering::Greater => r += 1,
            std::cmp::Ordering::Equal => return true,
        }
    }
    false
}

impl DocSet for PhrasePrefixScorer {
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
        let suffixes = self
            .suffixes
            .iter()
            .map(tantivy::DocSet::size_hint)
            .fold(0u32, u32::saturating_add);
        self.head
            .iter()
            .map(|(_, postings)| postings.size_hint())
            .fold(suffixes, u32::min)
    }
}

impl Scorer for PhrasePrefixScorer {
    fn score(&mut self) -> Score {
        match &self.scoring {
            Some((bm25, fieldnorms)) => {
                bm25.score(fieldnorms.fieldnorm_id(self.doc), self.phrase_count)
            }
            None => 1.0,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::LazyLock;

    use super::*;
    use tantivy::{
        DocAddress, Index, IndexWriter, Searcher, TantivyDocument,
        collector::{DocSetCollector, TopDocs},
        indexer::NoMergePolicy,
        query::{BooleanQuery, BoostQuery, Occur, PhrasePrefixQuery, TermQuery},
        schema::{Field, Schema, TEXT},
    };

    const CAP: u32 = 1_024;

    static INDEX: LazyLock<(Searcher, Field)> = LazyLock::new(index);

    fn index() -> (Searcher, Field) {
        let mut schema = Schema::builder();
        let text = schema.add_text_field("text", TEXT);
        let index = Index::create_in_ram(schema.build());
        let mut writer: IndexWriter = index.writer_with_num_threads(1, 15_000_000).unwrap();
        writer.set_merge_policy(Box::new(NoMergePolicy));
        let first = (0..1_200)
            .map(|at| format!("rue de la{at:04}"))
            .chain(
                [
                    "rue de la",
                    "rue de rue de la0007",
                    "avenue rue de la0005 nord ouest",
                    "de rue la0001",
                    "rue de x la0002",
                    "rue la0003 de",
                    "rue de lac",
                ]
                .map(String::from),
            )
            .collect::<Vec<_>>();
        let second = ["rue de la1100", "rue de lac", "la rue de", "de la"].map(String::from);
        for segment in [&first[..], &second[..]] {
            for value in segment {
                let mut doc = TantivyDocument::default();
                doc.add_text(text, value);
                writer.add_document(doc).unwrap();
            }
            writer.commit().unwrap();
        }
        let searcher = index.reader().unwrap().searcher();
        assert_eq!(searcher.segment_readers().len(), 2);
        (searcher, text)
    }

    fn queries(field: Field, words: &[&str]) -> (Box<dyn Query>, Box<dyn Query>) {
        let terms = words
            .iter()
            .map(|word| Term::from_field_text(field, word))
            .collect::<Vec<_>>();
        let mut theirs = PhrasePrefixQuery::new(terms.clone());
        theirs.set_max_expansions(CAP);
        let (prefix, head) = terms.split_last().unwrap();
        (
            Box::new(theirs),
            Box::new(PhrasePrefix::new(head.to_vec(), prefix.clone(), CAP)),
        )
    }

    fn scored(searcher: &Searcher, query: &dyn Query) -> Vec<(DocAddress, u32)> {
        let mut hits = searcher
            .search(query, &TopDocs::with_limit(10_000))
            .unwrap()
            .into_iter()
            .map(|(score, address)| (address, score.to_bits()))
            .collect::<Vec<_>>();
        hits.sort();
        hits
    }

    #[test]
    fn matches_and_scores_as_tantivy_phrase_prefix() {
        let (searcher, text) = &*INDEX;
        let text = *text;
        let cases: [(&[&str], usize); 6] = [
            (&["rue", "de", "la"], 1_028),
            (&["de", "la"], 1_029),
            (&["rue", "de", "rue", "de", "l"], 1),
            (&["rue", "de", "la00"], 102),
            (&["rue", "de", "zz"], 0),
            (&["nord", "ouest", "x"], 0),
        ];
        let rue = || -> Box<dyn Query> {
            Box::new(TermQuery::new(
                Term::from_field_text(text, "rue"),
                IndexRecordOption::WithFreqs,
            ))
        };
        for (words, count) in cases {
            let (theirs, ours) = queries(text, words);
            let expected = scored(searcher, theirs.as_ref());
            assert_eq!(expected.len(), count, "{words:?}");
            assert_eq!(scored(searcher, ours.as_ref()), expected, "{words:?}");
            assert_eq!(
                searcher.search(ours.as_ref(), &DocSetCollector).unwrap(),
                searcher.search(theirs.as_ref(), &DocSetCollector).unwrap(),
                "{words:?}"
            );
            let boosted = |query: &dyn Query| BoostQuery::new(query.box_clone(), 2.5);
            assert_eq!(
                scored(searcher, &boosted(ours.as_ref())),
                scored(searcher, &boosted(theirs.as_ref())),
                "{words:?}"
            );
            let within = |query: &dyn Query| {
                BooleanQuery::new(vec![(Occur::Must, rue()), (Occur::Must, query.box_clone())])
            };
            assert_eq!(
                scored(searcher, &within(ours.as_ref())),
                scored(searcher, &within(theirs.as_ref())),
                "{words:?}"
            );
        }
    }

    struct Gram {
        searcher: Searcher,
        text: Field,
        grams: Field,
        subset: Field,
        subset_grams: Field,
    }

    static GRAM: LazyLock<Gram> = LazyLock::new(|| {
        let mut schema = Schema::builder();
        let text = schema.add_text_field("text", TEXT);
        let grams = schema.add_text_field("grams", TEXT);
        let subset = schema.add_text_field("subset", TEXT);
        let subset_grams = schema.add_text_field("subset_grams", TEXT);
        let index = Index::create_in_ram(schema.build());
        let mut writer: IndexWriter = index.writer_with_num_threads(1, 15_000_000).unwrap();
        let values = (0..1_200)
            .map(|at| format!("main s{at:04}"))
            .chain(
                [
                    "main street",
                    "main st",
                    "north main street east",
                    "street main",
                    "main",
                    "rue de la",
                    "s",
                ]
                .map(String::from),
            )
            .collect::<Vec<_>>();
        for (at, value) in values.iter().enumerate() {
            let mut doc = TantivyDocument::default();
            doc.add_text(text, value);
            doc.add_pre_tokenized_text(grams, crate::pack::text_index::prefix_grams(value));
            if at % 3 == 0 {
                doc.add_text(subset, value);
                doc.add_pre_tokenized_text(
                    subset_grams,
                    crate::pack::text_index::prefix_grams(value),
                );
            }
            writer.add_document(doc).unwrap();
        }
        writer.commit().unwrap();
        Gram {
            searcher: index.reader().unwrap().searcher(),
            text,
            grams,
            subset,
            subset_grams,
        }
    });

    fn phrase(field: Field, words: &[&str]) -> (Vec<Term>, Term) {
        let mut terms = words
            .iter()
            .map(|word| Term::from_field_text(field, word))
            .collect::<Vec<_>>();
        let prefix = terms.pop().unwrap();
        (terms, prefix)
    }

    #[test]
    fn a_gram_read_answers_as_expanding_every_word_that_starts_so() {
        let gram = &*GRAM;
        let cases: [(&[&str], u32); 8] = [
            (&["main", "s"], CAP),
            (&["main", "s"], 2_000),
            (&["main", "st"], CAP),
            (&["main", "s00"], CAP),
            (&["main", "zz"], CAP),
            (&["s"], CAP),
            (&["s"], 2_000),
            (&["stre"], CAP),
        ];
        for (words, cap) in cases {
            let (head, prefix) = phrase(gram.text, words);
            let expanded: Box<dyn Query> = Box::new(PhrasePrefix::expanded_in(
                head.clone(),
                prefix.clone(),
                u32::MAX,
                None,
                None,
            ));
            let started: Box<dyn Query> = Box::new(PhrasePrefix::expanded_in(
                head,
                prefix,
                cap,
                None,
                Some(gram.grams),
            ));
            assert_eq!(
                scored(&gram.searcher, started.as_ref()),
                scored(&gram.searcher, expanded.as_ref()),
                "{words:?} {cap}"
            );
        }
    }

    #[test]
    fn a_prefix_read_from_one_gram_list_matches_its_merged_expansions() {
        let gram = &*GRAM;
        let main = || -> Box<dyn Query> {
            Box::new(TermQuery::new(
                Term::from_field_text(gram.text, "main"),
                IndexRecordOption::WithFreqs,
            ))
        };
        for word in ["s", "st", "stre", "m"] {
            let (head, prefix) = phrase(gram.text, &[word]);
            let expanded: Box<dyn Query> = Box::new(PhrasePrefix::expanded_in(
                head.clone(),
                prefix.clone(),
                2_000,
                None,
                None,
            ));
            let started: Box<dyn Query> = Box::new(PhrasePrefix::expanded_in(
                head,
                prefix,
                2_000,
                None,
                Some(gram.grams),
            ));
            let boosted = |query: &dyn Query| BoostQuery::new(query.box_clone(), 1.5);
            let expected = scored(&gram.searcher, &boosted(expanded.as_ref()));
            assert!(!expected.is_empty(), "{word}");
            assert_eq!(
                scored(&gram.searcher, &boosted(started.as_ref())),
                expected,
                "{word}"
            );
            let within = |query: &dyn Query| {
                BooleanQuery::new(vec![
                    (Occur::Must, main()),
                    (Occur::Must, query.box_clone()),
                ])
            };
            assert_eq!(
                scored(&gram.searcher, &within(started.as_ref())),
                scored(&gram.searcher, &within(expanded.as_ref())),
                "{word} after a word"
            );
        }
    }

    #[test]
    fn a_subset_field_completes_with_the_whole_fields_words() {
        let gram = &*GRAM;
        let subset = |query: Box<dyn Query>| -> Vec<DocAddress> {
            let mut docs = gram
                .searcher
                .search(query.as_ref(), &DocSetCollector)
                .unwrap()
                .into_iter()
                .collect::<Vec<_>>();
            docs.sort();
            docs
        };
        for words in [&["main", "s"][..], &["main", "st"], &["s"], &["main", "s1"]] {
            let (head, prefix) = phrase(gram.text, words);
            let whole = PhrasePrefix::expanded_in(head, prefix, u32::MAX, None, None);
            let in_subset = gram
                .searcher
                .search(&whole, &DocSetCollector)
                .unwrap()
                .into_iter()
                .filter(|address| address.doc_id % 3 == 0)
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>();
            let (head, prefix) = phrase(gram.subset, words);
            for (grams, cap) in [(None, u32::MAX), (Some(gram.subset_grams), CAP)] {
                let read = PhrasePrefix::expanded_in(
                    head.clone(),
                    prefix.clone(),
                    cap,
                    Some(gram.text),
                    grams,
                );
                assert_eq!(subset(Box::new(read)), in_subset, "{words:?}");
            }
        }
    }

    #[test]
    fn longer_head_scores_how_often_the_head_occurs() {
        let (searcher, text) = &*INDEX;
        let text = *text;
        let (_, ours) = queries(text, &["rue", "de", "la0007"]);
        let hits = scored(searcher, ours.as_ref());
        assert_eq!(hits.len(), 2);
        let (once, twice) = (f32::from_bits(hits[0].1), f32::from_bits(hits[1].1));
        assert!(twice > once, "{twice} after {once}");
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "assertion failed")]
    fn tantivy_asserts_when_postings_seek_backwards() {
        let (searcher, text) = &*INDEX;
        let mut postings = searcher
            .segment_reader(0)
            .inverted_index(*text)
            .unwrap()
            .read_postings(
                &Term::from_field_text(*text, "rue"),
                IndexRecordOption::Basic,
            )
            .unwrap()
            .unwrap();
        postings.advance();
        postings.advance();
        postings.seek(0);
    }
}
