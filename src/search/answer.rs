use super::*;

pub(super) const MIN_SCORE: Score = 0.001;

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
        if matches!(
            placement,
            Placement::Held | Placement::Detail | Placement::Silent
        ) && precision <= Precision::Neighbour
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
    pub(super) house: HouseFit,
    pub(super) precision: Precision,
    pub(super) inside: Placement,
    pub(super) names: u32,
    pub(super) street: StreetFit,
    pub(super) edits: u8,
    pub(super) dropped: u8,
    pub(super) unit: u8,
    pub(super) postcode: PostcodeFit,
    pub(super) ranked: Ordered,
    pub(super) reading: u8,
    pub(super) focus: u8,
    pub(super) retrieved: u32,
    pub(super) record_id: RowIndex,
}

impl AnswerKey {
    fn of(hit: &TextSearchHit, numbered: bool, street: StreetFit, focus: Option<[f64; 2]>) -> Self {
        let placement = match hit.placement {
            Placement::Held | Placement::Detail | Placement::Silent | Placement::Beside => {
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
            house: HouseFit::of(hit.placement, precision, true),
            precision,
            inside,
            names: 0,
            street,
            edits: hit.features.edits,
            dropped: hit.features.dropped_words,
            unit,
            postcode: if hit.features.postcode == Agreement::Agrees {
                PostcodeFit::Agrees
            } else {
                PostcodeFit::Silent
            },
            ranked: Ordered(hit.signals.ranked),
            reading: hit.signals.reading,
            focus: focus_band_of(focus, hit.record.point).min(BIAS_BANDS as u8),
            retrieved: 0,
            record_id: hit.record_id,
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
        session: &Session,
        limit: usize,
    ) -> Result<Vec<Ranked>> {
        let judging = self.judging();
        let placer = judging.placer();
        let ranker = self.ranker.as_ref().filter(|_| numbered.is_some());
        let descriptors = readings
            .iter()
            .map(|reading| {
                judging.descriptors(reading.plan.subject.iter().map(|word| word.text.as_str()))
            })
            .collect::<Vec<_>>();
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
                        && carries_asked_house(plan, &candidate.hit.record)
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
                    && carries_asked_house(plan, &candidate.hit.record)
            })
        });
        let house_held = any_numbered
            && pool.candidates.iter().any(|candidate| {
                matches!(candidate.hit.placement, Placement::Held | Placement::Detail)
                    && Precision::of(&candidate.hit, true) <= Precision::Neighbour
            });
        let asked = numbered;
        let mut best = HashMap::<RowIndex, Ranked>::new();
        for (at, candidate) in pool.candidates.into_iter().enumerate() {
            let Candidate {
                mut hit, reading, ..
            } = candidate;
            if hit.placement.is_outside()
                && !placer.keeps_outside(&stated[reading], &hit, numbered, found_inside, session)?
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
            key.house = HouseFit::of(
                hit.placement,
                key.precision,
                asked.is_none_or(|plan| carries_asked_house(plan, &hit.record)),
            );
            if house_held && key.precision > Precision::Neighbour {
                continue;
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

    pub(super) fn order(
        &self,
        answers: Vec<Ranked>,
        named: Vec<TextSearchHit>,
        names: Option<&names::NameOrder>,
        options: &TextSearchOptions,
        depth: Depth,
        any_numbered: bool,
    ) -> Result<Vec<TextSearchHit>> {
        let first = named.len();
        let mut ranked = named
            .into_iter()
            .enumerate()
            .map(|(at, hit)| {
                let mut key = AnswerKey::of(&hit, false, StreetFit::Exact, options.focus);
                key.precision = Precision::of(&hit, any_numbered);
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
            let unnamed = self.order_by_names(order, options, depth, &mut hits)?;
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
        } else {
            ranked.sort_by_key(|ranked| ranked.key);
        }
        Ok(ranked.into_iter().map(|ranked| ranked.hit).collect())
    }

    pub(super) fn present(
        &self,
        hits: &mut [TextSearchHit],
        plans: &[QueryPlan],
        numbered: Numbered,
    ) -> Result<()> {
        let asks_number = numbered == Numbered::Yes;
        let judging = self.judging();
        let placer = judging.placer();
        for hit in hits.iter_mut() {
            let Some(plan) = reading_of(plans, hit) else {
                continue;
            };
            let precision = Precision::of(hit, asks_number);
            let label = label_words(&hit.record);
            let coarse = Precision::of(hit, true).is_coarse();
            let held_region = plans
                .iter()
                .flat_map(|plan| &plan.context)
                .filter(|part| matches!(part.label, Label::Region | Label::Country))
                .flat_map(|part| &part.words)
                .filter(|_| hit.matched.region == Some(PartMatch::Matched))
                .collect::<Vec<_>>();
            let held = |word: &String| held_region.contains(&word);
            let named = |word: &String| label.contains(word);
            let mut asked_beyond_the_area = false;
            if coarse {
                for plan in plans.first().into_iter().chain([plan]) {
                    let unnamed = placer
                        .resolve(&place_as_written(plan), &[])?
                        .unnamed()
                        .any(|word| !held(word) && !named(word));
                    asked_beyond_the_area |= unnamed || asks_beyond(plan, held, named);
                }
            }
            let area_for_a_street_or_poi = coarse && asked_beyond_the_area;
            if hit.placement.is_outside()
                || (asks_number && precision >= Precision::Street)
                || area_for_a_street_or_poi
            {
                hit.fallback = true;
            }
        }
        rate(self.confidence.as_ref(), hits, numbered);
        let mut weights = Weights::new(self);
        for hit in hits.iter_mut() {
            hit.score = match reading_of(plans, hit) {
                Some(plan) => weights.relevance(plan, hit)?,
                None => 1.0,
            };
        }
        never_rising(hits);
        Ok(())
    }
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
) -> bool {
    let street_or_poi = matches!(
        plan.subject_part.0,
        Some(Label::Street | Label::Other) | None
    );
    let mut asked = plan
        .subject
        .iter()
        .filter(|_| street_or_poi)
        .map(|word| &word.text)
        .chain(plan.unplaced.iter().map(|word| &word.text))
        .chain(&plan.unit_words)
        .filter(|word| !held(word))
        .peekable();
    asked.peek().is_some() && asked.all(|word| !named(word))
}

fn reading_of<'p>(plans: &'p [QueryPlan], hit: &TextSearchHit) -> Option<&'p QueryPlan> {
    plans
        .get(usize::from(hit.signals.reading))
        .or_else(|| plans.first())
}

