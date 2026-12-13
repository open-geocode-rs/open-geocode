use super::*;

pub(super) struct StructuredSearch<'a> {
    pub(super) documents: documents::Documents<'a>,
    pub(super) judging: judging::Judging<'a>,
}

impl StructuredSearch<'_> {
    pub(super) fn structured_stage(
        &self,
        cx: &StructuredContext<'_, '_>,
        accept: &mut impl FnMut(&Offered<'_>) -> Result<bool>,
        pool: &mut Pool,
        waiting: &mut Vec<(usize, TextSearchHit, bool)>,
    ) -> Result<bool> {
        #[cfg(test)]
        LAST_STRUCTURED.with(|last| last.set(false));
        let mut placed_outside = PlacedOutside::default();
        let mut first = None;
        for (index, reading) in cx.readings.iter().enumerate().filter(|(index, reading)| {
            *index >= cx.from
                && !reading.plan.subject.is_empty()
                && reading.plan.house_number.is_some()
        }) {
            let top = *first.get_or_insert(index) == index;
            let plan = &reading.plan;
            let stated = &cx.stated[index];
            let mut ties = Vec::new();
            let found = self.structured_reading(cx, reading, stated, accept, &mut ties)?;
            let ranking = plan_ranking(
                plan,
                cx.search.query_words,
                cx.search.focus,
                stated.postcode.clone(),
            );
            let Judged {
                hits,
                outside,
                settling,
                ..
            } = self.judging.judged(
                plan,
                Attempt::Scoped,
                &ranking,
                stated,
                found,
                cx.request,
                usize::MAX,
            )?;
            let settling = settling
                .into_iter()
                .filter(|&at| !placed_outside.by_earlier(&hits[at], index, cx.stated))
                .collect::<Vec<_>>();
            for hit in outside {
                placed_outside.note(&hit, index);
                pool.push(index, hit, Pooled::Outside);
            }
            let mut settled = settling
                .iter()
                .map(|&at| hits[at].clone())
                .collect::<Vec<_>>();
            one_per_item(self.documents.pack, &mut settled, usize::MAX)?;
            let confirmed = |hit: &TextSearchHit| {
                !plan.postcode_may_be_house_number() || hit.features.postcode != Agreement::Unknown
            };
            if let ([_], Some(&at), true) = (settled.as_slice(), settling.first(), top) {
                let hit = hits.into_iter().nth(at).expect("a settling spot");
                let tied = ties
                    .into_iter()
                    .filter(|(best, _)| *best == hit.record_id)
                    .map(|(_, tie)| tie)
                    .collect::<Vec<_>>();
                let tied = self
                    .judging
                    .judged(
                        plan,
                        Attempt::Scoped,
                        &ranking,
                        stated,
                        tied,
                        cx.request,
                        usize::MAX,
                    )?
                    .hits;
                for hit in std::iter::once(hit).chain(tied) {
                    let confirmed = confirmed(&hit);
                    pool.push(index, hit, Pooled::Answer { confirmed });
                }
                #[cfg(test)]
                LAST_STRUCTURED.with(|last| last.set(true));
                return Ok(true);
            }
            for hit in hits {
                let confirmed = confirmed(&hit);
                if hit.placement == Placement::Silent {
                    waiting.push((index, hit, confirmed));
                    continue;
                }
                pool.push(index, hit, Pooled::Answer { confirmed });
            }
            if pool.found_inside(cx.readings, index + 1) {
                break;
            }
        }
        Ok(false)
    }

    pub(super) fn structured_reading(
        &self,
        cx: &StructuredContext<'_, '_>,
        reading: &Reading,
        stated: &StatedPlaces,
        accept: &mut impl FnMut(&Offered<'_>) -> Result<bool>,
        ties: &mut Vec<(RowIndex, TextSearchHit)>,
    ) -> Result<Vec<TextSearchHit>> {
        let structured = cx.structured;
        let plan = &reading.plan;
        let countries = Self::structured_countries(stated, &cx.search.filters);
        let mut lists = Vec::new();
        for street in self.query_street_keys(plan) {
            lists.extend(structured.street_lists(&street, &countries));
        }
        let mut places = gazetteer_places(structured, stated, &countries);
        if places.is_empty() && plan.context.iter().all(ContextPart::is_postcode) {
            let postal = stated
                .postcode
                .forms
                .iter()
                .flat_map(|form| structured.places(form, &countries))
                .collect::<Vec<_>>();
            if !postal.is_empty() {
                places.push(postal);
            }
        }
        let placed = places.len().max(1);
        let by_place = lists.is_empty();
        if by_place {
            lists = self.street_matches(structured, plan, &places, &countries);
            if lists.is_empty() {
                return Ok(Vec::new());
            }
        }
        if lists.iter().all(|list| list.len() == 0) {
            return Ok(Vec::new());
        }
        let mut supported = Vec::new();
        for list in &lists {
            self.list_support(structured, list, &places, &mut supported);
        }
        if supported.is_empty() && !places.is_empty() && !by_place {
            let mut more = self.street_matches(structured, plan, &places, &countries);
            more.retain(|list| !lists.contains(list));
            let mut found = Vec::new();
            for list in &more {
                self.list_support(structured, list, &places, &mut found);
            }
            if !found.is_empty() {
                lists.extend(more);
                supported = found;
            }
        }
        supported.sort_unstable_by(|left: &(DocId, usize), right| {
            left.0.cmp(&right.0).then(right.1.cmp(&left.1))
        });
        supported.dedup_by_key(|(doc, _)| *doc);
        let most = supported.iter().map(|(_, support)| *support).max();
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
            accept(&Offered {
                request: cx.request,
                plan,
                stated,
                hit,
            })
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
                return Ok(unique_hits(found));
            }
        }
        if candidates.is_empty() {
            return Ok(Vec::new());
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
                let window = self.documents.rank_window(&searcher, ranking);
                let best = window
                    .rank_documents(vec![(key.clone(), address)], 1, &mut |hit| {
                        keep(filters, hit)
                    })?
                    .into_iter()
                    .next();
                if let Some(best) = &best {
                    for &tied in spot.tied.iter().filter(|&&tied| tied != doc) {
                        let Some(address) = self.documents.doc_address(tied) else {
                            continue;
                        };
                        for hit in
                            window.rank_documents(vec![(key.clone(), address)], 1, &mut |hit| {
                                keep(filters, hit)
                            })?
                        {
                            if hit.record_id != best.record_id {
                                ties.push((best.record_id, hit));
                            }
                        }
                    }
                }
                best
            };
            if let Some(hit) = hit
                && let Some(point) = hit.record.point
            {
                let one = StructuredFound {
                    hit,
                    point: [point.lon, point.lat],
                    support,
                    form,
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
        Ok(unique_hits(found))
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
        places: &[Vec<Place>],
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
        for places in places {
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

    pub(super) fn query_street_keys(&self, plan: &QueryPlan) -> Vec<String> {
        let words = plan.subject_texts();
        let mut keys = street_keys_of_context(self.documents.queries.tagger, &words);
        if plan.subject.iter().any(|word| word.corrected.is_some()) {
            let corrected = plan
                .subject
                .iter()
                .map(|word| word.corrected.clone().unwrap_or_else(|| word.text.clone()))
                .collect::<Vec<_>>();
            for key in street_keys_of_context(self.documents.queries.tagger, &corrected) {
                if !keys.contains(&key) {
                    keys.push(key);
                }
            }
        }
        keys
    }

    pub(super) fn list_support(
        &self,
        structured: &StructuredIndex,
        list: &structured::StreetList,
        places: &[Vec<Place>],
        supported: &mut Vec<(DocId, usize)>,
    ) {
        let here = places
            .iter()
            .map(|places| {
                places
                    .iter()
                    .filter(|place| place.country == list.country)
                    .collect::<Vec<_>>()
            })
            .filter(|places| !places.is_empty())
            .collect::<Vec<_>>();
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
        let mut range = structured::cell_ranges(list.len(), |at| {
            self.documents.doc_cell(structured.list_doc(list, at))
        });
        if cells.is_empty() {
            let extent = |places: &Vec<&Place>| {
                places
                    .iter()
                    .flat_map(|place| structured::box_rows(place.extent))
                    .map(|(row, west, east)| range((row << 16) | west, (row << 16) | east))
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
                    ranges.push(range(cell, cell));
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
                    .filter(|places| {
                        places
                            .iter()
                            .any(|place| structured.place_holds(place, cell, lon, lat))
                    })
                    .count();
                if support > 0 {
                    supported.push((doc, support));
                }
            }
        }
    }

    pub(super) fn structured_countries(
        stated: &StatedPlaces,
        filters: &Filters<'_>,
    ) -> Vec<String> {
        if filters.countries.is_empty() {
            stated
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
        let (mut lower, mut higher) =
            self.documents
                .estimator()
                .neighbours_of(&searcher, docs, ranking, number, |_| true)?;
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

fn gazetteer_places(
    structured: &StructuredIndex,
    stated: &StatedPlaces,
    countries: &[String],
) -> Vec<Vec<Place>> {
    [&stated.town, &stated.detail, &stated.region]
        .into_iter()
        .flatten()
        .map(|level| {
            level
                .names
                .iter()
                .flat_map(|name| {
                    let places = structured.places(&name.join(" "), countries);
                    let digits = name
                        .iter()
                        .any(|word| word.chars().any(|character| character.is_ascii_digit()));
                    if places.is_empty() && digits && name.len() > 1 {
                        structured.places(&name.concat(), countries)
                    } else {
                        places
                    }
                })
                .collect::<Vec<_>>()
        })
        .filter(|places| !places.is_empty())
        .collect()
}

fn unique_hits(found: Vec<StructuredFound>) -> Vec<TextSearchHit> {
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
    unique.into_iter().map(|found| found.hit).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::test_corpus::*;

    #[test]
    fn a_postcode_alone_can_locate_a_numbered_street_in_the_structured_index() {
        let dir = corpus("postal-street", |writer| {
            for (n, code, lon) in [
                (101, "41001", -81.),
                (102, "41002", -80.),
                (103, "41003", -79.),
            ] {
                writer
                    .add(&postcode_record(code, None, [lon, 40.]), None)
                    .expect("postcode");
                for (offset, road) in [(0, "Birch Lane"), (10, "Cedar Road")] {
                    let id = format!("osm:node:{}", n + offset);
                    write_located(
                        writer,
                        address_record(&id, "17", road, None, Some(code)),
                        [lon, 40.],
                        None,
                    );
                }
            }
        });
        let s = TextSearcher::open(&dir).expect("open");
        for (n, code) in [(101, "41001"), (102, "41002"), (103, "41003")] {
            for (offset, road) in [(0, "Birch Lane"), (10, "Cedar Road")] {
                let q = format!("17 {road} {code}");
                let id = format!("osm:node:{}", n + offset);
                assert_eq!(structured_answer(&s, &q), (vec![id.clone()], true), "{q}");
                for limit in [1, 5, 10] {
                    assert_eq!(top_ids_limited(&s, &q, limit)[0], id, "{q}");
                }
            }
        }
    }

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
            "7 Hauptstr Berlin",
        ] {
            assert_eq!(
                structured_answer(&structured, query),
                (top_ids_limited(&plain, query, 1), true),
                "{query}"
            );
        }
        for query in ["12 Queen Street", "10 Quen Street Toronto"] {
            assert_eq!(
                structured_answer(&structured, query),
                (top_ids_limited(&plain, query, 1), false),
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
