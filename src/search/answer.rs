use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Sought {
    Asked,
    StandIn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Precision {
    Exact,
    Range,
    Interpolation,
    Neighbour,
    Street,
    Postcode,
    Town,
    District,
    Region,
    Country,
}

impl Precision {
    pub(super) fn of(hit: &TextSearchHit, numbered: bool) -> Self {
        let estimated = hit
            .record
            .point
            .is_some_and(|point| point.precision == PointPrecision::Estimated);
        match Layer::parse(&hit.record.layer) {
            _ if !numbered => Self::Exact,
            Some(Layer::Postcode) => Self::Postcode,
            Some(Layer::Locality | Layer::Neighbourhood | Layer::Place) => Self::Town,
            Some(Layer::District) => Self::District,
            Some(Layer::Region) => Self::Region,
            Some(Layer::Country) => Self::Country,
            Some(Layer::Street) => Self::Street,
            Some(Layer::Interpolation) => match hit.matched.housenumber {
                Some(PartMatch::Matched | PartMatch::Partial) => Self::Interpolation,
                Some(PartMatch::Unmatched) | None => Self::Street,
            },
            Some(Layer::Address | Layer::Poi) | None => match hit.matched.housenumber {
                Some(PartMatch::Matched) => Self::Exact,
                Some(PartMatch::Partial) if estimated => Self::Neighbour,
                Some(PartMatch::Partial) => Self::Range,
                Some(PartMatch::Unmatched) | None => Self::Street,
            },
        }
    }

    fn is_coarse(self) -> bool {
        self >= Self::Postcode
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Grade {
    House,
    Place,
    Guess,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum TownFit {
    Own,
    Wider,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum StreetFit {
    Exact,
    Unwritten,
    Contradicts,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum HouseFit {
    Inside,
    Elsewhere,
}

fn on_road(hit: &TextSearchHit) -> Option<(&str, [f64; 2])> {
    hit.record
        .address
        .street
        .as_deref()
        .zip(hit.record.point)
        .map(|(street, point)| (street, [point.lon, point.lat]))
}

fn guesses_a_held_house(hit: &TextSearchHit, held: &[TextSearchHit]) -> bool {
    let guess = hit.record.layer == Layer::Address.as_str()
        && hit.record.source.derived_from.as_deref()
            == Some(crate::record::DERIVED_FROM_ADDRESS_RECORDS);
    let Some((street, at)) = on_road(hit).filter(|_| guess) else {
        return false;
    };
    held.iter().filter_map(on_road).any(|(house, house_at)| {
        road::same_road_near(street, at, house, house_at, road::ROAD_LINK_M)
    })
}

impl HouseFit {
    fn of(placement: Placement, precision: Precision, carries_house: bool) -> Self {
        if (placement.is_held() || placement == Placement::Silent)
            && precision <= Precision::Neighbour
            && carries_house
        {
            Self::Inside
        } else {
            Self::Elsewhere
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum PostcodeFit {
    Agrees,
    Silent,
    Contradicts,
}

impl PostcodeFit {
    fn of(agreement: Agreement) -> Self {
        match agreement {
            Agreement::Agrees => Self::Agrees,
            Agreement::Contradicts => Self::Contradicts,
            Agreement::Unstated | Agreement::Unknown => Self::Silent,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Ordered(pub(super) f32);

impl PartialEq for Ordered {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for Ordered {}

impl PartialOrd for Ordered {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Ordered {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other.0.total_cmp(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct AnswerKey {
    pub(super) sought: Sought,
    pub(super) placement: Placement,
    pub(super) grade: Grade,
    pub(super) house: HouseFit,
    pub(super) precision: Precision,
    pub(super) town: TownFit,
    pub(super) inside: Placement,
    pub(super) stand_in: bool,
    pub(super) container: u8,
    pub(super) names: u32,
    pub(super) dropped: u8,
    pub(super) street: StreetFit,
    pub(super) edits: u8,
    pub(super) unit: u8,
    pub(super) postcode: PostcodeFit,
    pub(super) ranked: Ordered,
    pub(super) reading: u8,
    pub(super) focus: u8,
    pub(super) marker: MarkerFit,
    pub(super) retrieved: u32,
    pub(super) record_id: RowIndex,
}

fn house_in_another_region(hit: &TextSearchHit) -> bool {
    hit.record.layer == Layer::Address.as_str()
        && hit.matched.housenumber == Some(PartMatch::Matched)
        && hit.matched.street == Some(PartMatch::Matched)
        && hit.matched.locality == Some(PartMatch::Matched)
        && hit.matched.region == Some(PartMatch::Unmatched)
}

impl AnswerKey {
    fn of(hit: &TextSearchHit, numbered: bool, street: StreetFit, focus: Option<[f64; 2]>) -> Self {
        let placement = match hit.placement {
            Placement::Held | Placement::Detail | Placement::Silent | Placement::Beside => {
                Placement::Held
            }
            Placement::Misstated | Placement::Outside
                if numbered && house_in_another_region(hit) =>
            {
                Placement::Held
            }
            Placement::Postcode if !numbered => Placement::Held,
            placement => placement,
        };
        let inside = if numbered { hit.placement } else { placement };
        let unit = match (hit.features.unit, &hit.record.address.unit) {
            (Some(true), _) => 0,
            (_, None) => 1,
            (_, Some(_)) => 2,
        };
        let precision = Precision::of(hit, numbered);
        Self {
            sought: Sought::Asked,
            placement,
            grade: Grade::Place,
            house: HouseFit::of(hit.placement, precision, true),
            precision,
            town: TownFit::Wider,
            inside,
            stand_in: false,
            container: 0,
            names: 0,
            dropped: hit.features.dropped_words,
            street,
            edits: hit.features.edits,
            unit,
            postcode: PostcodeFit::of(hit.features.postcode),
            ranked: Ordered(hit.signals.ranked),
            reading: hit.signals.reading,
            focus: focus_band_of(focus, hit.record.point).min(BIAS_BANDS as u8),
            marker: MarkerFit::Unmarked,
            retrieved: 0,
            record_id: hit.record_id,
        }
    }
}

impl AnswerKey {
    fn evidence(self) -> Self {
        Self {
            names: 0,
            focus: 0,
            marker: MarkerFit::Unmarked,
            retrieved: 0,
            record_id: 0,
            ..self
        }
    }
}

pub(super) struct Ranked {
    pub(super) key: AnswerKey,
    pub(super) hit: TextSearchHit,
    pub(super) numbered: bool,
}

impl TextSearcher {
    #[expect(
        clippy::too_many_arguments,
        reason = "the arguments are separate parts of one query"
    )]
    pub(super) fn rank_pool(
        &self,
        mut pool: Pool,
        readings: &[Reading],
        stated: &[StatedPlaces],
        numbered: Option<&QueryPlan>,
        focus: Option<[f64; 2]>,
        request: &Request,
        limit: usize,
    ) -> Result<Vec<Ranked>> {
        let judging = self.judging();
        let placer = judging.placer();
        let marker = readings
            .iter()
            .filter_map(|reading| reading.plan.house_number.as_ref()?.marker.as_ref())
            .reduce(|first, next| if first.written.is_none() { next } else { first })
            .cloned();
        let ranker = self.ranker.as_ref().filter(|_| numbered.is_some());
        let descriptors = readings
            .iter()
            .map(|reading| {
                judging.descriptors(reading.plan.subject.iter().map(|word| word.text.as_str()))
            })
            .collect::<Vec<_>>();
        if numbered.is_some()
            && let Some(first) = stated.first().filter(|places| {
                places
                    .town
                    .as_ref()
                    .is_some_and(|town| !town.ids.is_empty())
            })
        {
            for candidate in &mut pool.candidates {
                if candidate.reading == 0
                    || candidate.hit.placement.is_outside()
                    || Precision::of(&candidate.hit, true) != Precision::Street
                {
                    continue;
                }
                let verdict = placer.judge(first, &candidate.hit, request)?;
                if verdict.town == Some(Stand::Contradicts) {
                    candidate.hit.placement = verdict.placement;
                    candidate.hit.matched.locality = Some(PartMatch::Unmatched);
                }
            }
        }
        let mut placed_outside = PlacedOutside::default();
        for candidate in &pool.candidates {
            placed_outside.note(&candidate.hit, candidate.reading);
        }
        pool.candidates.retain(|candidate| {
            !placed_outside.by_earlier(&candidate.hit, candidate.reading, stated)
        });
        if let Some(plan) = numbered {
            let held = pool
                .candidates
                .iter()
                .filter(|candidate| {
                    !candidate.hit.placement.is_outside()
                        && Precision::of(&candidate.hit, true) == Precision::Exact
                        && carries_asked_house(plan, marker.as_ref(), &candidate.hit.record)
                })
                .map(|candidate| &candidate.hit)
                .cloned()
                .collect::<Vec<_>>();
            pool.candidates
                .retain(|candidate| !guesses_a_held_house(&candidate.hit, &held));
        }
        let any_numbered = readings
            .iter()
            .any(|reading| reading.plan.house_number.is_some());
        let found_inside = numbered.is_some_and(|plan| {
            pool.candidates.iter().any(|candidate| {
                !candidate.hit.placement.is_outside()
                    && candidate.hit.placement != Placement::Beside
                    && carries_asked_house(plan, marker.as_ref(), &candidate.hit.record)
            })
        });
        let house_held = any_numbered
            && pool.candidates.iter().any(|candidate| {
                candidate.hit.placement.is_held()
                    && Precision::of(&candidate.hit, true) <= Precision::Neighbour
            });
        let exact_address = numbered
            .filter(|plan| {
                !plan.context.is_empty() && plan.context.iter().all(ContextPart::is_postcode)
            })
            .and_then(|plan| {
                pool.candidates
                    .iter()
                    .map(|candidate| &candidate.hit)
                    .filter(|hit| {
                        !hit.placement.is_outside()
                            && hit.matched.housenumber == Some(PartMatch::Matched)
                            && hit.matched.street == Some(PartMatch::Matched)
                            && carries_asked_house(plan, marker.as_ref(), &hit.record)
                    })
                    .map(|hit| match hit.record.address.postcode {
                        None => PostcodeFit::Silent,
                        Some(_) => PostcodeFit::of(hit.features.postcode),
                    })
                    .min()
            });
        let asked = numbered;
        let mut best = HashMap::<RowIndex, Ranked>::new();
        for (at, candidate) in pool.candidates.into_iter().enumerate() {
            let Candidate {
                mut hit, reading, ..
            } = candidate;
            if hit.placement.is_outside()
                && !placer.keeps_outside(&stated[reading], &hit, numbered, found_inside, request)?
            {
                continue;
            }
            if let Some(ranker) = ranker {
                hit.signals.ranked = ranker.score(&hit);
            }
            let street = judging.street_fit(&descriptors[reading], &hit);
            let numbered = readings[reading].plan.house_number.is_some();
            let mut key = AnswerKey::of(&hit, numbered, street, focus);
            key.precision = Precision::of(&hit, numbered || any_numbered);
            if exact_address.is_some_and(|fit| {
                fit != PostcodeFit::Contradicts || hit.matched.postcode != Some(PartMatch::Matched)
            }) && hit
                .matched
                .street
                .is_some_and(|street| street != PartMatch::Matched)
            {
                key.sought = Sought::StandIn;
            }
            key.container = std::iter::once(&stated[reading])
                .chain(stated)
                .find_map(|places| places.container_depth(hit.record_id))
                .unwrap_or(0);
            if any_numbered {
                key.grade = if numbered
                    && key.precision <= Precision::Neighbour
                    && (street != StreetFit::Contradicts || hit.features.edits > 0)
                {
                    Grade::House
                } else if readings[..=reading]
                    .iter()
                    .all(|reading| reading.plan.house_number.is_none())
                {
                    Grade::Place
                } else {
                    Grade::Guess
                };
            }
            if numbered && placer.in_own_town(&stated[reading], &hit, request)? {
                key.town = TownFit::Own;
            }
            key.house = HouseFit::of(
                hit.placement,
                key.precision,
                asked.is_none_or(|plan| carries_asked_house(plan, marker.as_ref(), &hit.record)),
            );
            if house_held && key.precision > Precision::Neighbour {
                continue;
            }
            if let Some(marker) = &marker {
                key.marker = marker.fit(&hit.record);
            }
            key.retrieved = u32::try_from(at).unwrap_or(u32::MAX);
            match best.get(&hit.record_id) {
                Some(held) if held.key <= key => {}
                _ => {
                    best.insert(hit.record_id, Ranked { key, hit, numbered });
                }
            }
        }
        let mut ranked = best.into_values().collect::<Vec<_>>();
        ranked.sort_by_key(|ranked| ranked.key);
        ranked.truncate(limit);
        Ok(ranked)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the arguments are separate parts of one query"
    )]
    pub(super) fn order(
        &self,
        answers: Vec<Ranked>,
        named: Vec<TextSearchHit>,
        names: Option<&names::NameOrder>,
        plans: &[QueryPlan],
        options: &TextSearchOptions,
        depth: Depth,
        any_numbered: bool,
        request: &Request,
    ) -> Result<Vec<TextSearchHit>> {
        let first = named.len();
        let mut ranked = named
            .into_iter()
            .enumerate()
            .map(|(at, hit)| {
                let mut key = AnswerKey::of(&hit, false, StreetFit::Exact, options.focus);
                key.precision = Precision::of(&hit, any_numbered);
                if any_numbered {
                    key.grade = Grade::Guess;
                }
                key.house = HouseFit::of(hit.placement, key.precision, true);
                key.retrieved = u32::try_from(at).unwrap_or(u32::MAX);
                Ranked {
                    key,
                    hit,
                    numbered: false,
                }
            })
            .collect::<Vec<_>>();
        for mut answer in answers {
            answer.key.retrieved = answer
                .key
                .retrieved
                .saturating_add(u32::try_from(first).unwrap_or(u32::MAX));
            if !ranked
                .iter()
                .any(|held| held.hit.record_id == answer.hit.record_id)
            {
                ranked.push(answer);
            }
        }
        if let Some(order) = names {
            let (numbered, unnumbered): (Vec<_>, Vec<_>) =
                ranked.into_iter().partition(|ranked| ranked.numbered);
            let mut keys = unnumbered
                .iter()
                .map(|ranked| (ranked.hit.record_id, ranked.key))
                .collect::<HashMap<_, _>>();
            let mut hits = unnumbered.into_iter().map(|ranked| ranked.hit).collect();
            let unnamed = self.order_by_names(order, options, depth, &mut hits, request)?;
            ranked = numbered;
            ranked.extend(
                hits.into_iter()
                    .zip(unnamed)
                    .enumerate()
                    .map(|(at, (hit, unnamed))| {
                        let mut key = keys.remove(&hit.record_id).unwrap_or_else(|| {
                            let mut key =
                                AnswerKey::of(&hit, false, StreetFit::Exact, options.focus);
                            key.precision = Precision::of(&hit, any_numbered);
                            if any_numbered {
                                key.grade = Grade::Guess;
                            }
                            key
                        });
                        key.names = u32::try_from(at).unwrap_or(u32::MAX);
                        if unnamed {
                            key.sought = Sought::StandIn;
                        }
                        Ranked {
                            key,
                            hit,
                            numbered: false,
                        }
                    }),
            );
        }
        let mut finer = Vec::new();
        if ranked
            .iter()
            .any(|ranked| Precision::of(&ranked.hit, true).is_coarse())
        {
            for candidate in &ranked {
                if !Precision::of(&candidate.hit, true).is_coarse()
                    && !candidate.hit.placement.is_outside()
                {
                    finer.push(carried_words(&self.pack, &candidate.hit)?);
                }
            }
        }
        if !finer.is_empty() {
            let judging = self.judging();
            let placer = judging.placer();
            let stand_ins = StandIns::new(plans.iter());
            let mut area_words = HashMap::new();
            for candidate in &mut ranked {
                let hit = &candidate.hit;
                if !Precision::of(hit, true).is_coarse() {
                    continue;
                }
                let carried = carried_words(&self.pack, hit)?;
                let holding = self.areas_holding(hit.record_id)?;
                for &area in &holding {
                    if let std::collections::hash_map::Entry::Vacant(slot) = area_words.entry(area)
                    {
                        slot.insert(
                            name_words(&self.pack, area)?
                                .into_iter()
                                .collect::<HashSet<_>>(),
                        );
                    }
                }
                let beyond = stand_ins.beyond(
                    &placer,
                    &[usize::from(hit.signals.reading)],
                    hit,
                    |word| {
                        carried.contains(word)
                            || holding.iter().any(|area| area_words[area].contains(word))
                    },
                )?;
                if !beyond.is_empty()
                    && finer
                        .iter()
                        .any(|words| beyond.iter().all(|word| words.contains(word)))
                {
                    candidate.key.stand_in = true;
                    candidate.key.sought = Sought::StandIn;
                }
            }
        }
        if self.places {
            ranked.sort_by_key(|ranked| {
                (
                    ranked.key.sought,
                    ranked.key.placement,
                    ranked.hit.features.pass,
                    ranked.hit.features.dropped_words,
                    ranked.key.retrieved,
                )
            });
            rank_window::nearer_first(
                &mut ranked,
                options.focus,
                |ranked| &ranked.hit,
                |ranked| ranked.key.sought,
            );
        } else {
            ranked.sort_by_key(|ranked| ranked.key);
            rank_window::nearer_first(
                &mut ranked,
                options.focus,
                |ranked| &ranked.hit,
                |ranked| ranked.key.evidence(),
            );
        }
        Ok(ranked.into_iter().map(|ranked| ranked.hit).collect())
    }

    pub(crate) fn follow_stated(
        &self,
        options: &TextSearchOptions,
        hits: &mut Vec<TextSearchHit>,
        limit: usize,
    ) -> Result<()> {
        if !hits.first().is_some_and(|hit| hit.fallback) {
            return Ok(());
        }
        let plans = readings(
            &self.queries(),
            &clean_query(options.query.trim()),
            &[],
            Parses::All,
        )?
        .plans;
        self.stated_after(hits, &plans, options, limit)
    }

    fn namesake_towns_after_house(
        &self,
        hits: &mut Vec<TextSearchHit>,
        town: &placement::Stated,
        added: &[RowIndex],
        options: &TextSearchOptions,
    ) -> Result<()> {
        let alternative = |hit: &TextSearchHit| {
            hit.fallback
                && hit.record.layer == Layer::Street.as_str()
                && hit.matched.street == Some(PartMatch::Matched)
                && hit.matched.region == Some(PartMatch::Unmatched)
        };
        if !hits.iter().any(alternative) {
            return Ok(());
        }
        let locality = |hit: &TextSearchHit| {
            self.pack
                .boundary_context(hit.record_id)
                .map(|context| context.and_then(|c| c.admin_context.locality_record_id()))
        };
        let mut represented = added.iter().copied().collect::<HashSet<_>>();
        for hit in hits.iter() {
            if hit.record.layer == Layer::Locality.as_str() {
                represented.insert(hit.record_id);
            } else if hit.record.layer == Layer::Address.as_str()
                && let Some(id) = locality(hit)?
            {
                represented.insert(id);
            }
        }
        for hit in hits.split_off(1) {
            if alternative(&hit)
                && let Some(id) = locality(&hit)?
                && (hit.matched.locality == Some(PartMatch::Matched)
                    || town.ids.iter().any(|area| area.id == id))
            {
                if represented.insert(id) {
                    let mut place = TextSearchHit::of_record(id, self.pack.record_summary(id)?);
                    mark_place(&mut place);
                    place.matched = hit.matched;
                    place.matched.street = Some(PartMatch::Unmatched);
                    place.matched.locality = Some(PartMatch::Matched);
                    if self.in_scope(options, &place)? {
                        hits.push(place);
                    }
                }
            } else {
                hits.push(hit);
            }
        }
        Ok(())
    }

    pub(super) fn stated_after(
        &self,
        hits: &mut Vec<TextSearchHit>,
        plans: &[QueryPlan],
        options: &TextSearchOptions,
        limit: usize,
    ) -> Result<()> {
        let Some(top) = hits.first().filter(|hit| hit.fallback) else {
            return Ok(());
        };
        let Some(plan) = reading_of(plans, top) else {
            return Ok(());
        };
        let table = self.queries().place_table;
        let own = table.by_row(top.record_id)?;
        let tuple = self
            .pack
            .records()
            .header(top.record_id)?
            .context
            .map(|context| context.tuple_id);
        let judging = self.judging();
        let stated = judging.placer().resolve(plan, &[])?;
        let mut added = Vec::new();
        let mut written = Vec::new();
        for slot in [
            &stated.detail,
            &stated.town,
            &stated.district,
            &stated.region,
            &stated.region_town,
        ]
        .into_iter()
        .flatten()
        {
            if slot.ids.is_empty() || written.contains(&&slot.names) {
                continue;
            }
            written.push(&slot.names);
            let mut entries = Vec::new();
            let mut holds = false;
            for area in &slot.ids {
                let Some(id) = table.by_row(area.id)? else {
                    continue;
                };
                let extent = table.extent(id)?;
                holds |= match (own, tuple) {
                    (Some(own), _) => own == id || table.extent(own)?.intersects(&extent),
                    (None, Some(tuple)) => extent.contains(tuple),
                    (None, None) => true,
                };
                entries.push((std::cmp::Reverse(table.entry(id)?.importance), area.id));
            }
            entries.sort();
            if let Some(&(_, row)) = entries.first()
                && !holds
                && !added.contains(&row)
                && hits.first().is_none_or(|hit| hit.record_id != row)
            {
                added.push(row);
            }
        }
        if house_in_another_region(top)
            && let Some(town) = &stated.town
        {
            self.namesake_towns_after_house(hits, town, &added, options)?;
        }
        if added.is_empty() {
            return Ok(());
        }
        let mut at = 1;
        for row in added {
            let mut hit = if let Some(found) = hits.iter().position(|hit| hit.record_id == row) {
                hits.remove(found)
            } else {
                let hit = TextSearchHit::of_record(row, self.pack.record_summary(row)?);
                if !self.in_scope(options, &hit)? {
                    continue;
                }
                hit
            };
            mark_place(&mut hit);
            hits.insert(at, hit);
            at += 1;
        }
        hits.truncate(limit);

        Ok(())
    }

    pub(super) fn present(
        &self,
        hits: &mut Vec<TextSearchHit>,
        plans: &[QueryPlan],
        numbered: Numbered,
    ) -> Result<()> {
        let asks_number = numbered == Numbered::Yes;
        let judging = self.judging();
        let placer = judging.placer();
        let stand_ins = StandIns::new(plans.iter());
        let table = self.queries().place_table;
        let mut above = Vec::<(Vec<String>, u32)>::new();
        for hit in hits.iter_mut() {
            if reading_of(plans, hit).is_none() {
                continue;
            }
            let precision = Precision::of(hit, asks_number);
            let mut label = label_words(&hit.record);
            label.extend(own_codes(&self.pack, hit.record_id));
            let own = table.by_row(hit.record_id)?;
            let beyond = stand_ins.beyond(
                &placer,
                &[0, usize::from(hit.signals.reading)],
                hit,
                |word| label.contains(word),
            )?;
            let mut holds_explained = false;
            if let Some(own) = own
                && !beyond.is_empty()
            {
                let extent = table.extent(own)?;
                for (words, inner) in &above {
                    let held = table.extent(*inner)?;
                    holds_explained |= held.len() < extent.len()
                        && held.intersects(&extent)
                        && beyond.iter().all(|word| words.contains(word));
                }
            }
            if hit.placement.is_outside()
                || (asks_number && precision >= Precision::Street)
                || !(beyond.is_empty() || holds_explained)
            {
                hit.fallback = true;
            }
            if !hit.fallback
                && let Some(own) = own
            {
                above.push((label, own));
            }
        }
        if asks_number
            && hits.first().is_some_and(|hit| {
                !hit.fallback
                    && hit.matched.street == Some(PartMatch::Matched)
                    && hit.matched.region == Some(PartMatch::Matched)
            })
        {
            hits.retain(|hit| {
                !hit.placement.is_outside() || hit.matched.region != Some(PartMatch::Unmatched)
            });
        }
        capture_margin(hits, numbered);
        Ok(())
    }
}

struct StandIns<'p> {
    plans: Vec<&'p QueryPlan>,
    unnamed: Vec<std::cell::OnceCell<Vec<String>>>,
}

impl<'p> StandIns<'p> {
    fn new(plans: impl Iterator<Item = &'p QueryPlan>) -> Self {
        let plans = plans.collect::<Vec<_>>();
        let unnamed = plans.iter().map(|_| std::cell::OnceCell::new()).collect();
        Self { plans, unnamed }
    }

    fn unnamed(&self, placer: &Placer<'_, '_>, at: usize) -> Result<&[String]> {
        if let Some(words) = self.unnamed[at].get() {
            return Ok(words);
        }
        let words = placer
            .resolve(&place_as_written(self.plans[at]), &[])?
            .unnamed()
            .cloned()
            .collect();
        Ok(self.unnamed[at].get_or_init(|| words))
    }

    fn beyond(
        &self,
        placer: &Placer<'_, '_>,
        asked: &[usize],
        hit: &TextSearchHit,
        named: impl Fn(&String) -> bool,
    ) -> Result<Vec<String>> {
        if self.plans.is_empty() || !Precision::of(hit, true).is_coarse() {
            return Ok(Vec::new());
        }
        let held_region = self
            .plans
            .iter()
            .flat_map(|plan| &plan.context)
            .filter(|part| matches!(part.label, Label::Region | Label::Country))
            .flat_map(|part| &part.words)
            .filter(|_| hit.matched.region == Some(PartMatch::Matched))
            .collect::<Vec<_>>();
        let held = |word: &String| held_region.contains(&word);
        let mut beyond = Vec::new();
        for &at in asked {
            let at = if at < self.plans.len() { at } else { 0 };
            beyond.extend(
                self.unnamed(placer, at)?
                    .iter()
                    .filter(|word| !held(word) && !named(word))
                    .cloned(),
            );
            beyond.extend(asks_beyond(self.plans[at], held, &named));
        }
        Ok(beyond)
    }
}

fn mark_place(hit: &mut TextSearchHit) {
    hit.named_place = true;
    hit.fallback = true;
}

fn carried_words(pack: &pack::Reader, hit: &TextSearchHit) -> Result<Vec<String>> {
    let mut words = label_words(&hit.record);
    words.extend(name_words(pack, hit.record_id)?);
    Ok(words)
}

fn name_words(pack: &pack::Reader, record: RowIndex) -> Result<Vec<String>> {
    let mut words = Vec::new();
    for name in pack.records().names(record)? {
        words.extend(
            search_key(&name)
                .iter()
                .flat_map(|name| name.split_whitespace().map(str::to_string)),
        );
    }
    Ok(words)
}

fn place_as_written(plan: &QueryPlan) -> QueryPlan {
    let mut plan = plan.clone();
    if let Some(label) = plan
        .subject_part
        .0
        .filter(|label| *label == Label::Locality)
    {
        let words = std::mem::take(&mut plan.subject)
            .into_iter()
            .map(|word| word.text)
            .collect();
        plan.context.insert(
            0,
            ContextPart {
                label,
                words,
                corrected: None,
                respelt: false,
                split: plan.subject_part.1.0,
            },
        );
    }
    plan
}

fn asks_beyond(
    plan: &QueryPlan,
    held: impl Fn(&String) -> bool,
    named: impl Fn(&String) -> bool,
) -> Vec<String> {
    let street_or_poi = matches!(
        plan.subject_part.0,
        Some(Label::Street | Label::Other) | None
    );
    let asked = plan
        .subject
        .iter()
        .filter(|_| street_or_poi)
        .map(|word| &word.text)
        .chain(plan.unplaced.iter().map(|word| &word.text))
        .chain(&plan.unit_words)
        .filter(|word| !held(word))
        .cloned()
        .collect::<Vec<_>>();
    if asked.iter().any(&named) {
        return Vec::new();
    }
    asked
}

fn reading_of<'p>(plans: &'p [QueryPlan], hit: &TextSearchHit) -> Option<&'p QueryPlan> {
    plans
        .get(usize::from(hit.signals.reading))
        .or_else(|| plans.first())
}

fn own_codes(pack: &pack::Reader, record: RowIndex) -> Vec<String> {
    let mut codes = Vec::new();
    for code in [pack.subdivision_code(record), pack.plate_code(record)]
        .into_iter()
        .flatten()
    {
        codes.extend(search_key(code));
        codes.extend(
            code.split_once('-')
                .and_then(|(_, local)| search_key(local)),
        );
    }
    codes.extend(
        pack.country_code(record)
            .and_then(|code| search_key(code.as_str())),
    );
    codes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_breaks_ties_between_branches_without_overriding_stated_places() {
        use crate::search::test_corpus::{corpus, poi};

        let mut ids = Vec::new();
        let points = [[2.0, 48.0], [2.03, 48.0], [2.06, 48.0]];
        let dir = corpus("branches-by-focus", |writer| {
            for (id, point) in (1..).zip(points) {
                let branch = poi(id, "Linden Coffee", "amenity:cafe", point);
                ids.push(writer.add(&branch.into(), None).expect("branch"));
            }
        });
        let searcher = TextSearcher::open(&dir).expect("searcher").places();
        let hits = ids
            .iter()
            .map(|&id| {
                TextSearchHit::of_record(id, searcher.pack.record_summary(id).expect("record"))
            })
            .collect::<Vec<_>>();
        for order in [hits.clone(), hits.into_iter().rev().collect()] {
            for focus in [None, Some([40.0, 48.0])]
                .into_iter()
                .chain(points.map(Some))
            {
                let options = TextSearchOptions {
                    focus,
                    ..TextSearchOptions::new("Linden Coffee", 1)
                };
                let expected = points
                    .iter()
                    .position(|p| Some(*p) == focus)
                    .map_or(order[0].record_id, |i| ids[i]);
                let places = |hits| {
                    searcher
                        .order(
                            Vec::new(),
                            hits,
                            None,
                            &[],
                            &options,
                            Depth::Query,
                            false,
                            &Request::new(Budget::DEFAULT),
                        )
                        .expect("places")
                };
                assert_eq!(places(order.clone())[0].record_id, expected);
                let suggestions = reach::rank(
                    &searcher,
                    &options,
                    order.clone(),
                    Vec::new(),
                    &Caller::default(),
                    1,
                )
                .expect("suggestions");
                assert_eq!(suggestions[0].record_id, expected);
                let mut stated = order.clone();
                for hit in &mut stated {
                    if hit.record_id != ids[1] {
                        hit.placement = Placement::Outside;
                    }
                }
                assert_eq!(places(stated)[0].record_id, ids[1]);
            }
        }
    }

    #[test]
    fn a_focus_puts_the_nearer_namesake_first_and_never_overrides_a_stated_region() {
        use crate::record::{
            ObjectType, PlaceLayer, PlaceRecord, PoiRecord, Prominence, Record, SourceProvenance,
        };
        use crate::search::test_corpus::{boundary, chain, corpus, place_record, poi};

        let in_massachusetts = [-72.55, 42.12];
        let dir = corpus("springfields-by-focus", |writer| {
            let illinois = boundary(
                writer,
                PlaceLayer::Region,
                "Illinois",
                1,
                [-89.2, 40.0],
                None,
            );
            let massachusetts = boundary(
                writer,
                PlaceLayer::Region,
                "Massachusetts",
                2,
                [-71.8, 42.3],
                None,
            );
            let missouri = boundary(
                writer,
                PlaceLayer::Region,
                "Missouri",
                3,
                [-92.5, 38.4],
                None,
            );
            let mut town = |layer, id, at, importance, region| {
                let record = Record::Place(
                    layer,
                    PlaceRecord {
                        prominence: Prominence {
                            importance,
                            linked: true,
                            languages: 10,
                        },
                        wikidata: Some(u32::try_from(id).expect("id")),
                        ..place_record(
                            "Springfield",
                            "city",
                            at,
                            SourceProvenance::osm(ObjectType::Node, id),
                        )
                    },
                );
                writer
                    .add(&record, chain(&[(PlaceLayer::Region, region)]))
                    .expect("town");
            };
            town(PlaceLayer::Locality, 11, [-89.65, 39.8], 140, illinois);
            town(PlaceLayer::District, 12, [-93.29, 37.21], 130, missouri);
            town(PlaceLayer::Locality, 13, [-93.3, 37.2], 120, missouri);
            town(PlaceLayer::Locality, 14, [-72.59, 42.1], 100, massachusetts);
            for (id, at, importance, region) in [
                (21, [-89.64, 39.81], 140, illinois),
                (22, [-93.31, 37.22], 120, missouri),
                (24, [-72.58, 42.11], 100, massachusetts),
            ] {
                let hall = PoiRecord {
                    prominence: Prominence {
                        importance,
                        linked: true,
                        languages: 10,
                    },
                    wikidata: Some(u32::try_from(id).expect("id")),
                    ..poi(id, "Linden Hall", "tourism:museum", at)
                };
                writer
                    .add(&hall.into(), chain(&[(PlaceLayer::Region, region)]))
                    .expect("hall");
            }
        });
        let geocode = TextSearcher::open(&dir).expect("searcher");
        let places = geocode.places();
        let first = |route: &str, query: &str, focus: Option<[f64; 2]>| {
            let hits = match route {
                "geocode" | "places" => {
                    let searcher = if route == "places" { &places } else { &geocode };
                    searcher
                        .search(&TextSearchOptions {
                            focus,
                            ..TextSearchOptions::new(query, 5)
                        })
                        .expect("search")
                }
                _ => suggest_text(
                    &geocode,
                    &places,
                    &TextAutocompleteOptions {
                        focus,
                        ..TextAutocompleteOptions::new(query, 5)
                    },
                )
                .expect("suggest"),
            };
            hits.first().map(|hit| hit.record.id.clone())
        };
        let id = |id: i64| Some(format!("osm:node:{id}"));
        for (route, name, famous, near) in [
            ("geocode", "Springfield", 11, 14),
            ("autocomplete", "Springfield", 11, 14),
            ("places", "Linden Hall", 21, 24),
            ("autocomplete", "Linden Hall", 21, 24),
        ] {
            assert_eq!(
                first(route, name, None),
                id(famous),
                "{route} with no focus answers the best known {name}"
            );
            assert_eq!(
                first(route, name, Some(in_massachusetts)),
                id(near),
                "{route} from Massachusetts answers the {name} there"
            );
            if route != "autocomplete" {
                assert_eq!(
                    first(route, &format!("{name}, Illinois"), Some(in_massachusetts)),
                    id(famous),
                    "{route} from Massachusetts keeps the stated Illinois"
                );
            }
        }
    }

    #[test]
    fn the_nearer_namesake_leads_whatever_answer_sits_between_the_two() {
        use crate::search::test_corpus::{corpus, poi};

        let near = [2.0, 48.0];
        let mut ids = Vec::new();
        let dir = corpus("namesakes-apart", |writer| {
            for (id, name, point) in [
                (1, "Linden Coffee", [9.0, 48.0]),
                (2, "Linden Coffee Roasters", [9.5, 48.0]),
                (3, "Linden Coffee", near),
                (4, "Linden Coffee House", [10.0, 48.0]),
            ] {
                let branch = poi(id, name, "amenity:cafe", point);
                ids.push(writer.add(&branch.into(), None).expect("branch"));
            }
        });
        let geocode = TextSearcher::open(&dir).expect("searcher");
        let places = geocode.places();
        let hit = |at: usize| {
            TextSearchHit::of_record(
                ids[at],
                geocode.pack.record_summary(ids[at]).expect("record"),
            )
        };
        let options = TextSearchOptions {
            focus: Some(near),
            ..TextSearchOptions::new("Linden Coffee", 4)
        };
        for retrieved in [[0, 2, 1, 3], [0, 1, 2, 3], [0, 1, 3, 2], [1, 0, 3, 2]] {
            let hits = retrieved.map(hit).to_vec();
            let between = |found: Vec<TextSearchHit>| {
                let at = |id| found.iter().position(|hit| hit.record_id == id);
                assert!(
                    at(ids[2]) < at(ids[0]),
                    "retrieved as {retrieved:?} the nearer namesake follows the farther"
                );
                found
                    .iter()
                    .enumerate()
                    .filter(|(_, hit)| hit.record_id == ids[1] || hit.record_id == ids[3])
                    .map(|(at, hit)| (at, hit.record_id))
                    .collect::<Vec<_>>()
            };
            let kept = retrieved
                .iter()
                .enumerate()
                .filter(|(_, at)| **at == 1 || **at == 3)
                .map(|(seat, at)| (seat, ids[*at]))
                .collect::<Vec<_>>();
            let ordered = |searcher: &TextSearcher| {
                searcher
                    .order(
                        Vec::new(),
                        hits.clone(),
                        None,
                        &[],
                        &options,
                        Depth::Query,
                        false,
                        &Request::new(Budget::DEFAULT),
                    )
                    .expect("order")
            };
            assert_eq!(
                between(ordered(&places)),
                kept,
                "a place with other evidence keeps its seat"
            );
            between(ordered(&geocode));
            let suggestions = reach::rank(
                &geocode,
                &TextAutocompleteOptions {
                    focus: Some(near),
                    ..TextAutocompleteOptions::new("Linden Coffee", 4)
                },
                hits,
                Vec::new(),
                &Caller::default(),
                4,
            )
            .expect("suggestions");
            between(suggestions);
        }
    }

    #[test]
    fn ordering_only_places_does_not_reread_each_name_to_find_finer_answers() {
        use crate::record::{ObjectType, PlaceLayer};
        use crate::search::test_corpus::{corpus, place};
        let dir = corpus("coarse-place-order", |writer| {
            for id in 1..=64 {
                place(
                    writer,
                    PlaceLayer::Locality,
                    "Woodside",
                    ObjectType::Node,
                    id,
                    [id as f64, 40.0],
                    None,
                );
            }
        });
        let searcher = TextSearcher::open(&dir).expect("searcher");
        let plan = test_corpus::reading_plan(&searcher, "woodside/locality");
        for size in [8, 64] {
            let hits = (0..size)
                .map(|id| {
                    TextSearchHit::of_record(id, searcher.pack.record_summary(id).expect("record"))
                })
                .collect();
            let request = Request::new(Budget::DEFAULT);
            let found = searcher
                .order(
                    Vec::new(),
                    hits,
                    None,
                    std::slice::from_ref(&plan),
                    &TextSearchOptions::new("Woodside", 5),
                    Depth::Query,
                    false,
                    &request,
                )
                .expect("order");
            assert_eq!(found.len(), size as usize);
            assert!(
                request.read() < size,
                "read {} blocks to order {size} towns",
                request.read()
            );
        }
    }

    fn house_key(street: StreetFit, dropped: u8, record_id: RowIndex) -> AnswerKey {
        AnswerKey {
            sought: Sought::Asked,
            placement: Placement::Held,
            grade: Grade::House,
            house: HouseFit::Inside,
            precision: Precision::Exact,
            town: TownFit::Own,
            inside: Placement::Held,
            stand_in: false,
            container: 0,
            names: 0,
            dropped,
            street,
            edits: 0,
            unit: 1,
            postcode: PostcodeFit::Silent,
            ranked: Ordered(0.0),
            reading: 0,
            focus: 0,
            marker: MarkerFit::Unmarked,
            retrieved: 0,
            record_id,
        }
    }

    #[test]
    fn street_alternatives_stand_for_each_namesake_town_not_already_answered_by_a_house() {
        use crate::record::PlaceLayer::{Locality, Region};
        use crate::search::test_corpus::{
            address_record, boundary, chain, corpus, reading_plan, street_at, write_located,
        };
        let mut rows = Vec::new();
        let dir = corpus("street-town-alternatives", |writer| {
            for (i, state) in ["Indiana", "Ohio", "Kentucky", "Alabama"]
                .iter()
                .enumerate()
            {
                let id = i64::try_from(i).expect("index") * 10 + 1;
                let point = [-85.0, 35.0 + f64::from(u32::try_from(i).expect("index"))];
                let region = boundary(writer, Region, state, id, point, None);
                let town = boundary(
                    writer,
                    Locality,
                    "Fairview",
                    id + 1,
                    point,
                    chain(&[(Region, region)]),
                );
                let context = || chain(&[(Region, region), (Locality, town)]);
                let house = write_located(
                    writer,
                    address_record(
                        &format!("osm:node:{id}"),
                        "17",
                        "Orchard Road",
                        Some("Fairview"),
                        None,
                    ),
                    point,
                    context(),
                );
                let mut way = street_at(&format!("osm:way:{id}"), "Orchard Road", point);
                way.locality = Some("Fairview".into());
                let street = writer.add(&way.into(), context()).expect("street");
                rows.push((town, house, street, region));
            }
        });
        let searcher = TextSearcher::open(&dir).expect("searcher");
        let plan = reading_plan(
            &searcher,
            "17/house_number orchard/street road/street fairview/locality indiana/region",
        );
        let hit = |id| {
            let mut hit =
                TextSearchHit::of_record(id, searcher.pack.record_summary(id).expect("record"));
            hit.fallback = true;
            hit.placement = Placement::Outside;
            hit.matched.housenumber = Some(if hit.record.layer == Layer::Address.as_str() {
                PartMatch::Matched
            } else {
                PartMatch::Unmatched
            });
            hit.matched.street = Some(PartMatch::Matched);
            hit.matched.locality = Some(PartMatch::Matched);
            hit.matched.region = Some(PartMatch::Unmatched);
            hit
        };
        for a in 1..=3 {
            let b = a % 3 + 1;
            let c = b % 3 + 1;
            let hits = vec![
                hit(rows[a].1),
                hit(rows[b].1),
                hit(rows[a].2),
                hit(rows[b].2),
                hit(rows[c].2),
            ];
            let expected = [rows[a].1, rows[0].0, rows[0].3, rows[b].1, rows[c].0];
            for limit in 1..=7 {
                let mut answers = hits.clone();
                searcher
                    .stated_after(
                        &mut answers,
                        std::slice::from_ref(&plan),
                        &TextSearchOptions::new("", limit),
                        limit,
                    )
                    .expect("alternatives");
                assert_eq!(
                    answers.iter().map(|h| h.record_id).collect::<Vec<_>>(),
                    &expected[..limit.min(expected.len())]
                );
                assert!(answers.iter().all(|answer| answer.fallback));
            }
        }
        let hits = vec![
            hit(rows[1].1),
            hit(rows[2].1),
            hit(rows[1].2),
            hit(rows[2].2),
            hit(rows[3].2),
        ];
        let scoped = |options: TextSearchOptions| {
            let mut answers = hits.clone();
            searcher
                .stated_after(&mut answers, std::slice::from_ref(&plan), &options, 7)
                .expect("alternatives");
            answers.iter().map(|h| h.record_id).collect::<Vec<_>>()
        };
        assert_eq!(
            scoped(TextSearchOptions {
                bbox: Some(BoundingBox {
                    min_lon: -86.0,
                    min_lat: 35.5,
                    max_lon: -84.0,
                    max_lat: 37.5,
                }),
                ..TextSearchOptions::new("", 7)
            }),
            [rows[1].1, rows[2].1],
            "the stated town and region and the third namesake town lie outside the box"
        );
        assert_eq!(
            scoped(TextSearchOptions {
                layer: Some("locality".into()),
                ..TextSearchOptions::new("", 7)
            }),
            [rows[1].1, rows[0].0, rows[2].1, rows[3].0],
            "the stated region is not of the layer asked for"
        );
    }

    #[test]
    fn the_right_house_and_town_with_a_wrong_region_beat_a_partial_street_elsewhere() {
        use PartMatch::{Matched, Partial, Unmatched};
        let key = |placement, number, street, town, region| {
            let mut record = crate::search::test_corpus::street_summary();
            record.layer = Layer::Address.as_str().to_string();
            let mut hit = TextSearchHit::of_record(1, record);
            hit.placement = placement;
            hit.matched.housenumber = Some(number);
            hit.matched.street = Some(street);
            hit.matched.locality = Some(town);
            hit.matched.region = Some(region);
            let mut key = AnswerKey::of(&hit, true, StreetFit::Exact, None);
            if town == Matched {
                key.town = TownFit::Own;
            }
            key
        };
        let inside = key(Placement::Held, Matched, Matched, Matched, Matched);
        let nearby = key(Placement::Beside, Matched, Partial, Unmatched, Matched);
        for placement in [Placement::Misstated, Placement::Outside] {
            for number in [Matched, Partial] {
                for street in [Matched, Partial] {
                    for town in [Matched, Unmatched] {
                        let house = key(placement, number, street, town, Unmatched);
                        assert!(inside < house);
                        assert_eq!(
                            house < nearby,
                            [number, street, town] == [Matched; 3],
                            "{house:?}"
                        );
                        assert_eq!(house.inside, placement);
                    }
                }
            }
        }
    }

    #[test]
    fn a_house_that_leaves_fewer_written_words_unexplained_comes_first_in_its_placement() {
        let mut keys = [
            house_key(StreetFit::Exact, 3, 1),
            house_key(StreetFit::Unwritten, 1, 2),
        ];
        keys.sort();
        assert_eq!(keys.map(|key| key.record_id), [2, 1]);
    }
}
