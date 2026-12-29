use super::*;

impl TextSearcher {
    #[expect(
        clippy::too_many_arguments,
        reason = "the arguments are separate parts of one query"
    )]
    pub(super) fn with_fallback(
        &self,
        hits: Vec<TextSearchHit>,
        query_text: &str,
        context: &[ContextPart],
        filters: &Filters<'_>,
        focus: Option<[f64; 2]>,
        limit: usize,
        request: &Request,
    ) -> Result<Vec<TextSearchHit>> {
        if filters.layer.is_some() || !hits.iter().all(|hit| hit.placement.is_outside()) {
            return Ok(hits);
        }
        let written = self.fallback(query_text, context, filters, focus, limit, request)?;
        let taken = written
            .iter()
            .map(|hit| hit.record_id)
            .collect::<HashSet<_>>();
        let (mut found, rest): (Vec<_>, Vec<_>) = hits
            .into_iter()
            .filter(|hit| !taken.contains(&hit.record_id))
            .partition(|hit| {
                hit.matched.housenumber == Some(PartMatch::Matched)
                    && hit.matched.street == Some(PartMatch::Matched)
            });
        found.extend(written);
        found.extend(rest);
        Ok(found)
    }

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
        let parsed = readings(&self.queries(), query_text, context, Parses::All, request)?;
        let count = parsed.text_count;
        let readings = parsed.into_readings();
        let query_words = QueryWords::new(query_text);
        let judging = self.judging();
        let placer = judging.placer();
        for reading in readings.iter().take(count) {
            let plan = &reading.plan;
            let stated = placer.resolve_reading(reading, filters.countries)?;
            let known = self.queries().known_area_words(plan.locality_words())?;
            let mut areas = plan.area_plans(|part| self.queries().stated_names(part, &known));
            if plan.house_number.is_some()
                && stated
                    .town
                    .as_ref()
                    .is_some_and(|town| !town.ids.is_empty())
            {
                areas.sort_by_key(|(area, _)| area.subject_part.0 != Some(Label::Locality));
            }
            let spellings = self
                .queries()
                .spellings(areas.iter().map(|(area, _)| area))?;
            for (area, layers) in areas {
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
                        limit: limit.max(CHOOSER_HITS + 1),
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
