use super::*;

impl TextSearcher {
    pub(super) fn fallback(
        &self,
        query_text: &str,
        context: &[ContextPart],
        filters: &Filters<'_>,
        focus: Option<[f64; 2]>,
        limit: usize,
        request: &Request,
    ) -> Result<Vec<TextSearchHit>> {
        request.begin_pipeline();
        let Readings {
            mut plans,
            text_count,
            ..
        } = readings(&self.queries(), query_text, context, Parses::All)?;
        plans.truncate(text_count);
        let query_words = QueryWords::new(query_text);
        let judging = self.judging();
        let placer = judging.placer();
        for plan in &plans {
            let known = self.queries().known_area_words(plan.locality_words())?;
            let areas = plan.area_plans(|part| self.queries().stated_names(part, &known));
            let spellings = self
                .queries()
                .spellings(areas.iter().map(|(area, _)| area))?;
            for (area, layers) in areas {
                let stated = placer.resolve(&area, filters.countries)?;
                let area = spelt(&self.queries(), &area, &spellings)?;
                for layer in layers {
                    crate::stop::check()?;
                    if !request.allows_search() {
                        return Ok(Vec::new());
                    }
                    let search = Search {
                        query_words: &query_words,
                        filters: Filters {
                            layer: Some(layer.as_str()),
                            ..*filters
                        },
                        focus,
                        limit,
                    };
                    let Judged {
                        mut hits,
                        contradicted,
                        ..
                    } = self.search_plan(
                        &area,
                        &stated,
                        Attempt::Scoped,
                        &search,
                        request,
                        &mut |_| Ok(true),
                    )?;
                    hits.extend(contradicted);
                    hits.truncate(limit);
                    if !hits.is_empty() {
                        for hit in &mut hits {
                            hit.fallback = true;
                            for part in plan.stated_parts() {
                                if let Some(slot) = part_of(&mut hit.matched, part) {
                                    slot.get_or_insert(PartMatch::Unmatched);
                                }
                            }
                        }
                        return Ok(hits);
                    }
                }
            }
        }
        Ok(Vec::new())
    }
}
