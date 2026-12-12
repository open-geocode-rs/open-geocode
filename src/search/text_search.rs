use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Retrieval {
    Structured,
    TextOnly,
}

impl TextSearcher {
    #[expect(
        clippy::too_many_arguments,
        reason = "the arguments are separate parts of one query"
    )]
    pub(super) fn search_variants(
        &self,
        query_text: &str,
        context: &[ContextPart],
        filters: &Filters<'_>,
        focus: Option<[f64; 2]>,
        limit: usize,
        parses: Parses,
        pooled: Option<&mut Vec<TextSearchHit>>,
        retrieval: Retrieval,
        forms: Vec<FormText>,
        request: &Request,
        mut accept: impl FnMut(&Offered<'_>) -> Result<bool>,
    ) -> Result<Variants> {
        #[cfg(test)]
        PIPELINE_ENTRIES.with(|entries| entries.set(entries.get() + 1));
        request.begin_pipeline();
        let Readings {
            plans,
            scores,
            pieces,
            nestings,
            explanation,
            text_count,
        } = readings(&self.queries(), query_text, context, parses)?;
        let Some(first_plan) = plans.first() else {
            return Err(Error::UnparsableQuery {
                query: query_text.to_string(),
            });
        };
        crate::stop::check()?;
        let numbered = Numbered::of(first_plan);
        let order = match (numbered, pieces.first()) {
            (Numbered::No, Some(best)) if !self.places => {
                self.name_order(query_text, best, filters, focus, request)?
            }
            _ => None,
        };
        let mut query_words = QueryWords::new(query_text);
        query_words
            .search
            .extend(context.iter().flat_map(|part| part.words.iter().cloned()));
        let search = Search {
            query_words: &query_words,
            filters: *filters,
            focus,
            limit,
        };
        let mut readings = plans
            .into_iter()
            .zip(scores)
            .zip(pieces)
            .zip(nestings)
            .map(|(((plan, score), pieces), nesting)| Reading {
                text: plan.text(),
                plan,
                score,
                pieces,
                nesting,
            })
            .collect::<Vec<_>>();
        let parsed = text_count.min(readings.len());
        let looked_up = readings.len();
        for index in 0..parsed {
            if let Some(plan) = trim_plan(&self.tagger, &readings[index].plan)
                && !readings[..parsed]
                    .iter()
                    .chain(&readings[looked_up..])
                    .any(|held| held.plan == plan)
            {
                readings.push(Reading {
                    text: plan.text(),
                    plan,
                    score: readings[index].score,
                    pieces: readings[index].pieces.clone(),
                    nesting: readings[index].nesting,
                });
            }
        }
        let formed = readings.len();
        let judging = self.judging();
        let placer = judging.placer();
        let mut stated = placer.resolve_readings(&readings, filters.countries)?;
        let mut pool = Pool::default();
        let mut settled = false;
        let mut waiting = Vec::new();
        if retrieval == Retrieval::Structured
            && let Some(structured) = &self.structured
        {
            settled = self.structured_search().structured_stage(
                &StructuredContext {
                    structured,
                    readings: &readings[..looked_up],
                    stated: &stated,
                    search: &search,
                    request,
                    from: 0,
                },
                &mut accept,
                &mut pool,
                &mut waiting,
            )?;
        }
        if !settled {
            self.retrieve_text(
                &mut readings,
                &stated,
                parsed,
                looked_up,
                &search,
                request,
                &mut accept,
                &mut pool,
            )?;
            if !pool.found_inside(&readings, readings.len()) {
                for (reading, hit, confirmed) in waiting {
                    pool.push(reading, hit, Pooled::Answer { confirmed });
                }
            }
            self.read_forms(
                FormRequest {
                    query_text,
                    context,
                    parses,
                    forms,
                    retrieval,
                    search: &search,
                    request,
                },
                &mut readings,
                &mut stated,
                &mut accept,
                &mut pool,
            )?;
            if let Some(explanation) = &explanation {
                self.explain(explanation, request, &mut pool)?;
            }
            if retrieval == Retrieval::Structured && !self.places {
                self.japanese_listing(
                    &JapaneseListing {
                        query: query_text,
                        readings: &readings,
                        stated: &stated,
                        filters,
                        request,
                    },
                    &mut pool,
                )?;
            }
        }
        pool.weigh(&readings);
        if let Some(pooled) = pooled {
            pooled.clear();
            for candidate in &pool.candidates {
                if !pooled
                    .iter()
                    .any(|held| held.record_id == candidate.hit.record_id)
                {
                    pooled.push(candidate.hit.clone());
                }
            }
        }
        let numbered_reading = readings
            .iter()
            .position(|reading| reading.plan.house_number.is_some())
            .filter(|_| numbered == Numbered::Yes);
        let mut answers = self.rank_pool(
            pool,
            &readings,
            &stated,
            numbered_reading.map(|at| &readings[at].plan),
            focus,
            request,
            limit,
        )?;
        for answer in &mut answers {
            let plan = &readings[usize::from(answer.hit.signals.reading)].plan;
            let stated = plan
                .context
                .iter()
                .map(|part| part.label)
                .collect::<Vec<_>>();
            unjudged_unmatched(&stated, &mut answer.hit.matched);
        }
        #[cfg(test)]
        FORM_ANSWERS.with(|forms| {
            forms.set(
                forms.get()
                    + answers
                        .iter()
                        .filter(|answer| usize::from(answer.hit.signals.reading) >= formed)
                        .count(),
            );
        });
        let query = answers
            .first()
            .map(|answer| usize::from(answer.hit.signals.reading))
            .filter(|&reading| reading < formed)
            .map_or(&readings[0], |reading| &readings[reading])
            .text
            .clone();
        Ok(Variants {
            query,
            answers,
            numbered,
            order,
            plans: readings.into_iter().map(|reading| reading.plan).collect(),
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the arguments are separate parts of one query"
    )]
    fn retrieve_text(
        &self,
        readings: &mut [Reading],
        stated: &[StatedPlaces],
        parsed: usize,
        looked_up: usize,
        search: &Search<'_>,
        request: &Request,
        accept: &mut impl FnMut(&Offered<'_>) -> Result<bool>,
        pool: &mut Pool,
    ) -> Result<()> {
        crate::stop::check()?;
        let spellings = self.queries().spellings(
            readings[..parsed]
                .iter()
                .chain(&readings[looked_up..])
                .map(|reading| &reading.plan),
        )?;
        let (searched, trimmed) = readings.split_at_mut(looked_up);
        for reading in searched[..parsed].iter_mut().chain(trimmed) {
            reading.plan = spelt(&self.queries(), &reading.plan, &spellings)?;
        }
        self.gather(readings, stated, 0..parsed, search, request, accept, pool)?;
        let judging = self.judging();
        let placer = judging.placer();
        let numbered = readings
            .iter()
            .find(|reading| reading.plan.house_number.is_some())
            .filter(|_| readings[0].plan.house_number.is_some())
            .map(|reading| &reading.plan);
        let mut found = false;
        for candidate in pool.found(readings) {
            if !candidate.hit.placement.is_outside()
                || placer.keeps_outside(
                    &stated[candidate.reading],
                    &candidate.hit,
                    numbered,
                    false,
                    request,
                )?
            {
                found = true;
                break;
            }
        }
        if !found {
            self.gather(
                readings,
                stated,
                looked_up..readings.len(),
                search,
                request,
                accept,
                pool,
            )?;
        }
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the arguments are separate parts of one query"
    )]
    pub(super) fn gather(
        &self,
        readings: &[Reading],
        stated: &[StatedPlaces],
        range: Range<usize>,
        search: &Search<'_>,
        request: &Request,
        accept: &mut impl FnMut(&Offered<'_>) -> Result<bool>,
        pool: &mut Pool,
    ) -> Result<()> {
        for index in range {
            let reading = &readings[index];
            if pool.found_inside(readings, index) {
                break;
            }
            for attempt in Attempt::ALL {
                if !attempt.searches(&reading.plan)
                    || (attempt == Attempt::Open && pool.found_inside(readings, index + 1))
                {
                    continue;
                }
                let variants = std::iter::successors(Some(reading.plan.clone()), |plan| {
                    plan.with_base_house_number()
                });
                for (variant, plan) in variants.enumerate() {
                    crate::stop::check()?;
                    if !request.allows_search() {
                        return Ok(());
                    }
                    let Judged {
                        mut hits,
                        mut contradicted,
                        mut outside,
                        ..
                    } = self.search_plan(
                        &plan,
                        &stated[index],
                        attempt,
                        search,
                        request,
                        &mut *accept,
                    )?;
                    if variant > 0 {
                        for hit in hits.iter_mut().chain(&mut contradicted).chain(&mut outside) {
                            let number = &mut hit.matched.housenumber;
                            *number = number.map(|part| part.max(PartMatch::Partial));
                        }
                    }
                    let found = hits.iter().any(|hit| hit.signals.house_level);
                    for hit in hits {
                        let confirmed = !plan.postcode_may_be_house_number()
                            || hit.features.postcode != Agreement::Unknown;
                        pool.push(index, hit, Pooled::Answer { confirmed });
                    }
                    for hit in contradicted {
                        pool.push(index, hit, Pooled::Contradicted);
                    }
                    for hit in outside {
                        pool.push(index, hit, Pooled::Outside);
                    }
                    if found {
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    fn explain(&self, explanation: &Explanation, request: &Request, pool: &mut Pool) -> Result<()> {
        let mut explained = HashMap::<RowIndex, Option<f32>>::new();
        for candidate in &mut pool.candidates {
            crate::stop::check()?;
            let record_id = candidate.hit.record_id;
            let joint = if let Some(joint) = explained.get(&record_id) {
                *joint
            } else {
                if explained.len() >= MAX_EXPLAINED {
                    continue;
                }
                let parts = self.judging().parts(&candidate.hit, request)?;
                let joint = joint_score(&self.tagger, explanation, &parts);
                explained.insert(record_id, joint);
                joint
            };
            candidate.hit.signals.explained = joint.map(|joint| joint - explanation.best);
        }
        Ok(())
    }

    pub(super) fn search_plan(
        &self,
        plan: &QueryPlan,
        stated: &StatedPlaces,
        attempt: Attempt,
        search: &Search<'_>,
        request: &Request,
        accept: &mut impl FnMut(&Offered<'_>) -> Result<bool>,
    ) -> Result<Judged> {
        let Search {
            query_words,
            ref filters,
            focus,
            limit,
        } = *search;
        #[cfg(test)]
        TEXT_SEARCHES.with(|searches| searches.set(searches.get() + 1));
        let pass = attempt.pass();
        let ranking = plan_ranking(plan, query_words, focus, stated.postcode.clone());
        let areas = AreaWords {
            known: self.queries().known_area_words(plan.locality_words())?,
            postcodes: self.postcodes().postcode_weights(&plan.area_terms())?,
            stand_ins: self.queries().stand_in_weights(plan)?,
            postal: stated
                .town
                .as_ref()
                .filter(|town| town.postal)
                .map(|_| stated.postcode.exact.clone()),
        };
        let judging = self.judging();
        let placer = judging.placer();
        let outside_of = |hit: &TextSearchHit| -> Result<bool> {
            Ok(placer.judge(stated, hit, request)?.placement.is_outside())
        };
        let query = self.queries().build_query(plan, pass, filters, &areas)?;
        let mut range_seeds = Vec::new();
        let mut outside = Vec::new();
        let can_estimate = attempt == Attempt::Scoped
            && plan.house_number.is_some()
            && plan.unit.is_none()
            && !self.pack.tiger_ranges.is_empty();
        let mut candidates =
            self.documents()
                .ranked_hits(&query, &ranking, limit, request, &mut |hit| {
                    if !filters.admit(hit) {
                        return Ok(false);
                    }
                    if outside_of(hit)? {
                        if outside.len() < limit
                            && accept(&Offered {
                                request,
                                plan,
                                stated,
                                hit,
                            })?
                        {
                            outside.push(hit.clone());
                        }
                        return Ok(false);
                    }
                    if accept(&Offered {
                        request,
                        plan,
                        stated,
                        hit,
                    })? {
                        return Ok(true);
                    }
                    if can_estimate
                        && hit.record.layer == Layer::Street.as_str()
                        && range_seeds.len() < limit
                    {
                        range_seeds.push(hit.clone());
                    }
                    Ok(false)
                })?;
        let mut keep = |hit: &TextSearchHit| -> Result<bool> {
            Ok(filters.admit(hit)
                && !outside_of(hit)?
                && accept(&Offered {
                    request,
                    plan,
                    stated,
                    hit,
                })?)
        };
        let estimated = attempt == Attempt::Scoped
            && plan.house_number.is_some()
            && !candidates.iter().any(|hit| hit.signals.house_level)
            && filters
                .named_layer()
                .is_none_or(|layer| layer == Layer::Address.as_str());
        if estimated {
            let neighbouring = self
                .place_between_neighbours(plan, pass, &ranking, &areas, filters)?
                .map_or(Ok(None), |hit| {
                    keep(&hit).map(|allowed| allowed.then_some(hit))
                })?;
            if let Some(hit) = neighbouring {
                candidates.insert(0, hit);
            } else if !self.pack.tiger_ranges.is_empty() && plan.unit.is_none() {
                let mut unique = None;
                for street in candidates.iter().chain(&range_seeds) {
                    if let Some(hit) = self
                        .documents()
                        .estimator()
                        .tiger_estimate(street, &ranking)?
                        && keep(&hit)?
                    {
                        if unique.is_some() {
                            unique = None;
                            break;
                        }
                        unique = Some(hit);
                    }
                }
                if let Some(hit) = unique {
                    candidates.insert(0, hit);
                }
            }
        }
        candidates.extend(outside);
        judging.judged(plan, attempt, &ranking, stated, candidates, request, limit)
    }
}
