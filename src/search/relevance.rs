use super::*;

impl TextSearchHit {
    pub(super) fn linkage(&self) -> QueryMatch {
        if self.matched.is_empty() {
            self.features.matched
        } else {
            self.matched
        }
    }
}

impl QueryMatch {
    fn confirmed(self) -> Option<Score> {
        let fields = [
            self.housenumber,
            self.street,
            self.unit,
            self.locality,
            self.region,
            self.postcode,
            self.country,
        ];
        let mut stated = 0u8;
        let mut confirmed = 0u8;
        for part in fields.into_iter().flatten() {
            stated += 1;
            confirmed += u8::from(part == PartMatch::Matched);
        }
        (stated > 0).then(|| Score::from(confirmed) / Score::from(stated))
    }

    fn addresses(self) -> bool {
        self.housenumber.is_some() || self.street.is_some() || self.unit.is_some()
    }
}

impl TextSearcher {
    pub(crate) fn score_text(&self, query: &str, hits: &mut [TextSearchHit]) -> Result<()> {
        self.score_results(query, &[], false, hits)
    }

    pub(super) fn score_results(
        &self,
        query: &str,
        fields: &[ContextPart],
        typing: bool,
        hits: &mut [TextSearchHit],
    ) -> Result<()> {
        let words = Tokens::new(query).words;
        let mut areas = HashMap::new();
        for hit in hits {
            let mut matched = hit.linkage();
            for field in fields {
                if let Some(slot) = part_of(&mut matched, field.label) {
                    slot.get_or_insert(PartMatch::Unmatched);
                }
            }
            hit.score = if matched.addresses()
                && matches!(
                    Layer::parse(&hit.record.layer),
                    Some(Layer::Address | Layer::Street | Layer::Interpolation)
                ) {
                matched.confirmed().unwrap_or_default()
            } else {
                let mut names = label_words(&hit.record);
                names.extend(answer::own_codes(&self.pack, hit.record_id));
                let mut covered = covered_words(&words, &names, typing);
                if covered < words.len() {
                    for id in self.areas_holding(hit.record_id)? {
                        if let std::collections::hash_map::Entry::Vacant(entry) = areas.entry(id) {
                            let mut terms = answer::own_codes(&self.pack, id);
                            if let Some(record) = self.pack.context_record(id)? {
                                terms.extend(Tokens::new(&record.name).words);
                            }
                            entry.insert(terms);
                        }
                        names.extend_from_slice(&areas[&id]);
                    }
                    covered = covered_words(&words, &names, typing);
                }
                let missing = fields
                    .iter()
                    .filter(|part| {
                        part_of(&mut matched, part.label)
                            .is_some_and(|slot| *slot != Some(PartMatch::Matched))
                    })
                    .count();
                let total = words.len() + fields.len();
                if total == 0 {
                    0.0
                } else {
                    (covered + fields.len() - missing) as Score / total as Score
                }
            };
        }
        Ok(())
    }
}

fn covered_words(query: &[String], names: &[String], typing: bool) -> usize {
    let mut left = names.iter().collect::<Vec<_>>();
    query
        .iter()
        .enumerate()
        .filter(|(i, word)| {
            let last = typing && *i + 1 == query.len();
            left.iter()
                .position(|name| types_word(word, name, last))
                .map(|at| left.swap_remove(at))
                .is_some()
        })
        .count()
}
