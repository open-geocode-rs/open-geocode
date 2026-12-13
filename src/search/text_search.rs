use super::bounded::Scope;
use super::placement::{Area, Tier};
use super::*;

const POINT_TOWN_REACH_M: f64 = 15_000.0;

#[derive(Debug, Clone)]
pub(super) struct Reach {
    pub(super) scope: Scope,
    pub(super) inputs: Scope,
    pub(super) bounds: Vec<BoundingBox>,
    lenient: bool,
    estimate: bool,
}

fn around([lon, lat]: [f64; 2], radius_m: f64) -> BoundingBox {
    const METRES_PER_DEGREE: f64 = 110_000.0;
    let lat_span = radius_m / METRES_PER_DEGREE;
    let min_lat = (lat - lat_span).max(-90.0);
    let max_lat = (lat + lat_span).min(90.0);
    let cos = min_lat
        .abs()
        .max(max_lat.abs())
        .to_radians()
        .cos()
        .max(0.01);
    let lon_span = (lat_span / cos).min(180.0);
    BoundingBox {
        min_lon: (lon - lon_span).max(-180.0),
        min_lat,
        max_lon: (lon + lon_span).min(180.0),
        max_lat,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Retrieval {
    Structured,
    TextOnly,
}

pub(super) fn judging_readings<'s>(
    readings: &[Reading],
    stated: &'s [StatedPlaces],
) -> Vec<&'s StatedPlaces> {
    let nesting = readings
        .iter()
        .zip(stated)
        .filter(|(reading, _)| reading.nesting == PlaceNesting::Nested)
        .map(|(_, stated)| stated)
        .collect::<Vec<_>>();
    if nesting.is_empty() {
        stated.iter().take(1).collect()
    } else {
        nesting
    }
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
        let mut parsed_query = readings(&self.queries(), query_text, context, parses)?;
        let text_count = parsed_query.text_count;
        let explanation = parsed_query.explanation.take();
        let mut readings = parsed_query.into_readings();
        if !self.places
            && number_reading::has_block_marker(query_text)
            && let Some(first) = readings.first_mut()
            && let Some(line) = self
                .listing()
                .readings_as_stored(query_text)
                .into_iter()
                .find(|line| !line.partial && !line.streets.is_empty())
        {
            line.recover_block(&mut first.plan);
        }
        let Some(first_plan) = readings.first().map(|reading| &reading.plan) else {
            return Err(Error::UnparsableQuery {
                query: query_text.to_string(),
            });
        };
        crate::stop::check()?;
        let numbered = Numbered::of(first_plan);
        let mut order = match (numbered, readings.first().map(|reading| &reading.pieces)) {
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
        if let Some(order) = &mut order {
            let judging = judging_readings(&readings, &stated);
            order.judge_found(
                |hit| {
                    let mut best = None;
                    for stated in &judging {
                        let placement = placer.judge(stated, hit, request)?.placement;
                        best = Some(best.map_or(placement, |held: Placement| held.min(placement)));
                    }
                    Ok(best.unwrap_or_default())
                },
                |record| self.place_tier(record),
            )?;
        }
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
            let listing = !self.places
                && (retrieval == Retrieval::Structured || parses == Parses::AddressLine)
                && query_text.chars().any(lattice::is_unspaced);
            let listed = if listing {
                self.japanese_listing(
                    &JapaneseListing {
                        query: query_text,
                        readings: &readings,
                        stated: &stated,
                        filters,
                        request,
                    },
                    &mut pool,
                )?
            } else {
                JapaneseListed::default()
            };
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
            if listing {
                self.japanese_places(
                    &JapaneseListing {
                        query: query_text,
                        readings: &readings,
                        stated: &stated,
                        filters,
                        request,
                    },
                    listed,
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
            let reach = self.reach(&stated[index], request)?;
            let mut estimate = true;
            for attempt in Attempt::ALL {
                if !attempt.searches(&reading.plan)
                    || (attempt == Attempt::Open
                        && (!reach.lenient || pool.found_inside(readings, index + 1)))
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
                    } = self.search_plan_in(
                        &plan,
                        &stated[index],
                        attempt,
                        &Reach {
                            estimate: estimate && attempt == Attempt::Scoped,
                            ..reach.clone()
                        },
                        search,
                        request,
                        &mut *accept,
                    )?;
                    if attempt == Attempt::Scoped {
                        estimate = false;
                    }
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

    pub(super) fn reach(&self, stated: &StatedPlaces, request: &Request) -> Result<Reach> {
        let table = &self.place_table;
        let entries = |ids: &[Area]| -> Result<Option<Vec<Area>>> {
            if ids.is_empty() || ids.iter().any(|area| area.point) {
                return Ok(None);
            }
            for area in ids {
                if table.by_row(area.id)?.is_none() {
                    return Ok(None);
                }
            }
            Ok(Some(ids.to_vec()))
        };
        let region = match (&stated.region, &stated.region_town) {
            (Some(region), None) => entries(&region.ids)?,
            (Some(region), Some(town)) => {
                entries(&region.ids)?
                    .zip(entries(&town.ids)?)
                    .map(|(mut region, town)| {
                        region.extend(town);
                        region
                    })
            }
            (None, _) => None,
        };
        let homes = match &stated.town {
            Some(town) if !town.ids.is_empty() && town.ids.iter().all(|area| !area.point) => {
                let mut homes = Vec::new();
                for &home in self.judging().placer().home_areas(town, request)?.iter() {
                    if table.by_row(home)?.is_some() {
                        homes.push(Area {
                            id: home,
                            tier: Tier::District,
                            point: false,
                        });
                    }
                }
                homes
            }
            _ => Vec::new(),
        };
        let scope = Scope::new(
            Arc::clone(&self.pack),
            Arc::clone(&self.place_table),
            region
                .iter()
                .cloned()
                .chain((!homes.is_empty()).then(|| homes.clone()))
                .collect(),
        );
        let mut town = Vec::new();
        for area in stated.town.iter().flat_map(|town| &town.ids) {
            if table.by_row(area.id)?.is_none() {
                town.clear();
                break;
            }
            town.push(*area);
        }
        let inputs = Scope::new(
            Arc::clone(&self.pack),
            Arc::clone(&self.place_table),
            region
                .iter()
                .cloned()
                .chain((!town.is_empty()).then_some(town))
                .collect(),
        );
        let resolved = [
            &stated.region,
            &stated.district,
            &stated.detail,
            &stated.region_town,
        ]
        .into_iter()
        .flatten()
        .any(|place| !place.ids.is_empty());
        let mut points = Vec::new();
        let mut outlines = Vec::new();
        if let Some(town) = stated
            .town
            .as_ref()
            .filter(|_| stated.nesting != PlaceNesting::Apart)
        {
            for area in &town.ids {
                if !scope.holds_record(area.id) {
                    continue;
                }
                if area.point {
                    let (_, lon, lat) = self.pack.records().point(area.id)?;
                    points.push(around([lon, lat], POINT_TOWN_REACH_M));
                } else if let Some(entry) = table.by_row(area.id)? {
                    outlines.extend(bounding_box(table.entry(entry)?.bbox));
                }
            }
        }
        let lenient = match &stated.town {
            Some(town) if town.ids.is_empty() => true,
            Some(_) => !points.is_empty() || !homes.is_empty(),
            None => !resolved,
        };
        let mut area = None::<BoundingBox>;
        for place in region.iter().flatten() {
            let Some(entry) = table.by_row(place.id)? else {
                continue;
            };
            let Some(bbox) = bounding_box(table.entry(entry)?.bbox) else {
                continue;
            };
            area = Some(match area {
                Some(held) => BoundingBox {
                    min_lon: held.min_lon.min(bbox.min_lon),
                    min_lat: held.min_lat.min(bbox.min_lat),
                    max_lon: held.max_lon.max(bbox.max_lon),
                    max_lat: held.max_lat.max(bbox.max_lat),
                },
                None => bbox,
            });
        }
        let bounds = if points.is_empty() {
            area.into_iter().collect()
        } else {
            points.extend(outlines);
            points
        };
        Ok(Reach {
            scope,
            inputs,
            bounds,
            lenient,
            estimate: true,
        })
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
        let open = Scope::new(
            Arc::clone(&self.pack),
            Arc::clone(&self.place_table),
            Vec::new(),
        );
        let reach = Reach {
            scope: open.clone(),
            inputs: open,
            bounds: Vec::new(),
            lenient: true,
            estimate: true,
        };
        self.search_plan_in(plan, stated, attempt, &reach, search, request, accept)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the arguments are separate parts of one query"
    )]
    fn search_plan_in(
        &self,
        plan: &QueryPlan,
        stated: &StatedPlaces,
        attempt: Attempt,
        reach: &Reach,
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
        let mut query = self.queries().build_query(plan, pass, filters, &areas)?;
        if attempt == Attempt::Open {
            if !reach.bounds.is_empty() {
                query = Box::new(self.queries().bounded(query, &reach.bounds));
            }
            query = reach.scope.wrap(query, Arc::clone(&self.columns));
        }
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
            && reach.estimate
            && !reach.inputs.is_empty()
            && plan.house_number.is_some()
            && !candidates.iter().any(|hit| hit.signals.house_level)
            && filters
                .named_layer()
                .is_none_or(|layer| layer == Layer::Address.as_str());
        if estimated {
            let neighbouring = self
                .place_between_neighbours(plan, pass, &ranking, &areas, filters, reach, request)?
                .map_or(Ok(None), |hit| {
                    keep(&hit).map(|allowed| allowed.then_some(hit))
                })?;
            if let Some(hit) = neighbouring {
                candidates.insert(0, hit);
            } else if !self.pack.tiger_ranges.is_empty() && plan.unit.is_none() {
                let mut unique = None;
                for street in candidates
                    .iter()
                    .chain(&range_seeds)
                    .filter(|street| reach.inputs.holds_record(street.record_id))
                {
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

fn bounding_box(bbox: [i32; 4]) -> Option<BoundingBox> {
    let [west, south, east, north] = bbox.map(dequantize);
    (west < east && south < north).then_some(BoundingBox {
        min_lon: west,
        min_lat: south,
        max_lon: east,
        max_lat: north,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::LazyLock;

    use super::*;
    use crate::pack::fixture::PackFixture;
    use crate::record::PlaceLayer::{Locality, Region};
    use crate::search::test_corpus::{
        address_record, chain, corpus, line, place, street_record, write_located,
    };
    use crate::test_support::TempDir;

    static SCOPED: LazyLock<TempDir> = LazyLock::new(|| corpus("search-scoped", write_scoped));

    fn write_scoped(writer: &mut PackFixture) {
        let alda = place(
            writer,
            Region,
            "Alda",
            ObjectType::Relation,
            19501,
            [10.0, 50.0],
            None,
        );
        let brava = place(
            writer,
            Region,
            "Brava",
            ObjectType::Relation,
            19502,
            [10.3, 50.0],
            None,
        );
        let in_alda = place(
            writer,
            Locality,
            "Springfield",
            ObjectType::Relation,
            19503,
            [10.0, 50.0],
            chain(&[(Region, alda)]),
        );
        let in_brava = place(
            writer,
            Locality,
            "Springfield",
            ObjectType::Relation,
            19504,
            [10.3, 50.0],
            chain(&[(Region, brava)]),
        );
        for (id, number, at, town, region) in [
            (19510, "90", [10.0, 50.0], in_alda, alda),
            (19511, "110", [10.0, 50.001], in_alda, alda),
            (19512, "100", [10.3, 50.0], in_brava, brava),
            (19513, "104", [10.3, 50.0002], in_brava, brava),
        ] {
            write_located(
                writer,
                address_record(
                    &format!("osm:node:{id}"),
                    number,
                    "Main Street",
                    Some("Springfield"),
                    None,
                ),
                at,
                chain(&[(Region, region), (Locality, town)]),
            );
        }
        for (id, lon, town, region) in
            [(19514, 10.0, in_alda, alda), (19515, 10.3, in_brava, brava)]
        {
            let mut street = street_record(&format!("osm:way:{id}"), "Main Street");
            street.locality = Some("Springfield".to_string());
            street.geometry = line(lon, [49.999, 50.002]);
            street.representative_point = [lon, 50.0];
            writer
                .add(&street.into(), chain(&[(Region, region), (Locality, town)]))
                .expect("street");
        }
        let ashby = place(
            writer,
            Locality,
            "Ashby",
            ObjectType::Node,
            19520,
            [10.0, 51.0],
            chain(&[(Region, alda)]),
        );
        let house = |writer: &mut PackFixture, id: i64, at: [f64; 2], region: RowIndex| {
            write_located(
                writer,
                address_record(&format!("osm:node:{id}"), "7", "Oak Lane", None, None),
                at,
                chain(&[(Region, region)]),
            );
        };
        house(writer, 19522, [10.05, 51.0], brava);
        let mut elm = street_record("osm:way:19523", "Elm Road");
        elm.locality = Some("Ashby".to_string());
        elm.geometry = line(10.0, [51.0, 51.001]);
        elm.representative_point = [10.0, 51.0];
        writer
            .add(&elm.into(), chain(&[(Region, alda), (Locality, ashby)]))
            .expect("street");
        house(writer, 19521, [10.01, 51.0], alda);
        writer.set_context_names(
            [
                (alda, "Alda"),
                (brava, "Brava"),
                (in_alda, "Springfield"),
                (in_brava, "Springfield"),
                (ashby, "Ashby"),
            ]
            .into_iter()
            .map(|(id, name)| (id, vec![name.to_string()]))
            .collect(),
        );
    }

    fn scoped_text() -> TextSearcher {
        TextSearcher::open(&*SCOPED)
            .expect("searcher")
            .without_structured()
    }

    #[test]
    fn an_estimate_is_never_built_from_a_neighbour_outside_the_stated_place() {
        let hits = scoped_text()
            .search(&TextSearchOptions::new(
                "102 Main Street, Springfield, Alda",
                5,
            ))
            .expect("search");
        let first = hits.first().expect("an answer");
        let point = first.record.point.expect("a point");
        assert!(
            !first.fallback && point.lon < 10.1 && (50.0..=50.001).contains(&point.lat),
            "{:?}",
            hits.iter()
                .map(|hit| (&hit.record.label, hit.fallback, hit.record.point))
                .collect::<Vec<_>>()
        );
    }

    const NEIGHBOUR_HOUSES: usize = 12_000;

    static CROWDED: LazyLock<TempDir> = LazyLock::new(|| {
        corpus("search-crowded-street", |writer| {
            let alda = place(
                writer,
                Region,
                "Alda",
                ObjectType::Relation,
                39501,
                [10.0, 50.0],
                None,
            );
            let town = place(
                writer,
                Locality,
                "Springfield",
                ObjectType::Relation,
                39502,
                [10.0, 50.0],
                chain(&[(Region, alda)]),
            );
            for at in 0..NEIGHBOUR_HOUSES {
                write_located(
                    writer,
                    address_record(
                        &format!("osm:node:{}", 39_600 + at),
                        &(2 * at + 11).to_string(),
                        "Main Street",
                        Some(["Springfield", "Ogdenville"][at % 2]),
                        None,
                    ),
                    [10.0 + (at % 100) as f64 * 0.0001, 50.0],
                    chain(&[(Region, alda), (Locality, town)]),
                );
            }
            writer.set_context_names(
                [(alda, "Alda"), (town, "Springfield")]
                    .into_iter()
                    .map(|(id, name)| (id, vec![name.to_string()]))
                    .collect(),
            );
        })
    });

    #[test]
    fn a_search_stops_reading_records_at_the_request_read_budget() {
        let searcher = TextSearcher::open(&*CROWDED)
            .expect("searcher")
            .without_structured();
        let options = TextSearchOptions::new("8 Main Street, Springfield, Alda", 5);
        let unbounded = Request::new(Budget::UNLIMITED);
        searcher
            .search_within(&options, &unbounded)
            .expect("search");
        let unbounded = unbounded.read();
        let request = Request::new(Budget {
            reads: 1_000,
            ..Budget::DEFAULT
        });
        searcher.search_within(&options, &request).expect("search");
        assert!(
            unbounded > 10_000 && request.read() <= 2_000,
            "unbounded read {unbounded}, bounded read {}",
            request.read()
        );
    }

    #[test]
    fn the_house_number_estimate_stops_at_the_request_budget() {
        let searcher = TextSearcher::open(&*CROWDED)
            .expect("searcher")
            .without_structured();
        let text = "8 Main Street, Springfield, Alda";
        let Readings {
            plans,
            scores,
            pieces,
            nestings,
            ..
        } = readings(&searcher.queries(), text, &[], Parses::All).expect("readings");
        let readings = plans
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
            .take(1)
            .collect::<Vec<_>>();
        let stated = searcher
            .judging()
            .placer()
            .resolve_readings(&readings, &[])
            .expect("stated");
        let plan = &readings[0].plan;
        let pass = Attempt::Scoped.pass();
        let ranking = plan_ranking(
            plan,
            &QueryWords::new(text),
            None,
            stated[0].postcode.clone(),
        );
        let areas = AreaWords {
            known: searcher
                .queries()
                .known_area_words(plan.locality_words())
                .expect("known"),
            postcodes: searcher
                .postcodes()
                .postcode_weights(&plan.area_terms())
                .expect("postcodes"),
            stand_ins: searcher
                .queries()
                .stand_in_weights(plan)
                .expect("stand-ins"),
            postal: None,
        };
        let request = Request::new(Budget {
            searches: MAX_SEARCHES,
            walked: 2_000,
            ..Budget::DEFAULT
        });
        let reach = searcher.reach(&stated[0], &request).expect("reach");
        assert!(!reach.inputs.is_open(), "{:?}", stated[0]);
        let before = request.walked();
        searcher
            .place_between_neighbours(
                plan,
                pass,
                &ranking,
                &areas,
                &Filters::default(),
                &reach,
                &request,
            )
            .expect("estimate");
        let charged = request.walked() - before;
        assert!(
            charged > 0 && request.walked() <= 2_000 + 4_096,
            "charged {charged}, walked {}",
            request.walked()
        );
    }

    #[test]
    fn a_document_outside_the_stated_place_is_never_scored() {
        let searcher = scoped_text();
        let text = "7 Oak Lane, Ashby, Alda";
        let Readings {
            plans,
            scores,
            pieces,
            nestings,
            ..
        } = readings(&searcher.queries(), text, &[], Parses::All).expect("readings");
        let readings = plans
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
            .take(1)
            .collect::<Vec<_>>();
        let judging = searcher.judging();
        let stated = judging
            .placer()
            .resolve_readings(&readings, &[])
            .expect("stated");
        assert!(
            stated[0].town.is_some() && stated[0].region.is_some(),
            "{:?}",
            readings[0].text
        );
        let query_words = QueryWords::new(text);
        let search = Search {
            query_words: &query_words,
            filters: Filters::default(),
            focus: None,
            limit: 5,
        };
        let request = Request::new(Budget::DEFAULT);
        let reach = searcher.reach(&stated[0], &request).expect("reach");
        let mut offered = Vec::new();
        let Judged {
            hits,
            contradicted,
            outside,
            ..
        } = searcher
            .search_plan_in(
                &readings[0].plan,
                &stated[0],
                Attempt::Open,
                &reach,
                &search,
                &request,
                &mut |offer: &Offered<'_>| {
                    offered.push(offer.hit.record.id.clone());
                    Ok(true)
                },
            )
            .expect("lenient search");
        let found = hits
            .iter()
            .chain(&contradicted)
            .chain(&outside)
            .map(|hit| hit.record.id.clone())
            .collect::<Vec<_>>();
        assert!(found.contains(&"osm:node:19521".to_string()), "{found:?}");
        assert!(
            !offered
                .iter()
                .chain(&found)
                .any(|id| id == "osm:node:19522"),
            "offered {offered:?}, found {found:?}"
        );
    }
}
