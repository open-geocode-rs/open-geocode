use super::*;

pub(super) struct StructuredSearch<'a> {
    pub(super) documents: documents::Documents<'a>,
    pub(super) judging: judging::Judging<'a>,
}

impl StructuredSearch<'_> {
    pub(super) fn structured_stage(
        &self,
        cx: &StructuredContext<'_, '_>,
        accept: &mut impl FnMut(&Session, &QueryPlan, &QueryPostcode, &TextSearchHit) -> Result<bool>,
        declined: &mut Option<(Answer, StatedPlaces)>,
        outside: &mut Vec<(usize, TextSearchHit)>,
    ) -> Result<Option<Answer>> {
        let streets = cx.readings[..cx.parsed]
            .iter()
            .enumerate()
            .filter(|(_, reading)| !reading.plan.subject.is_empty())
            .collect::<Vec<_>>();
        let numbered = streets
            .iter()
            .filter(|(_, reading)| reading.plan.house_number.is_some())
            .copied()
            .collect::<Vec<_>>();
        let Some(explanation) = cx.explanation else {
            return Ok(None);
        };
        let (readings, numbers) = if numbered.is_empty() {
            (streets, false)
        } else {
            (numbered, true)
        };
        let (mut found, candidates) = if readings.is_empty() {
            (Vec::new(), 0)
        } else {
            self.structured_found(cx, &readings, numbers, accept)?
        };
        named::structured_named(
            self.documents.queries.tagger,
            cx.structured,
            cx.readings,
            &mut found,
        );
        if found.is_empty() {
            let all = cx.readings[..cx.parsed]
                .iter()
                .enumerate()
                .collect::<Vec<_>>();
            found = self.structured_areas(cx, &all)?;
            named::structured_named(
                self.documents.queries.tagger,
                cx.structured,
                cx.readings,
                &mut found,
            );
        }
        let Some(explained) = self.structured_explained(cx, explanation, found)? else {
            return Ok(None);
        };
        let best = &explained.scored[0];
        let margin = best.score - explained.second;
        #[cfg(test)]
        LAST_STRUCTURED.with(|last| last.set(false));
        let features = structured_features(
            best.found.form,
            best.found.lever,
            best.gap,
            margin,
            best.found.support,
            best.found.reading,
            explained.spots,
            candidates,
        );
        let form = best.found.form;
        if form == FORM_STREET && (best.found.support == 0 || margin <= 0.0)
            || form < STRUCTURED_MIN_FORM && form != FORM_STREET
        {
            return Ok(None);
        }
        let found_reading = best.found.reading;
        let reading = &cx.readings[found_reading];
        let hits_of = |explained: StructuredExplained| {
            explained
                .scored
                .into_iter()
                .map(|scored| scored.found.hit)
                .take(cx.search.limit)
                .collect::<Vec<_>>()
        };
        let stated = self
            .judging
            .placer()
            .resolve_reading(reading, cx.search.filters.countries)?;
        let decline = |hits: Vec<TextSearchHit>| Some((Answer::of(reading, hits), stated.clone()));
        let lone_name = reading.plan.context.is_empty()
            && !reading.plan.subject.iter().any(|word| {
                self.documents
                    .queries
                    .tagger
                    .dictionaries()
                    .describes_street(&word.text)
            });
        if logistic(&P_STRUCTURED, &features) - logistic(&P_TEXT, &features) < STRUCTURED_DELTA
            || form == FORM_STREET && lone_name
        {
            *declined = decline(hits_of(explained));
            return Ok(None);
        }
        let (hits, towns_known) = self.structured_judged(
            &reading.plan,
            &stated,
            hits_of(explained),
            cx.search,
            cx.session,
        )?;
        let (spilled, hits): (Vec<_>, Vec<_>) =
            hits.into_iter().partition(|hit| hit.placement.is_outside());
        outside.extend(spilled.into_iter().map(|hit| (found_reading, hit)));
        if hits.is_empty() {
            return Ok(None);
        }
        if !self.verified(&hits[0], towns_known, cx) {
            if Self::in_stated_towns(&hits[0], towns_known) {
                *declined = decline(hits);
            }
            return Ok(None);
        }
        #[cfg(test)]
        LAST_STRUCTURED.with(|last| last.set(true));
        Ok(Some(Answer::of(reading, hits)))
    }

    pub(super) fn structured_judged(
        &self,
        plan: &QueryPlan,
        stated: &StatedPlaces,
        hits: Vec<TextSearchHit>,
        search: &Search<'_>,
        session: &Session,
    ) -> Result<(Vec<TextSearchHit>, bool)> {
        let towns_known = stated.town.is_some()
            || !plan
                .context
                .iter()
                .any(|part| part.label == Label::Locality);
        let ranking = plan_ranking(
            plan,
            search.query_words,
            search.focus,
            stated.postcode.clone(),
        );
        let order = hits.iter().map(|hit| hit.record_id).collect::<Vec<_>>();
        let Judged {
            hits: kept,
            contradicted,
            outside,
        } = self.judging.judged(
            plan,
            Attempt::Scoped,
            &ranking,
            stated,
            hits,
            session,
            usize::MAX,
        )?;
        let mut hits = kept
            .into_iter()
            .chain(contradicted)
            .chain(outside)
            .collect::<Vec<_>>();
        hits.sort_by_key(|hit| order.iter().position(|id| *id == hit.record_id));
        Ok((hits, towns_known))
    }

    pub(super) fn structured_areas(
        &self,
        cx: &StructuredContext<'_, '_>,
        readings: &[(usize, &Reading)],
    ) -> Result<Vec<StructuredFound>> {
        let dictionaries = self.documents.queries.tagger.dictionaries();
        let mut found = Vec::new();
        for &(index, reading) in readings {
            let mut parts = Vec::<(Label, Vec<RowIndex>)>::new();
            for part in &reading.plan.context {
                let Some(key) = lattice::dictionary_key(&part.words.join(" ")) else {
                    continue;
                };
                let ids = match part.label {
                    Label::Postcode => match compact_postcode(&part.words.join(" ")) {
                        Some(postcode) => self
                            .judging
                            .postcodes
                            .postcode_records(&[postcode], AREA_ANSWERS)?,
                        None => Vec::new(),
                    },
                    Label::Locality => dictionaries
                        .areas(&key)
                        .into_iter()
                        .map(RowIndex::from)
                        .collect(),
                    Label::Region => dictionaries
                        .regions(&key)
                        .into_iter()
                        .chain(dictionaries.areas(&key))
                        .map(RowIndex::from)
                        .collect(),
                    _ => continue,
                };
                if !ids.is_empty() {
                    parts.push((part.label, ids));
                }
            }
            for finest in [Label::Postcode, Label::Locality, Label::Region] {
                let Some(at) = parts.iter().position(|(label, _)| *label == finest) else {
                    continue;
                };
                let mut kept = Vec::new();
                for &id in &parts[at].1 {
                    let mut nests = true;
                    for (other, (label, ids)) in parts.iter().enumerate() {
                        if other == at || *label == Label::Postcode {
                            continue;
                        }
                        let holds = match finest {
                            Label::Postcode => self.postcode_in(id, ids)?,
                            _ => dictionaries.nest(
                                &[u32::try_from(id).unwrap_or(u32::MAX)],
                                &ids.iter()
                                    .filter_map(|id| u32::try_from(*id).ok())
                                    .collect::<Vec<_>>(),
                            ),
                        };
                        nests &= holds;
                    }
                    if nests {
                        kept.push(id);
                    }
                }
                if finest == Label::Postcode
                    && !kept.is_empty()
                    && let Some(street) = self.street_in_postcode(cx, reading, index)?
                {
                    found.push(street);
                    break;
                }
                for id in kept.into_iter().take(AREA_ANSWERS) {
                    let record = self.documents.pack.record_summary(id)?;
                    let Some(point) = record.point else {
                        continue;
                    };
                    let form = match Layer::parse(&record.layer) {
                        Some(Layer::Postcode) => FORM_POSTCODE,
                        Some(Layer::Region | Layer::Country) => FORM_REGION,
                        _ => FORM_TOWN,
                    };
                    let hit = TextSearchHit::of_record(id, record);
                    if !cx.search.filters.admit(&hit) {
                        continue;
                    }
                    found.push(StructuredFound {
                        hit,
                        point: [point.lon, point.lat],
                        support: 1000 * (parts.len() - 1),
                        form,
                        reading: index,
                        entry: "area",
                        lever: LEVER_T,
                    });
                }
                break;
            }
        }
        if found.iter().any(|found| found.entry == "postcode-street") {
            found.retain(|found| found.entry == "postcode-street");
        }
        Ok(found)
    }

    pub(super) fn street_in_postcode(
        &self,
        cx: &StructuredContext<'_, '_>,
        reading: &Reading,
        index: usize,
    ) -> Result<Option<StructuredFound>> {
        let structured = cx.structured;
        let plan = &reading.plan;
        let words = plan.subject_texts();
        let Some(key) = street_keys_of_context(self.documents.queries.tagger, &words)
            .into_iter()
            .next()
        else {
            return Ok(None);
        };
        let query = key.split_whitespace().collect::<Vec<_>>();
        let countries = self.structured_countries(plan, &cx.search.filters);
        let mut cells = Vec::new();
        for part in plan
            .context
            .iter()
            .filter(|part| part.label == Label::Postcode)
        {
            let Some(postcode) = compact_postcode(&part.words.join(" ")) else {
                continue;
            };
            for place in structured.places(&postcode, &countries, false) {
                cells.extend(structured.place_cells(&place));
            }
        }
        cells.sort_unstable();
        cells.dedup();
        if cells.is_empty() || cells.len() > MATCH_CELLS {
            return Ok(None);
        }
        let place_words = context_words(plan);
        let mut names = structured
            .streets_in(&cells, &countries)
            .into_iter()
            .filter_map(|name| {
                let describes = |word: &str| {
                    self.documents
                        .queries
                        .tagger
                        .dictionaries()
                        .describes_street(word)
                };
                Some((
                    street_words_match(&query, &name, describes)
                        .or_else(|| street_named_in(&query, &name, describes, &place_words))?,
                    name,
                ))
            })
            .collect::<Vec<_>>();
        names.sort_by(|left, right| right.0.cmp(&left.0).then(left.1.cmp(&right.1)));
        let searcher = self.documents.queries.reader.searcher();
        for (_, name) in names.into_iter().take(MATCHED_STREETS) {
            let mut docs = Vec::new();
            for list in structured.street_lists(&name, &countries) {
                for &cell in &cells {
                    let (from, to) = structured
                        .list_range(&list, cell, cell, &|doc| self.documents.doc_cell(doc));
                    docs.extend((from..to).map(|at| structured.list_doc(&list, at)));
                }
            }
            if docs.is_empty() {
                continue;
            }
            let numbered = match plan.house_number {
                Some(_) => self.number_forms(&searcher, &docs, plan, None)?,
                None => Vec::new(),
            };
            let (doc, form) = match numbered.iter().max_by_key(|(_, form, _)| *form) {
                Some(&(doc, form, _)) => (doc, form),
                None => (docs[0], FORM_STREET),
            };
            let Some(address) = self.documents.doc_address(doc) else {
                continue;
            };
            let street_plan = QueryPlan {
                house_number: None,
                ..plan.clone()
            };
            let ranking = plan_ranking(
                match form {
                    FORM_STREET => &street_plan,
                    _ => plan,
                },
                cx.search.query_words,
                cx.search.focus,
                self.judging.postcodes.query_postcode_unplaced(plan)?,
            );
            let hit = self
                .documents
                .rank_window(&searcher, &ranking)
                .rank_documents(vec![(RankKey::text(0.0), address)], 1, &mut |hit| {
                    Ok(cx.search.filters.admit(hit))
                })?
                .into_iter()
                .next();
            if let Some(mut hit) = hit
                && let Some(point) = hit.record.point
            {
                if form == FORM_STREET && hit.record.layer != Layer::Street.as_str() {
                    continue;
                }
                let mut point = [point.lon, point.lat];
                if form == FORM_STREET
                    && let Some(middle) = self.postcode_road_middle(plan, &docs)
                {
                    point = middle;
                    street_at(&mut hit.record, middle);
                }
                return Ok(Some(StructuredFound {
                    hit,
                    point,
                    support: 1000,
                    form,
                    reading: index,
                    entry: "postcode-street",
                    lever: LEVER_T,
                }));
            }
        }
        Ok(None)
    }

    pub(super) fn postcode_road_middle(
        &self,
        plan: &QueryPlan,
        docs: &[DocId],
    ) -> Option<[f64; 2]> {
        let wanted = plan
            .context
            .iter()
            .filter(|part| part.label == Label::Postcode)
            .filter_map(|part| compact_postcode(&part.words.join(" ")))
            .map(|postcode| postcode_letters(&postcode))
            .collect::<Vec<_>>();
        let mut inside = Vec::new();
        let mut near = Vec::new();
        for &doc in docs {
            if self.documents.doc_layer(doc) != Some(structured::LAYER_ADDRESS) {
                continue;
            }
            let Some([lon, lat]) = self.documents.doc_point(doc) else {
                continue;
            };
            let point = [dequantize(lon), dequantize(lat)];
            near.push(point);
            if wanted.contains(&postcode_letters(&self.documents.doc_postcodes(doc).0)) {
                inside.push(point);
            }
        }
        road::road_middle(if inside.is_empty() { &near } else { &inside })
    }

    pub(super) fn postcode_in(&self, postcode: RowIndex, areas: &[RowIndex]) -> Result<bool> {
        let Some(context) = self.documents.pack.boundary_context(postcode)? else {
            return Ok(true);
        };
        let chain = context.admin_context.entries();
        Ok(chain.is_empty() || chain.iter().any(|entry| areas.contains(&entry.record_id)))
    }

    pub(super) fn structured_found(
        &self,
        cx: &StructuredContext<'_, '_>,
        readings: &[(usize, &Reading)],
        numbered: bool,
        accept: &mut impl FnMut(&Session, &QueryPlan, &QueryPostcode, &TextSearchHit) -> Result<bool>,
    ) -> Result<(Vec<StructuredFound>, usize)> {
        let mut found = Vec::new();
        let mut candidates = 0;
        for &(index, reading) in readings {
            let (more, documents, settled) =
                self.structured_reading(cx, index, reading, numbered, accept)?;
            found.extend(more);
            candidates += documents;
            if settled {
                break;
            }
        }
        Ok((found, candidates))
    }

    pub(super) fn structured_reading(
        &self,
        cx: &StructuredContext<'_, '_>,
        index: usize,
        reading: &Reading,
        numbered: bool,
        accept: &mut impl FnMut(&Session, &QueryPlan, &QueryPostcode, &TextSearchHit) -> Result<bool>,
    ) -> Result<(Vec<StructuredFound>, usize, bool)> {
        let structured = cx.structured;
        let plan = &reading.plan;
        let countries = self.structured_countries(plan, &cx.search.filters);
        let mut lists = Vec::new();
        let mut entry = "street";
        for (street, _) in self.query_street_keys(plan) {
            lists.extend(structured.street_lists(&street, &countries));
        }
        let mut lever = 0;
        if numbered && plan.number_kept {
            lever |= LEVER_C;
        }
        let subject = plan.subject_texts();
        if !lists.is_empty() && !self.documents.queries.tagger.names_street(&subject) {
            lever |= LEVER_D;
        }
        if !numbered {
            lever |= LEVER_F;
        }
        let places = Self::structured_places(structured, reading, &countries, &cx.probabilities);
        let placed = places.weights.iter().sum::<usize>().max(1);
        if lists.is_empty() {
            lists = self.street_matches(structured, plan, &places, &countries);
            if lists.is_empty() {
                return Ok((Vec::new(), 0, false));
            }
            entry = "place";
            lever |= LEVER_A;
        }
        lists
            .retain(|list| places.countries.is_empty() || places.countries.contains(&list.country));
        let mut raw = lists.iter().map(structured::StreetList::len).sum::<usize>();
        if raw == 0 {
            return Ok((Vec::new(), 0, false));
        }
        let mut supported = Vec::new();
        for list in &lists {
            self.list_support(
                structured,
                list,
                &places.words,
                &places.weights,
                &mut supported,
            );
        }
        if supported.is_empty() && !places.words.is_empty() && lever & LEVER_A == 0 {
            let mut more = self.street_matches(structured, plan, &places, &countries);
            more.retain(|list| {
                !lists.contains(list)
                    && (places.countries.is_empty() || places.countries.contains(&list.country))
            });
            let mut found = Vec::new();
            for list in &more {
                self.list_support(structured, list, &places.words, &places.weights, &mut found);
            }
            if !found.is_empty() {
                raw += more.iter().map(structured::StreetList::len).sum::<usize>();
                lists.extend(more);
                supported = found;
                lever |= LEVER_A;
                entry = "place";
            }
        }
        supported.sort_unstable_by(|left: &(DocId, usize), right| {
            left.0.cmp(&right.0).then(right.1.cmp(&left.1))
        });
        supported.dedup_by_key(|(doc, _)| *doc);
        let most = supported.iter().map(|(_, support)| *support).max();
        let all_docs = || {
            lists
                .iter()
                .flat_map(|list| (0..list.len()).map(move |at| structured.list_doc(list, at)))
                .collect::<Vec<_>>()
        };
        let searcher = self.documents.queries.reader.searcher();
        let base_plan = plan.with_base_house_number();
        let rank = |ranked: &QueryPlan| -> Result<Ranking> {
            Ok(plan_ranking(
                ranked,
                cx.search.query_words,
                cx.search.focus,
                self.judging.postcodes.query_postcode_unplaced(plan)?,
            ))
        };
        let ranking = rank(plan)?;
        let base_ranking = base_plan.as_ref().map(rank).transpose()?;
        let street_ranking = rank(&QueryPlan {
            house_number: None,
            ..plan.clone()
        })?;
        let descriptors = self
            .judging
            .descriptors(plan.subject.iter().map(|word| word.text.as_str()));
        let filters = &cx.search.filters;
        let mut keep = |filters: &Filters<'_>, hit: &TextSearchHit| -> Result<bool> {
            crate::stop::check()?;
            if !filters.admit(hit) || self.judging.street_contradicts(&descriptors, hit) {
                return Ok(false);
            }
            accept(cx.session, plan, &ranking.postcode, hit)
        };
        let postcode = |doc: DocId, ranking: &Ranking| -> u8 {
            if ranking.postcode.forms.is_empty() {
                return 0;
            }
            let (own, area) = self.documents.doc_postcodes(doc);
            let own = if own.is_empty() {
                Vec::new()
            } else {
                vec![own]
            };
            let area = (!area.is_empty()).then_some(area.as_str());
            ranking.postcode.rank_of(&own, area)
        };
        let spots_of = |candidates: Vec<(DocId, usize, u8, bool)>| {
            let mut keyed = candidates
                .into_iter()
                .filter_map(|(doc, support, form, base)| {
                    let [lon, lat] = self.documents.doc_point(doc)?;
                    let layer = self.documents.doc_layer(doc)?;
                    let ranking = if base {
                        base_ranking.as_ref()?
                    } else {
                        &ranking
                    };
                    let street = form == FORM_STREET && layer == structured::LAYER_STREET;
                    Some(Keyed {
                        order: (support, form, street, postcode(doc, ranking)),
                        doc,
                        base,
                        address: layer == structured::LAYER_ADDRESS,
                        point: [dequantize(lon), dequantize(lat)],
                    })
                })
                .collect::<Vec<_>>();
            keyed
                .sort_by(|left, right| right.order.cmp(&left.order).then(left.doc.cmp(&right.doc)));
            let mut spots = Vec::<Spot>::new();
            for item in keyed {
                let room = spots.len() < STRUCTURED_SPOTS;
                let near = spots.iter_mut().find(|spot| {
                    haversine_m(
                        spot.head.point[0],
                        spot.head.point[1],
                        item.point[0],
                        item.point[1],
                    ) <= SPOT_M
                });
                match near {
                    Some(spot) => {
                        if spot.docs.len() < NEIGHBOUR_DOCUMENTS {
                            spot.docs.push(item.doc);
                        }
                        if item.order == spot.head.order
                            && item.base == spot.head.base
                            && spot.tied.len() < NEIGHBOUR_DOCUMENTS
                        {
                            spot.tied.push(item.doc);
                        }
                        if item.address && spot.points.len() < SPOT_POINTS {
                            spot.points.push(item.point);
                        }
                    }
                    None if room => spots.push(Spot {
                        docs: vec![item.doc],
                        tied: vec![item.doc],
                        points: if item.address {
                            vec![item.point]
                        } else {
                            Vec::new()
                        },
                        head: item,
                    }),
                    None => {}
                }
            }
            spots
        };
        let mut candidates = Vec::<(DocId, usize, u8, bool)>::new();
        if numbered {
            let docs = supported.iter().map(|(doc, _)| *doc).collect::<Vec<_>>();
            let forms = self.number_forms(&searcher, &docs, plan, base_plan.as_ref())?;
            let support_of = |doc: DocId| {
                supported
                    .binary_search_by_key(&doc, |(held, _)| *held)
                    .map_or(0, |at| supported[at].1)
            };
            let numbered_most = forms.iter().map(|(doc, _, _)| support_of(*doc)).max();
            candidates.extend(
                forms
                    .iter()
                    .filter(|(doc, _, _)| Some(support_of(*doc)) == numbered_most)
                    .map(|&(doc, form, base)| (doc, support_of(doc), form, base)),
            );
            if candidates.is_empty()
                && let Some(most) = most
            {
                let best = supported
                    .iter()
                    .filter(|(_, support)| *support == most)
                    .map(|&(doc, support)| (doc, support, FORM_STREET, false))
                    .collect::<Vec<_>>();
                let best_docs = best.iter().map(|(doc, ..)| *doc).collect::<Vec<_>>();
                let spots = spots_of(best);
                let mut found = Vec::new();
                for spot in &spots {
                    if let Some(hit) = self.structured_side(plan, &ranking, &spot.docs)?
                        && keep(filters, &hit)?
                        && let Some(point) = hit.record.point
                    {
                        found.push(StructuredFound {
                            hit,
                            point: [point.lon, point.lat],
                            support: most,
                            form: FORM_INTERPOLATION,
                            reading: index,
                            entry,
                            lever: lever | LEVER_G,
                        });
                    }
                }
                if found.is_empty()
                    && !self.documents.pack.tiger_ranges.is_empty()
                    && plan.unit.is_none()
                {
                    let street_filters = Filters {
                        layer: filters
                            .named_layer()
                            .filter(|layer| *layer != Layer::Interpolation.as_str()),
                        ..*filters
                    };
                    let mut estimates = Vec::new();
                    for spot in &spots {
                        if let Some(street) =
                            self.street_answer(&searcher, spot, &street_ranking, &mut |hit| {
                                keep(&street_filters, hit)
                            })?
                            && let Some(hit) = self
                                .documents
                                .estimator()
                                .tiger_estimate(&street, &ranking)?
                            && keep(filters, &hit)?
                        {
                            estimates.push(hit);
                        }
                    }
                    if let [hit] = estimates.as_slice()
                        && let Some(point) = hit.record.point
                    {
                        found.push(StructuredFound {
                            hit: hit.clone(),
                            point: [point.lon, point.lat],
                            support: most,
                            form: FORM_INTERPOLATION,
                            reading: index,
                            entry,
                            lever: lever | LEVER_G,
                        });
                    }
                }
                if found.is_empty()
                    && let Some(hit) = self.structured_neighbour(plan, &ranking, &best_docs)?
                    && keep(filters, &hit)?
                    && let Some(point) = hit.record.point
                {
                    found.push(StructuredFound {
                        hit,
                        point: [point.lon, point.lat],
                        support: most,
                        form: FORM_NEIGHBOUR,
                        reading: index,
                        entry,
                        lever,
                    });
                }
                if found.is_empty() {
                    let mut pieces = Vec::new();
                    for spot in &spots {
                        if let Some(street) =
                            self.street_answer(&searcher, spot, &street_ranking, &mut |hit| {
                                keep(filters, hit)
                            })?
                        {
                            let found = StructuredFound {
                                point: [
                                    street.record.point.map_or(0.0, |point| point.lon),
                                    street.record.point.map_or(0.0, |point| point.lat),
                                ],
                                hit: street,
                                support: most,
                                form: FORM_STREET,
                                reading: index,
                                entry,
                                lever: lever | LEVER_G,
                            };
                            pieces.push((found, spot.points.clone()));
                        }
                    }
                    found = Self::join_road_pieces(pieces);
                    self.documents
                        .postcode_stretch(plan, &best_docs, &mut found);
                }
                found.retain(|found| found.form != FORM_STREET || found.support >= placed);
                if !found.is_empty() {
                    return Ok((found, raw, false));
                }
            }
            if candidates.is_empty() {
                if raw > STRUCTURED_CANDIDATES {
                    return Ok((Vec::new(), raw, false));
                }
                let forms = self.number_forms(&searcher, &all_docs(), plan, base_plan.as_ref())?;
                candidates.extend(
                    forms
                        .into_iter()
                        .map(|(doc, form, base)| (doc, 0, form, base)),
                );
            }
            if candidates.is_empty() {
                return Ok((Vec::new(), raw, false));
            }
        } else {
            match most {
                Some(most) => candidates.extend(
                    supported
                        .iter()
                        .filter(|(_, support)| *support == most)
                        .map(|&(doc, support)| (doc, support, FORM_STREET, false)),
                ),
                None if raw <= STRUCTURED_CANDIDATES => candidates.extend(
                    all_docs()
                        .into_iter()
                        .map(|doc| (doc, 0, FORM_STREET, false)),
                ),
                None => return Ok((Vec::new(), raw, false)),
            }
            candidates.sort_unstable_by_key(|(doc, _, _, _)| *doc);
            candidates.dedup_by_key(|(doc, _, _, _)| *doc);
        }
        let candidate_docs = candidates.iter().map(|(doc, ..)| *doc).collect::<Vec<_>>();
        let spots = spots_of(candidates);
        let mut found = Vec::new();
        let mut pieces = Vec::new();
        for spot in &spots {
            let (support, form, _, agreement) = spot.head.order;
            let hit = if form == FORM_STREET {
                self.street_answer(&searcher, spot, &street_ranking, &mut |hit| {
                    keep(filters, hit)
                })?
            } else {
                let ranking = if spot.head.base {
                    base_ranking
                        .as_ref()
                        .expect("a base ranking for a base number")
                } else {
                    &ranking
                };
                let doc = self.best_tied_document(&searcher, plan, ranking, &spot.tied)?;
                let Some(address) = self.documents.doc_address(doc) else {
                    continue;
                };
                let mut key = RankKey::text(0.0);
                key.stated = form >= FORM_RANGE_START;
                key.postcode_agreement = agreement;
                self.documents
                    .rank_window(&searcher, ranking)
                    .rank_documents(vec![(key, address)], 1, &mut |hit| keep(filters, hit))?
                    .into_iter()
                    .next()
            };
            if let Some(hit) = hit
                && let Some(point) = hit.record.point
            {
                let one = StructuredFound {
                    hit,
                    point: [point.lon, point.lat],
                    support,
                    form,
                    reading: index,
                    entry,
                    lever,
                };
                match form {
                    FORM_STREET => pieces.push((one, spot.points.clone())),
                    _ => found.push(one),
                }
            }
        }
        found.extend(Self::join_road_pieces(pieces));
        self.documents
            .postcode_stretch(plan, &candidate_docs, &mut found);
        found.retain(|found| found.form != FORM_STREET || found.support >= placed);
        let settled = found
            .iter()
            .any(|found| found.form == FORM_EXACT && found.support >= placed);
        Ok((found, raw, settled))
    }

    pub(super) fn street_answer(
        &self,
        searcher: &Searcher,
        spot: &Spot,
        ranking: &Ranking,
        keep: &mut impl FnMut(&TextSearchHit) -> Result<bool>,
    ) -> Result<Option<TextSearchHit>> {
        let Some(address) = self.documents.doc_address(spot.head.doc) else {
            return Ok(None);
        };
        let mut key = RankKey::text(0.0);
        key.postcode_agreement = spot.head.order.3;
        let Some(mut hit) = self
            .documents
            .rank_window(searcher, ranking)
            .rank_documents(vec![(key, address)], 1, keep)?
            .into_iter()
            .next()
        else {
            return Ok(None);
        };
        if hit.record.layer != Layer::Street.as_str() {
            return Ok(None);
        }
        let record = &mut hit.record;
        let point =
            densest(&spot.points).or_else(|| record.point.map(|point| [point.lon, point.lat]));
        let Some(point) = point else {
            return Ok(None);
        };
        street_at(record, point);
        Ok(Some(hit))
    }

    pub(super) fn join_road_pieces(
        pieces: Vec<(StructuredFound, Vec<[f64; 2]>)>,
    ) -> Vec<StructuredFound> {
        let named = pieces
            .iter()
            .map(|(found, points)| {
                let mut points = points.clone();
                if points.is_empty() {
                    points.push(found.point);
                }
                (road::RoadName::of(&found.hit.record.name), points)
            })
            .collect::<Vec<_>>();
        let groups = road::road_groups(&named);
        let mut pieces = pieces.into_iter().map(Some).collect::<Vec<_>>();
        let mut joined = Vec::with_capacity(groups.len());
        for group in groups {
            let Some((mut found, _)) = pieces[group[0]].take() else {
                continue;
            };
            let points = group
                .iter()
                .flat_map(|&at| named[at].1.iter().copied())
                .collect::<Vec<_>>();
            if group.len() > 1
                && let Some([lon, lat]) = road::road_middle(&points)
            {
                found.point = [lon, lat];
                found.hit.record.point = Some(Point {
                    lon,
                    lat,
                    precision: PointPrecision::Estimated,
                });
            }
            joined.push(found);
        }
        joined
    }

    pub(super) fn structured_side(
        &self,
        plan: &QueryPlan,
        ranking: &Ranking,
        docs: &[DocId],
    ) -> Result<Option<TextSearchHit>> {
        let Some(number) = plan.house_number.as_ref().map(|number| number.base) else {
            return Ok(None);
        };
        let (lower, higher) =
            self.structured_neighbours(plan, ranking, docs, number, NEIGHBOUR_DOCUMENTS)?;
        let side = |neighbour: &Neighbour| neighbour.number % 2 == number % 2;
        let lower = lower.into_iter().filter(side).collect::<Vec<_>>();
        let higher = higher
            .into_iter()
            .filter(|neighbour| side(neighbour) && neighbour.number > number)
            .collect::<Vec<_>>();
        let mut hit =
            self.documents
                .estimator()
                .place_between(number, &lower, &higher, ROAD_SETBACK_M)?;
        if let Some(hit) = &mut hit {
            hit.record.layer = Layer::Interpolation.as_str().to_string();
        }
        Ok(hit)
    }

    pub(super) fn street_matches(
        &self,
        structured: &StructuredIndex,
        plan: &QueryPlan,
        places: &PlaceWords,
        countries: &[String],
    ) -> Vec<structured::StreetList> {
        let words = plan.subject_texts();
        let Some(key) = street_keys_of_context(self.documents.queries.tagger, &words)
            .into_iter()
            .next()
        else {
            return Vec::new();
        };
        let query = key.split_whitespace().collect::<Vec<_>>();
        let mut per_word = Vec::new();
        for places in &places.words {
            let cells = if places.iter().all(|place| !place.capped()) {
                let mut cells = places
                    .iter()
                    .flat_map(|place| structured.place_cells(place))
                    .flat_map(structured::ring)
                    .collect::<Vec<_>>();
                cells.sort_unstable();
                cells.dedup();
                Some(cells)
            } else {
                places
                    .iter()
                    .map(|place| structured::box_cells(place.extent, MATCH_CELLS))
                    .collect::<Option<Vec<_>>>()
                    .map(|cells| cells.concat())
            };
            if let Some(cells) = cells.filter(|cells| !cells.is_empty()) {
                per_word.push(cells);
            }
        }
        let mut cells = per_word.concat();
        cells.sort_unstable();
        cells.dedup();
        if cells.len() > MATCH_CELLS {
            cells = per_word
                .into_iter()
                .min_by_key(Vec::len)
                .filter(|cells| cells.len() <= MATCH_CELLS)
                .unwrap_or_default();
        }
        if cells.is_empty() {
            return Vec::new();
        }
        let countries = if places.countries.is_empty() {
            countries
        } else {
            &places.countries
        };
        let place_words = context_words(plan);
        let mut matched = structured
            .streets_in(&cells, countries)
            .into_iter()
            .filter_map(|name| {
                let describes = |word: &str| {
                    self.documents
                        .queries
                        .tagger
                        .dictionaries()
                        .describes_street(word)
                };
                let letters = street_words_match(&query, &name, describes)
                    .or_else(|| street_named_in(&query, &name, describes, &place_words))?;
                Some((letters, name))
            })
            .collect::<Vec<_>>();
        matched.sort_by(|left, right| {
            right
                .0
                .cmp(&left.0)
                .then(left.1.len().cmp(&right.1.len()))
                .then(left.1.cmp(&right.1))
        });
        matched.truncate(MATCHED_STREETS);
        matched
            .into_iter()
            .flat_map(|(_, name)| structured.street_lists(&name, countries))
            .collect()
    }

    pub(super) fn number_forms(
        &self,
        searcher: &Searcher,
        docs: &[DocId],
        plan: &QueryPlan,
        base_plan: Option<&QueryPlan>,
    ) -> Result<Vec<(DocId, u8, bool)>> {
        if docs.is_empty() {
            return Ok(Vec::new());
        }
        let number = plan.house_number.as_ref().expect("a numbered reading");
        let unit = plan.unit.as_deref();
        let mut forms = HashMap::<DocId, (u8, bool)>::new();
        for (doc, stated) in self.documents.numbered_docs(searcher, docs, number, unit)? {
            let form = if stated { FORM_EXACT } else { FORM_RANGE };
            forms.insert(doc, (form, false));
        }
        if let Some(base_plan) = base_plan {
            let base = base_plan.house_number.as_ref().expect("a base number");
            for (doc, stated) in self.documents.numbered_docs(searcher, docs, base, unit)? {
                let form = if stated { FORM_RANGE_START } else { FORM_RANGE };
                let held = forms.entry(doc).or_insert((form, true));
                if held.0 < form {
                    *held = (form, true);
                }
            }
        }
        let mut forms = forms
            .into_iter()
            .map(|(doc, (form, base))| (doc, form, base))
            .collect::<Vec<_>>();
        forms.sort_unstable_by_key(|(doc, _, _)| *doc);
        Ok(forms)
    }

    pub(super) fn structured_explained(
        &self,
        cx: &StructuredContext<'_, '_>,
        explanation: &Explanation,
        found: Vec<StructuredFound>,
    ) -> Result<Option<StructuredExplained>> {
        let mut unique = Vec::<StructuredFound>::new();
        for found in found {
            match unique
                .iter_mut()
                .find(|held| held.hit.record_id == found.hit.record_id)
            {
                Some(held) if (found.support, found.form) > (held.support, held.form) => {
                    *held = found;
                }
                Some(_) => {}
                None => unique.push(found),
            }
        }
        let mut scored = Vec::with_capacity(unique.len());
        for found in unique {
            let parts = self.judging.parts(&found.hit, cx.session)?;
            if let Some(joint) = joint_score(self.documents.queries.tagger, explanation, &parts) {
                let gap = joint - explanation.best;
                let unit_matches = cx.readings[found.reading]
                    .plan
                    .unit
                    .as_ref()
                    .is_some_and(|unit| parts.unit.contains(unit));
                scored.push(Scored {
                    gap,
                    score: gap + STRUCTURED_W * found.support as f32 / 1000.0,
                    unit_matches,
                    found,
                });
            }
        }
        if scored.is_empty() {
            return Ok(None);
        }
        scored.sort_by(|left, right| {
            right
                .score
                .total_cmp(&left.score)
                .then(right.found.form.cmp(&left.found.form))
                .then(right.found.support.cmp(&left.found.support))
                .then(right.unit_matches.cmp(&left.unit_matches))
                .then(left.found.hit.record_id.cmp(&right.found.hit.record_id))
        });
        let best = scored[0].found.point;
        let second = scored[1..]
            .iter()
            .filter(|scored| {
                haversine_m(
                    best[0],
                    best[1],
                    scored.found.point[0],
                    scored.found.point[1],
                ) > SPOT_M
            })
            .map(|scored| scored.score)
            .fold(f32::NEG_INFINITY, f32::max);
        let mut heads = Vec::<[f64; 2]>::new();
        for scored in &scored {
            let at = scored.found.point;
            if !heads
                .iter()
                .any(|head| haversine_m(head[0], head[1], at[0], at[1]) <= SPOT_M)
            {
                heads.push(at);
            }
        }
        Ok(Some(StructuredExplained {
            scored,
            second,
            spots: heads.len(),
        }))
    }

    pub(super) fn query_street_keys(&self, plan: &QueryPlan) -> Vec<(String, &'static str)> {
        let words = plan.subject_texts();
        let mut keys = street_keys_of_context(self.documents.queries.tagger, &words)
            .into_iter()
            .zip(["exact", "variant"])
            .collect::<Vec<_>>();
        if plan.subject.iter().any(|word| word.corrected.is_some()) {
            let corrected = plan
                .subject
                .iter()
                .map(|word| word.corrected.clone().unwrap_or_else(|| word.text.clone()))
                .collect::<Vec<_>>();
            for key in street_keys_of_context(self.documents.queries.tagger, &corrected) {
                if !keys.iter().any(|(held, _)| *held == key) {
                    keys.push((key, "spelling"));
                }
            }
        }
        keys
    }

    pub(super) fn structured_places(
        structured: &StructuredIndex,
        reading: &Reading,
        countries: &[String],
        probabilities: &[f32],
    ) -> PlaceWords {
        let probability = |at: usize, piece: &Tagged| {
            probabilities.get(at).copied().unwrap_or(match piece.label {
                Label::Locality | Label::Region | Label::Postcode => 1.0,
                _ => 0.0,
            })
        };
        let free = |at: usize, piece: &Tagged| {
            !matches!(
                piece.label,
                Label::Street | Label::HouseNumber | Label::Unit | Label::Country
            ) && probability(at, piece) >= PLACE_FLOOR
        };
        let mut runs = Vec::<Vec<(String, Label, f32)>>::new();
        let mut open = false;
        for (at, piece) in reading.pieces.iter().enumerate() {
            let word = (piece.token.clone(), piece.label, probability(at, piece));
            match (free(at, piece), open) {
                (true, true) => runs.last_mut().expect("an open run").push(word),
                (true, false) => runs.push(vec![word]),
                (false, _) => {}
            }
            open = free(at, piece);
        }
        let has_digit = |words: &[String]| {
            words
                .iter()
                .any(|word| word.chars().any(|character| character.is_ascii_digit()))
        };
        let exact = |words: &[String]| {
            let places = structured.places(&words.join(" "), countries, false);
            if places.is_empty() && has_digit(words) && words.len() > 1 {
                structured.places(&words.concat(), countries, false)
            } else {
                places
            }
        };
        let fuzzy = |words: &[String]| {
            let key = words.join(" ");
            if has_digit(words) || key.chars().count() < FUZZY_PLACE_CHARS {
                return Vec::new();
            }
            let places = structured.places(&key, countries, true);
            if places.iter().all(|place| place.name == places[0].name) {
                places
            } else {
                Vec::new()
            }
        };
        let mut found = PlaceWords::default();
        for labelled in &runs {
            let run = labelled
                .iter()
                .map(|(word, ..)| word.clone())
                .collect::<Vec<_>>();
            let mut taken = vec![false; run.len()];
            for lookup in [&exact as &dyn Fn(&[String]) -> Vec<Place>, &fuzzy] {
                let mut at = 0;
                'start: while at < run.len() {
                    if taken[at] {
                        at += 1;
                        continue;
                    }
                    let mut end = at;
                    while end < run.len() && !taken[end] {
                        end += 1;
                    }
                    for stop in (at + 1..=end).rev() {
                        let places = lookup(&run[at..stop]);
                        if places.is_empty() {
                            continue;
                        }
                        taken[at..stop].fill(true);
                        found.digits.push(has_digit(&run[at..stop]));
                        found.words.push(places);
                        let weight = labelled[at..stop]
                            .iter()
                            .map(|(_, _, probability)| f64::from(*probability))
                            .sum::<f64>()
                            / (stop - at) as f64;
                        found.weights.push((weight * 1000.0).round() as usize);
                        at = stop;
                        continue 'start;
                    }
                    at += 1;
                }
            }
        }
        if countries.is_empty() {
            for (places, digits) in found.words.iter().zip(&found.digits) {
                if *digits {
                    for place in places {
                        if !found.countries.contains(&place.country) {
                            found.countries.push(place.country.clone());
                        }
                    }
                }
            }
            if !found.countries.is_empty() {
                let wanted = found.countries.clone();
                for places in &mut found.words {
                    places.retain(|place| wanted.contains(&place.country));
                }
                let kept = found
                    .words
                    .iter()
                    .map(|places| !places.is_empty())
                    .collect::<Vec<_>>();
                found.words = filter_by(std::mem::take(&mut found.words), |at| kept[at]);
                found.weights = filter_by(std::mem::take(&mut found.weights), |at| kept[at]);
            }
        }
        found
    }

    pub(super) fn list_support(
        &self,
        structured: &StructuredIndex,
        list: &structured::StreetList,
        words: &[Vec<Place>],
        weights: &[usize],
        supported: &mut Vec<(DocId, usize)>,
    ) {
        let (here, weights): (Vec<_>, Vec<_>) = words
            .iter()
            .zip(weights)
            .map(|(places, weight)| {
                (
                    places
                        .iter()
                        .filter(|place| place.country == list.country)
                        .collect::<Vec<_>>(),
                    *weight,
                )
            })
            .filter(|(places, _)| !places.is_empty())
            .unzip();
        if here.is_empty() {
            return;
        }
        let mut ranges = Vec::<(usize, usize)>::new();
        let mut cells = here
            .iter()
            .filter(|places| places.iter().all(|place| !place.capped()))
            .flat_map(|places| {
                places
                    .iter()
                    .flat_map(|place| structured.place_cells(place))
            })
            .flat_map(structured::ring)
            .collect::<Vec<_>>();
        if cells.is_empty() {
            let extent = |places: &Vec<&Place>| {
                places
                    .iter()
                    .flat_map(|place| {
                        structured::box_rows(place.extent).map(|(row, west, east)| {
                            structured.list_range(
                                list,
                                (row << 16) | west,
                                (row << 16) | east,
                                &|doc| self.documents.doc_cell(doc),
                            )
                        })
                    })
                    .collect::<Vec<_>>()
            };
            let smallest = here
                .iter()
                .map(extent)
                .min_by_key(|ranges| ranges.iter().map(|(from, to)| to - from).sum::<usize>());
            if let Some(smallest) = smallest
                && smallest.iter().map(|(from, to)| to - from).sum::<usize>() <= EXTENT_READ
            {
                ranges = smallest;
            }
        } else {
            cells.sort_unstable();
            cells.dedup();
            if cells.len() >= list.len() {
                ranges.push((0, list.len()));
            } else {
                for cell in cells {
                    ranges.push(
                        structured
                            .list_range(list, cell, cell, &|doc| self.documents.doc_cell(doc)),
                    );
                }
            }
        }
        ranges.retain(|(from, to)| from < to);
        ranges.sort_unstable();
        let mut merged = Vec::<(usize, usize)>::with_capacity(ranges.len());
        for (from, to) in ranges {
            match merged.last_mut() {
                Some(last) if from <= last.1 => last.1 = last.1.max(to),
                _ => merged.push((from, to)),
            }
        }
        for (from, to) in merged {
            for at in from..to {
                let doc = structured.list_doc(list, at);
                let cell = self.documents.doc_cell(doc);
                let Some([lon, lat]) = self.documents.doc_point(doc) else {
                    continue;
                };
                let support = here
                    .iter()
                    .zip(&weights)
                    .filter(|(places, _)| {
                        places
                            .iter()
                            .any(|place| structured.place_holds(place, cell, lon, lat))
                    })
                    .map(|(_, weight)| *weight)
                    .sum::<usize>();
                if support > 0 {
                    supported.push((doc, support));
                }
            }
        }
    }

    pub(super) fn verified(
        &self,
        hit: &TextSearchHit,
        towns_known: bool,
        cx: &StructuredContext<'_, '_>,
    ) -> bool {
        let features = &hit.features;
        let descriptors = self
            .judging
            .descriptors(cx.search.query_words.search.iter().map(String::as_str));
        hit.record.layer != Layer::Poi.as_str()
            && features.postcode != Agreement::Contradicts
            && Self::in_stated_towns(hit, towns_known)
            && features.unit != Some(false)
            && !self.judging.street_contradicts(&descriptors, hit)
    }

    pub(super) fn in_stated_towns(hit: &TextSearchHit, towns_known: bool) -> bool {
        let features = &hit.features;
        match features.area {
            _ if hit.placement.is_outside() => false,
            Agreement::Agrees | Agreement::Unstated => true,
            Agreement::Unknown => !towns_known,
            Agreement::Contradicts => features.postcode == Agreement::Agrees,
        }
    }

    pub(super) fn structured_countries(
        &self,
        plan: &QueryPlan,
        filters: &Filters<'_>,
    ) -> Vec<String> {
        if filters.countries.is_empty() {
            self.judging
                .written_places(&plan.context)
                .countries
                .iter()
                .map(|country| country.as_str().to_string())
                .collect()
        } else {
            filters
                .countries
                .iter()
                .map(|country| country.trim().to_ascii_uppercase())
                .collect()
        }
    }

    pub(super) fn structured_neighbour(
        &self,
        plan: &QueryPlan,
        ranking: &Ranking,
        docs: &[DocId],
    ) -> Result<Option<TextSearchHit>> {
        let Some(number) = plan.house_number.as_ref().map(|number| number.base) else {
            return Ok(None);
        };
        let (lower, higher) =
            self.structured_neighbours(plan, ranking, docs, number, STRUCTURED_CANDIDATES)?;
        self.documents
            .estimator()
            .place_between(number, &lower, &higher, ROAD_SETBACK_M)
    }

    pub(super) fn structured_neighbours(
        &self,
        plan: &QueryPlan,
        ranking: &Ranking,
        docs: &[DocId],
        number: u32,
        take: usize,
    ) -> Result<(Vec<Neighbour>, Vec<Neighbour>)> {
        let searcher = self.documents.queries.reader.searcher();
        let docs = docs
            .iter()
            .filter(|&&doc| {
                matches!(
                    self.documents.doc_layer(doc),
                    Some(structured::LAYER_ADDRESS | structured::LAYER_POI)
                )
            })
            .filter_map(|&doc| self.documents.doc_address(doc))
            .take(take)
            .collect::<Vec<_>>();
        let (mut lower, mut higher) = self
            .documents
            .estimator()
            .neighbours_of(&searcher, docs, ranking, number)?;
        held_to_places(plan, &mut lower, &mut higher);
        Ok((lower, higher))
    }

    pub(super) fn best_tied_document(
        &self,
        searcher: &Searcher,
        plan: &QueryPlan,
        ranking: &Ranking,
        tied: &[DocId],
    ) -> Result<DocId> {
        let Some(&first) = tied.first() else {
            return Err(Error::Inconsistent("a spot with no document".into()));
        };
        if tied.len() < 2 {
            return Ok(first);
        }
        let records = self.documents.pack.records();
        let mut best = ((0, false), first);
        for &doc in tied {
            let Some(address) = self.documents.doc_address(doc) else {
                continue;
            };
            let (record_id, count) = document_records(self.documents.columns, searcher, address)?;
            let mut unit = false;
            if ranking.unit.is_some() {
                for (record, _, _) in self
                    .documents
                    .rank_window(searcher, ranking)
                    .hit_records(record_id, count)?
                {
                    let record = self.documents.pack.record_summary(record)?;
                    if unit_match(&record, ranking) == Some(PartMatch::Matched) {
                        unit = true;
                        break;
                    }
                }
            }
            let street = match records.record(record_id)? {
                Record::Address(record) => record.address.street.or(record.address.place),
                Record::Poi(PoiRecord {
                    address: Some(address),
                    ..
                }) => address.street.or(address.place),
                Record::Street(record) => Some(record.name),
                _ => None,
            };
            let mut words = HashSet::new();
            for word in street
                .as_deref()
                .and_then(search_key)
                .iter()
                .flat_map(|key| key.split_whitespace())
            {
                words.extend(lattice::forms_both_ways(word));
                words.insert(word.to_string());
            }
            let held = plan
                .subject
                .iter()
                .filter(|word| {
                    words.contains(&word.text)
                        || lattice::other_forms(&word.text)
                            .iter()
                            .any(|form| words.contains(form))
                })
                .count();
            if (held, unit) > best.0 {
                best = ((held, unit), doc);
            }
        }
        Ok(best.1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::test_corpus::*;

    #[test]
    fn the_structured_stage_answers_as_the_text_search_does() {
        let structured = TextSearcher::open(&*STRUCTURED).expect("searcher");
        assert!(
            structured.structured.is_some(),
            "the Pack holds its structured index"
        );
        let plain = TextSearcher::open(&*STRUCTURED)
            .expect("searcher")
            .without_structured();
        for query in [
            "10 Queen Street Toronto",
            "10 Queen St, Ottawa",
            "10 Queen Street Toronto M5H 2N2",
            "12 Queen Street",
            "7 Hauptstr Berlin",
            "10 Quen Street Toronto",
        ] {
            assert_eq!(
                structured_answer(&structured, query),
                (top_ids_limited(&plain, query, 1), true),
                "{query}"
            );
        }
        let query = "64 Hauptstraße Potsdam";
        assert_eq!(
            top_ids_limited(&structured, query, 1),
            top_ids_limited(&plain, query, 1)
        );
        let query = "10 Queen Street Toronto K1P 5G4";
        let found = top_ids_limited(&structured, query, 1);
        assert_eq!(found, top_ids_limited(&plain, query, 1));
    }

    #[test]
    fn a_written_unit_breaks_a_structured_tie_between_address_documents() {
        let searcher = TextSearcher::open(&*STRUCTURED).expect("searcher");
        for (unit, record) in [(1, "osm:node:401"), (2, "osm:node:403")] {
            assert_eq!(
                structured_answer(&searcher, &format!("22 Cedar Square #{unit}, Vancouver")),
                (vec![record.to_owned()], true),
            );
        }
    }

    #[test]
    fn a_tiger_range_answers_when_search_is_scoped_to_interpolations() {
        let searcher = TextSearcher::open(&*NUMBERS).expect("searcher");
        let hits = searcher
            .search(&TextSearchOptions {
                layer: Some(Layer::Interpolation.as_str().to_string()),
                ..TextSearchOptions::new("50 Queen Street West, Fairview", 1)
            })
            .expect("search");
        assert_eq!(hit_ids(&hits), ["derived:tiger:820:L:50"]);
    }

    #[test]
    fn a_compound_signed_unit_selects_the_entire_unit_in_both_search_paths() {
        let searcher = TextSearcher::open(&*STRUCTURED).expect("searcher");
        assert_eq!(
            structured_answer(&searcher, "22 Cedar Square #2-7, Vancouver"),
            (vec!["osm:node:404".to_string()], true),
        );
        assert_eq!(
            geocode(&searcher, "22 Cedar Square #2-7", Some("Vancouver"), None).as_deref(),
            Some("osm:node:404"),
        );
    }

    #[test]
    fn a_stated_postcode_outweighs_a_town_the_answer_is_not_in() {
        let structured = TextSearcher::open(&*STRUCTURED).expect("searcher");
        let plain = TextSearcher::open(&*STRUCTURED)
            .expect("searcher")
            .without_structured();
        let hits = structured
            .search(&TextSearchOptions::new(
                "10 James Street Burlington L8P 4R5",
                5,
            ))
            .expect("search");
        let first = hits.first().expect("an answer");
        assert_eq!(
            (
                first.record.id.as_str(),
                first.fallback,
                first.matched.locality
            ),
            ("osm:node:301", false, Some(PartMatch::Unmatched))
        );
        let query = "10 James Street Burlington";
        let (found, answered) = structured_answer(&structured, query);
        assert!(!answered);
        assert_eq!(found, top_ids_limited(&plain, query, 1));
    }
}