pub(super) fn never_rising(hits: &mut [TextSearchHit]) {
    let mut above: Score = 1.0;
    for hit in hits {
        hit.score = hit.score.min(above).max(MIN_SCORE);
        above = hit.score;
    }
}

pub(super) struct Weights<'s> {
    searcher: &'s TextSearcher,
    documents: f32,
    held: HashMap<(bool, String), f32>,
    typing: bool,
}

impl<'s> Weights<'s> {
    pub(super) fn new(searcher: &'s TextSearcher) -> Self {
        Self {
            documents: searcher.reader.searcher().num_docs() as f32,
            searcher,
            held: HashMap::new(),
            typing: false,
        }
    }

    pub(super) fn typing(searcher: &'s TextSearcher) -> Self {
        Self {
            typing: true,
            ..Self::new(searcher)
        }
    }

    fn weight(&mut self, place: bool, word: &str) -> Result<f32> {
        if let Some(weight) = self.held.get(&(place, word.to_string())) {
            return Ok(*weight);
        }
        let fields = &self.searcher.fields;
        let field = if place {
            fields.context_text
        } else {
            fields.content_text
        };
        let frequency = self.searcher.queries().doc_freq(
            &self.searcher.reader.searcher(),
            &Term::from_field_text(field, word),
        )? as f32;
        let weight = (1.0 + (self.documents - frequency + 0.5) / (frequency + 0.5))
            .ln()
            .max(0.0);
        self.held.insert((place, word.to_string()), weight);
        Ok(weight)
    }

    pub(super) fn relevance(&mut self, plan: &QueryPlan, hit: &TextSearchHit) -> Result<Score> {
        let label = label_words(&hit.record);
        let forms = label
            .iter()
            .map(|label| lattice::other_forms(label))
            .collect::<Vec<_>>();
        let typing = self.typing;
        let carried = |text: &str| {
            label.iter().zip(&forms).any(|(label, forms)| {
                label == text
                    || forms.iter().any(|form| form == text)
                    || (typing && label.starts_with(text))
            })
        };
        let credit = |part: Option<PartMatch>| match part {
            Some(PartMatch::Matched) => 1.0,
            Some(PartMatch::Partial) => CORRECTED_BOOST,
            Some(PartMatch::Unmatched) | None => 0.0,
        };
        let (mut counted, mut total) = (0.0, 0.0);
        for word in &plan.subject {
            let weight = self.weight(false, &word.text)?;
            total += weight;
            counted += weight
                * if carried(&word.text) || word.corrected.as_deref().is_some_and(carried) {
                    1.0
                } else if label
                    .iter()
                    .any(|label| typo_distance(&word.text, label).is_some())
                {
                    CORRECTED_BOOST
                } else {
                    0.0
                };
        }
        if let Some(number) = &plan.house_number {
            let weight = self.weight(false, &number.text)?;
            total += weight;
            counted += weight * credit(hit.matched.housenumber);
        }
        for word in &plan.unit_words {
            let weight = self.weight(false, word)?;
            total += weight;
            counted += weight * credit(hit.matched.unit);
        }
        for part in &plan.context {
            let stand = match part.label {
                Label::Locality => hit.matched.locality,
                Label::Region => hit.matched.region,
                Label::Postcode => hit.matched.postcode,
                Label::Country => hit.matched.country,
                Label::HouseNumber | Label::Unit | Label::Street | Label::Other => None,
            };
            for word in &part.words {
                let weight = self.weight(true, word)?;
                total += weight;
                counted += weight
                    * match stand {
                        Some(PartMatch::Matched | PartMatch::Partial) => 1.0,
                        Some(PartMatch::Unmatched) => 0.0,
                        None => f32::from(u8::from(carried(word))),
                    };
            }
        }
        Ok(if total > 0.0 { counted / total } else { 1.0 })
    }
}
