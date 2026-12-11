use super::*;

pub(super) struct Documents<'a> {
    pub(super) queries: queries::Queries<'a>,
    pub(super) pack: &'a Arc<pack::Reader>,
    pub(super) columns: &'a HashMap<SegmentId, SegmentColumns>,
    pub(super) spatial: &'a spatial_index::Reader,
    pub(super) segments: &'a [(SegmentId, DocId, DocId)],
}

impl<'a> Documents<'a> {
    pub(super) fn doc_address(&self, doc: DocId) -> Option<DocAddress> {
        let ord = self.segments.iter().position(|(_, _, end)| doc < *end)?;
        Some(DocAddress::new(ord as u32, doc - self.segments[ord].1))
    }

    pub(super) fn numbered_docs(
        &self,
        searcher: &Searcher,
        docs: &[DocId],
        number: &HouseNumber,
        unit: Option<&str>,
    ) -> Result<Vec<(DocId, bool)>> {
        let mut docs = docs.to_vec();
        docs.sort_unstable();
        docs.dedup();
        let mut terms = number.forms.terms().cloned().collect::<Vec<_>>();
        terms.extend(unit.map(|unit| number.flat_text(unit)));
        let plain = number.plain().map(u64::from);
        let mut numbered = Vec::new();
        for (ord, &(_, base, end)) in self.segments.iter().enumerate() {
            let local = segment_docs(&docs, base, end);
            if local.is_empty() {
                continue;
            }
            let ord = ord as u32;
            let segment = searcher.segment_reader(ord);
            let columns = segment_columns(self.columns, searcher, ord)?;
            let index = segment.inverted_index(self.queries.fields.address_number)?;
            let mut postings = Vec::new();
            for text in &terms {
                let term = Term::from_field_text(self.queries.fields.address_number, text);
                if let Some(found) = index.read_postings(&term, IndexRecordOption::Basic)? {
                    postings.push(found);
                }
            }
            for doc in local {
                let mut stated = false;
                for found in &mut postings {
                    if found.doc() < doc {
                        found.seek(doc);
                    }
                    stated |= found.doc() == doc;
                }
                let ranged = plain.is_some_and(|number| {
                    columns
                        .interpolation_start
                        .first(doc)
                        .is_some_and(|start| start <= number)
                        && columns
                            .interpolation_end
                            .first(doc)
                            .is_some_and(|end| number <= end)
                });
                if stated || ranged {
                    numbered.push((base + doc, stated));
                }
            }
        }
        Ok(numbered)
    }

    pub(super) fn doc_columns(&self, doc: DocId) -> Option<(&'a SegmentColumns, DocId)> {
        let &(segment, base, _) = self.segments.iter().find(|(_, _, end)| doc < *end)?;
        Some((self.columns.get(&segment)?, doc - base))
    }

    pub(super) fn doc_layer(&self, doc: DocId) -> Option<u8> {
        let (columns, doc) = self.doc_columns(doc)?;
        let record_id = columns.record_id.first(doc)?;
        let layer = self.pack.records().header(record_id).ok()?.layer;
        Some(structured_layer(layer))
    }

    pub(super) fn doc_point(&self, doc: DocId) -> Option<[i32; 2]> {
        let (columns, doc) = self.doc_columns(doc)?;
        Some(extent_middle(columns.extent.extent(doc)?)).filter(|point| *point != [0, 0])
    }

    #[inline]
    pub(super) fn doc_cell(&self, doc: DocId) -> u32 {
        let [lon, lat] = self.doc_point(doc).unwrap_or([0, 0]);
        structured::cell(lon, lat)
    }

    pub(super) fn doc_postcodes(&self, doc: DocId) -> (String, String) {
        let Some((columns, doc)) = self.doc_columns(doc) else {
            return (String::new(), String::new());
        };
        let first = |column: &Option<StrColumn>| {
            let mut text = String::new();
            if let Some(column) = column
                && let Some(ord) = column.term_ords(doc).next()
                && column.ord_to_str(ord, &mut text).is_err()
            {
                text.clear();
            }
            text
        };
        (first(&columns.rank_postcode), first(&columns.area_postcode))
    }

    pub(super) fn structured_segments(&self) -> Vec<(String, u32)> {
        self.segments
            .iter()
            .map(|(segment, base, end)| (segment.uuid_string(), end - base))
            .collect()
    }
}
