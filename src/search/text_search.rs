use super::*;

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
        structured_limit: Option<usize>,
        mut accept: impl FnMut(&Session, &QueryPlan, &QueryPostcode, &TextSearchHit) -> Result<bool>,
    ) -> Result<Variants> {
        let session = Session::new(self.budget);
        let Readings {
            plans,
            scores,
            pieces,
            explanation,
            text_count,
        } = readings(&self.queries(), query_text, context, parses)?;
        let Some(first_plan) = plans.first() else {
            return Err(Error::UnparsableQuery {
                query: query_text.to_string(),
            });
        };
        crate::stop::check()?;
        let unanswered = Answer {
            text: first_plan.text(),
            plan: first_plan.clone(),
            hits: Vec::new(),
        };
        let numbered = Numbered::of(first_plan);
        let named = choose::Named::of(first_plan);
        let order = match (numbered, pieces.first()) {
            (Numbered::No, Some(best)) if !self.places => {
                self.name_order(query_text, best, filters, focus)?
            }
            _ => None,
        };
        let finish = |Answer {
                          text,
                          plan,
                          mut hits,
                      }: Answer,
                      order: Option<names::NameOrder>| {
            let stated = plan
                .context
                .iter()
                .map(|part| part.label)
                .collect::<Vec<_>>();
            for hit in &mut hits {
                unjudged_unmatched(&stated, &mut hit.matched);
            }
            Variants {
                query: text,
                hits,
                numbered,
                order,
                named,
                countries: self.judging().stated_places(&plan.context).countries,
            }
        };
        let placed = self
            .queries()
            .known_area_words(first_plan.locality_words())?;
        let mut query_words = QueryWords::new(query_text);
        query_words
            .search
            .extend(context.iter().flat_map(|part| part.words.iter().cloned()));
        let search = Search {
            placed: &placed,
            query_words: &query_words,
            filters: *filters,
            focus,
            limit,
        };
        let mut readings = plans
            .into_iter()
            .zip(scores)
            .zip(pieces)
            .map(|((plan, score), pieces)| Reading {
                text: plan.text(),
                plan,
                score,
                pieces,
            })
            .collect::<Vec<_>>();
        let extra = readings.split_off(text_count.min(readings.len()));
        let parsed = readings.len();
        for index in 0..parsed {
            if let Some(plan) = trim_plan(&self.tagger, &readings[index].plan)
                && !readings.iter().any(|held| held.plan == plan)
            {
                readings.push(Reading {
                    text: plan.text(),
                    plan,
                    score: readings[index].score,
                    pieces: readings[index].pieces.clone(),
                });
            }
        }
        let mut first = None;
        let mut declined = None;
        if let Some(wanted) = structured_limit
            && let Some(structured) = &self.structured
        {
            let structured_readings = readings[..parsed]
                .iter()
                .cloned()
                .chain(extra)
                .collect::<Vec<_>>();
            let start = Instant::now();
            let cx = StructuredContext {
                structured,
                readings: &structured_readings,
                parsed: structured_readings.len(),
                search: &search,
                session: &session,
                explanation: explanation.as_ref(),
                probabilities: explanation
                    .as_ref()
                    .map(|explanation| self.tagger.place_probabilities(explanation))
                    .unwrap_or_default(),
            };
            let answer =
                self.structured_search()
                    .structured_stage(&cx, &mut accept, &mut declined)?;
            let spent = start.elapsed();
            let settles = match (&answer, &order) {
                (Some(answer), Some(order)) => self.answers_first(order, &answer.hits)?,
                _ => true,
            };
            match answer {
                Some(answer) if answer.hits.len() >= wanted && settles => {
                    return Ok(finish(answer, order));
                }
                Some(answer) => first = Some(answer),
                None => {}
            }
            session.extend(spent);
        }
        crate::stop::check()?;
        let spellings = self
            .queries()
            .spellings(readings.iter().map(|reading| &reading.plan))?;
        for reading in &mut readings {
            reading.plan = spelt(&self.queries(), &reading.plan, &spellings)?;
        }
        let mut pool = Pool::default();
        self.gather(
            &readings,
            0..parsed,
            &search,
            &session,
            &mut accept,
            &mut pool,
        )?;
        if !pool.answers() {
            self.gather(
                &readings,
                parsed..readings.len(),
                &search,
                &session,
                &mut accept,
                &mut pool,
            )?;
        }
        if let Some(explanation) = &explanation {
            self.explain(explanation, &session, &mut pool)?;
        }
        pool.weigh(&readings);
        if let Some(structured) = &self.structured {
            named::pool_named(&self.tagger, structured, &readings, &mut pool);
        }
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
        let pooled = match self.ranker.as_ref().filter(|_| numbered == Numbered::Yes) {
            Some(ranker) => pool.ranked(ranker, &readings, limit),
            None => pool.chosen(&readings, limit),
        }
        .unwrap_or(unanswered);
        if pooled.hits.is_empty()
            && first.is_none()
            && let Some(declined) = declined
        {
            let (hits, _) = self.structured_search().structured_judged(
                &declined.plan,
                declined.hits,
                &search,
                &session,
            )?;
            return Ok(finish(Answer { hits, ..declined }, order));
        }
        Ok(finish(
            match first {
                Some(mut first) => {
                    for hit in pooled.hits {
                        push_new_record(&mut first.hits, hit);
                    }
                    first.hits.truncate(limit);
                    first
                }
                None => pooled,
            },
            order,
        ))
    }

    fn gather(
        &self,
        readings: &[Reading],
        range: Range<usize>,
        search: &Search<'_>,
        session: &Session,
        accept: &mut impl FnMut(&Session, &QueryPlan, &QueryPostcode, &TextSearchHit) -> Result<bool>,
        pool: &mut Pool,
    ) -> Result<()> {
        let mut best = None::<Evidence>;
        for index in range {
            let reading = &readings[index];
            if best.is_some_and(|held| !held.open()) {
                break;
            }
            for attempt in Attempt::ALL {
                if !attempt.searches(&reading.plan) {
                    continue;
                }
                let variants = std::iter::successors(Some(reading.plan.clone()), |plan| {
                    plan.with_base_house_number()
                });
                for (variant, plan) in variants.enumerate() {
                    if best.is_some_and(|held| !held.beaten_by(attempt.best_pass())) {
                        break;
                    }
                    crate::stop::check()?;
                    if !session.allows_search() {
                        return Ok(());
                    }
                    let Judged {
                        mut hits,
                        mut contradicted,
                    } = self.search_plan(&plan, attempt, search, session, &mut *accept)?;
                    if variant > 0 {
                        for hit in hits.iter_mut().chain(&mut contradicted) {
                            let number = &mut hit.matched.housenumber;
                            *number = number.map(|part| part.max(PartMatch::Partial));
                        }
                    }
                    let found = hits.iter().any(|hit| hit.signals.house_level);
                    for hit in hits {
                        let confirmed = !plan.postcode_may_be_house_number()
                            || hit.features.postcode != Agreement::Unknown;
                        let evidence = Evidence {
                            edits: hit.features.edits,
                            pass: hit.features.pass,
                            confirmed,
                            score: reading.score,
                        };
                        if best.is_none_or(|held| evidence.outweighs(held)) {
                            best = Some(evidence);
                        }
                        pool.push(index, hit, confirmed, false);
                    }
                    for hit in contradicted {
                        pool.push(index, hit, false, true);
                    }
                    if found {
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    fn explain(&self, explanation: &Explanation, session: &Session, pool: &mut Pool) -> Result<()> {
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
                let parts = self.judging().parts(&candidate.hit, session)?;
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
        attempt: Attempt,
        search: &Search<'_>,
        session: &Session,
        accept: &mut impl FnMut(&Session, &QueryPlan, &QueryPostcode, &TextSearchHit) -> Result<bool>,
    ) -> Result<Judged> {
        let Search {
            placed,
            query_words,
            ref filters,
            focus,
            limit,
        } = *search;
        let pass = attempt.pass();
        let ranking = plan_ranking(
            plan,
            query_words,
            focus,
            self.postcodes().query_postcode(plan)?,
        );
        let postcode =
            (!ranking.postcode.forms.is_empty()).then_some(ranking.postcode.exact.as_str());
        let (known, localities_stated) = self.judging().localities_stated(plan, postcode)?;
        let areas = AreaWords {
            known,
            postcodes: self.postcodes().postcode_weights(&plan.area_terms())?,
            stand_ins: self.queries().stand_in_weights(plan)?,
        };
        let stated = if pass.requires_locality() {
            Vec::new()
        } else {
            localities_stated.iter().flatten().cloned().collect()
        };
        let checks = self.judging().plan_checks(plan, placed, stated)?;
        let filters = checks.filters(filters);
        let checked = |hit: &TextSearchHit| {
            self.judging()
                .kept(&checks, &filters, hit, &ranking.postcode, session)
        };
        let query = self.queries().build_query(plan, pass, &filters, &areas)?;
        let mut range_seeds = Vec::new();
        let can_estimate = attempt == Attempt::Scoped
            && plan.house_number.is_some()
            && plan.unit.is_none()
            && !self.pack.tiger_ranges.is_empty();
        let mut candidates = self
            .documents()
            .ranked_hits(&query, &ranking, limit, &mut |hit| {
                if !checked(hit)? {
                    return Ok(false);
                }
                if accept(session, plan, &ranking.postcode, hit)? {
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
            Ok(checked(hit)? && accept(session, plan, &ranking.postcode, hit)?)
        };
        let estimated = attempt == Attempt::Scoped
            && plan.house_number.is_some()
            && !candidates.iter().any(|hit| hit.signals.house_level)
            && filters
                .named_layer()
                .is_none_or(|layer| layer == Layer::Address.as_str());
        if estimated {
            let neighbouring = self
                .place_between_neighbours(plan, pass, &ranking, &areas, &filters)?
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
        self.judging().judged(
            plan,
            attempt,
            &ranking,
            &localities_stated,
            &checks.places,
            candidates,
            session,
            limit,
        )
    }
}
