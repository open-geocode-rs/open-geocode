use std::cmp::Reverse;

use super::names::fineness;
use super::*;
use crate::pack::places;
use crate::record::place_rank;

pub(super) struct PlaceSearch<'a> {
    pub(super) completion: completion::Autocomplete<'a>,
    pub(super) judging: judging::Judging<'a>,
}

type PointKey = (Reverse<Placement>, bool, (u8, bool), bool, Reverse<u8>);

#[derive(Clone, Copy)]
enum PlaceOrder {
    Bare,
    Qualified,
    TypedInCountry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OfPois {
    Any,
    Linked,
}

impl PlaceSearch<'_> {
    pub(super) fn place_point(
        &self,
        words: &str,
        focus: Option<[f64; 2]>,
        pois: Option<OfPois>,
        typed_places: &TypedPlaces<'_>,
    ) -> Result<PlacePoint> {
        let wide = [Layer::Country, Layer::Region, Layer::District].map(Layer::as_str);
        let typed = search_key(words);
        let records = self.completion.documents.pack.records();
        let exact = |hit: &TextSearchHit| -> Result<bool> {
            Ok(records
                .names(hit.record_id)?
                .iter()
                .any(|name| search_key(name) == typed))
        };
        let fame = |hit: &TextSearchHit| -> Result<(u8, bool)> {
            Ok(records
                .prominence(hit.record_id)?
                .map_or((0, false), |prominence| {
                    (prominence.importance, known_abroad(prominence.rank()))
                }))
        };
        let known = |hit: &TextSearchHit| -> Result<bool> {
            Ok(pois != Some(OfPois::Linked)
                || records
                    .prominence(hit.record_id)?
                    .is_some_and(|prominence| prominence.linked))
        };
        let placement = |hit: &TextSearchHit| typed_places.placement(hit);
        let first = || -> Result<Option<(TextSearchHit, bool, bool)>> {
            let mut best: Option<(PointKey, TextSearchHit)> = None;
            for hit in self.places_by_name_keeping(
                words,
                &Filters::default(),
                None,
                NAMED_PLACES_WINDOW,
                true,
            )? {
                if wide.contains(&hit.record.layer.as_str())
                    || hit.record.point.is_none()
                    || !known(&hit)?
                {
                    continue;
                }
                let own = search_key(&hit.record.name) == typed;
                let rank = self.row_rank(hit.record_id)?.unwrap_or(u8::MAX);
                let key = (
                    Reverse(placement(&hit)?),
                    exact(&hit)?,
                    fame(&hit)?,
                    own,
                    Reverse(rank),
                );
                if best.as_ref().is_none_or(|(held, _)| key > *held) {
                    best = Some((key, hit));
                }
            }
            Ok(best.map(|((_, exact, (_, abroad), ..), hit)| (hit, exact, exact && abroad)))
        };
        let point = |hit: &TextSearchHit| hit.record.point.map(|point| [point.lon, point.lat]);
        let tokens = autocomplete_query_tokens(typed.as_deref().unwrap_or_default());
        let named = |hit: &TextSearchHit| -> Result<bool> {
            Ok((pois.is_some() && name_starts_as(&hit.record.name, &tokens, false)) || exact(hit)?)
        };
        let (mut near, mut around) = (None, false);
        if let Some([lon, lat]) = focus {
            let mut hits = Vec::new();
            for hit in self.places_by_name_keeping(
                words,
                &Filters::default(),
                focus,
                NAMED_PLACES_WINDOW,
                true,
            )? {
                hits.push((placement(&hit)?, hit));
            }
            hits.sort_by_key(|(placement, _)| *placement);
            for (_, hit) in &hits {
                if wide.contains(&hit.record.layer.as_str()) || !named(hit)? || !known(hit)? {
                    continue;
                }
                if let Some(point) = point(hit)
                    && haversine_m(lon, lat, point[0], point[1]) <= BIAS_RADIUS_M
                {
                    near = Some(point);
                    let bounds = records.summary(hit.record_id)?.bbox;
                    around = super::reach::is_place(&hit.record.layer)
                        && bounds.is_some_and(|[west, south, east, north]| {
                            (west..=east).contains(&lon) && (south..=north).contains(&lat)
                        });
                    break;
                }
            }
        }
        let known = match near {
            Some(_) => None,
            None => first()?,
        };
        Ok(PlacePoint {
            near,
            around,
            known_abroad: known
                .as_ref()
                .filter(|(_, _, abroad)| *abroad)
                .and_then(|(hit, ..)| point(hit)),
            called_so: known
                .as_ref()
                .filter(|(_, exact, _)| *exact)
                .and_then(|(hit, ..)| point(hit)),
            known: known.as_ref().and_then(|(hit, ..)| point(hit)),
        })
    }

    pub(super) fn coarse(
        &self,
        query_text: &str,
        filters: &Filters<'_>,
        focus: Option<[f64; 2]>,
        limit: usize,
        typing: bool,
    ) -> Result<Option<(Vec<TextSearchHit>, QueryPlan, bool)>> {
        let queries = &self.completion.documents.queries;
        let read = readings(
            queries,
            query_text,
            &[],
            Parses::All,
            self.completion.request,
        )?;
        self.coarse_read(query_text, read, filters, focus, limit, typing)
    }

    pub(super) fn coarse_read(
        &self,
        query_text: &str,
        read: Readings,
        filters: &Filters<'_>,
        focus: Option<[f64; 2]>,
        limit: usize,
        typing: bool,
    ) -> Result<Option<(Vec<TextSearchHit>, QueryPlan, bool)>> {
        let queries = &self.completion.documents.queries;
        let Readings {
            plans,
            pieces,
            nestings,
            ..
        } = read;
        let (Some(plan), Some(pieces), Some(nesting)) = (
            plans.into_iter().next(),
            pieces.into_iter().next(),
            nestings.first(),
        ) else {
            return Ok(None);
        };
        let table = queries.place_table;
        let tail = typing
            .then(|| Tokens::new(query_text).words.pop())
            .flatten()
            .and_then(|word| search_key(&word));
        let Some(Stated {
            runs,
            readings,
            named,
            typed,
            guessed,
        }) = stated_places(table, query_text, &pieces, tail.as_deref())?
        else {
            return Ok(None);
        };
        let postcode = runs.iter().any(|(label, _)| *label == Label::Postcode);
        let records = self.completion.documents.pack.records();
        if runs.iter().any(|(label, text)| {
            *label == Label::Other
                && search_key(text).is_some_and(|key| crate::categories::of_query(&key).is_some())
        }) {
            return Ok(None);
        }
        let mut bests = Vec::with_capacity(runs.len());
        for (at, (label, _)) in runs.iter().enumerate() {
            if postcode != (*label == Label::Postcode) {
                continue;
            }
            let mut best = (false, 0, None, 0, Reverse(usize::MAX));
            let mut finest = (Reverse(2), None, 0, Reverse(usize::MAX));
            for &id in &named[at] {
                let extent = table.extent(id)?;
                let mut nests = true;
                let mut held_by = usize::MAX;
                for (other, ids) in named.iter().enumerate() {
                    if other == at || ids.is_empty() {
                        continue;
                    }
                    let mut widest = None;
                    for &held in ids {
                        let outer = table.extent(held)?;
                        if held != id && outer.intersects(&extent) {
                            widest = widest.max(Some(outer.len()));
                        }
                    }
                    nests &= widest.is_some();
                    held_by = held_by.min(widest.unwrap_or(0));
                }
                let entry = table.entry(id)?;
                let Some(row) = entry.row else {
                    continue;
                };
                let rank = self.row_rank(row)?.unwrap_or(0);
                let tier = entry.tier;
                best = best.max((nests, held_by, tier, rank, Reverse(extent.len())));
                let layer = records.header(row)?.layer;
                let fits = layer_fit(*label, layer);
                finest = finest.max((Reverse(fits), tier, rank, Reverse(extent.len())));
            }
            bests.push((at, finest, best));
        }
        let mut contradicted = false;
        for (one, (at, ..)) in bests.iter().enumerate() {
            for (other, ..) in &bests[one + 1..] {
                let mut placed = (false, false);
                let mut meet = false;
                for &id in &named[*at] {
                    let extent = table.extent(id)?;
                    placed.0 |= !extent.is_empty();
                    for &held in &named[*other] {
                        let held = table.extent(held)?;
                        placed.1 |= !held.is_empty();
                        meet |= held.intersects(&extent);
                    }
                }
                contradicted |= placed.0 && placed.1 && !meet;
            }
        }
        let Some(&(sought, ..)) =
            bests
                .iter()
                .max_by(|(_, one_finest, one), (_, two_finest, two)| {
                    let order = if contradicted {
                        (one_finest.1, one_finest.2, one_finest.3).cmp(&(
                            two_finest.1,
                            two_finest.2,
                            two_finest.3,
                        ))
                    } else {
                        one.cmp(two)
                    };
                    order.then(std::cmp::Ordering::Greater)
                })
        else {
            return Ok(None);
        };
        if typed == Some(sought) {
            return Ok(None);
        }
        let postal = |label: Label, entry: &places::Entry| {
            (label == Label::Postcode) == (entry.kind == places::Kind::Postal)
                && entry.kind != places::Kind::Named
        };
        let reading = Reading {
            text: plan.text(),
            plan,
            score: 0.0,
            pieces,
            nesting: *nesting,
        };
        let stated_countries = if runs.iter().any(|(label, _)| *label == Label::Country) {
            self.judging
                .placer()
                .resolve_reading(&reading, &[])?
                .countries
        } else {
            Vec::new()
        };
        let plan = reading.plan;
        let mut containers = Vec::with_capacity(runs.len() - 1);
        for (at, (label, text)) in runs.iter().enumerate() {
            if at == sought {
                continue;
            }
            let mut found = Vec::new();
            for &id in &readings[at] {
                if postal(*label, &table.entry(id)?) {
                    found.push(id);
                }
            }
            let countries = if *label == Label::Country {
                stated_countries.as_slice()
            } else {
                &[]
            };
            if countries.is_empty() && found.is_empty() {
                return Ok(None);
            }
            containers.push((
                *label,
                Container {
                    countries,
                    code: (matches!(label, Label::Region | Label::Country) && text.len() == 2)
                        .then_some(text),
                    places: found,
                },
            ));
        }
        let (label, text) = &runs[sought];
        let countries = filters
            .countries
            .iter()
            .map(|country| country.trim())
            .filter(|country| !country.is_empty())
            .collect::<Vec<_>>();
        let mut candidates = Vec::new();
        for &id in &readings[sought] {
            let entry = table.entry(id)?;
            let admitted = countries.is_empty()
                || entry.country.is_some_and(|country| {
                    countries
                        .iter()
                        .any(|asked| asked.eq_ignore_ascii_case(country.as_str()))
                });
            if postal(*label, &entry) && admitted {
                candidates.push(id);
            }
        }
        if candidates.is_empty() {
            return Ok(None);
        }
        let rank_of = |id: u32| -> Result<Option<u8>> {
            let Some(row) = table.entry(id)?.row else {
                return Ok(None);
            };
            self.row_rank(row)
        };
        let mut inside = Vec::new();
        let mut unknown = Vec::new();
        let mut agreeing = HashMap::<u32, Vec<Option<Label>>>::with_capacity(candidates.len());
        let mut held_below_country = HashSet::new();
        for &id in &candidates {
            let entry = table.entry(id)?;
            let extent = table.extent(id)?;
            if extent.is_empty() && entry.country.is_none() {
                unknown.push(id);
                continue;
            }
            let mut ancestors = Vec::new();
            let mut at = entry.parent;
            while let Some(parent) = at
                && !ancestors.contains(&parent)
            {
                ancestors.push(parent);
                at = table.entry(parent)?.parent;
            }
            let mut below_country = false;
            let mut agrees = Vec::with_capacity(containers.len());
            for &(label, ref stated) in &containers {
                let mut matched = stated
                    .matches_country(entry.country)
                    .then_some(Label::Country);
                for &container in &stated.places {
                    if container != id && table.extent(container)?.intersects(&extent) {
                        let actual = if let Some(code) = stated.code {
                            placement::code_role(queries.pack, &table.entry(container)?, code)
                        } else {
                            None
                        };
                        matched = actual.or(matched).or(Some(label));
                        below_country |= ancestors.contains(&container)
                            && rank_of(container)? > place_rank("country");
                    }
                }
                agrees.push(matched);
            }
            if agrees.iter().all(Option::is_some)
                && (containers.len() < 2
                    || held_together(
                        table,
                        id,
                        containers
                            .iter()
                            .filter(|(_, stated)| !stated.matches_country(entry.country))
                            .map(|(_, stated)| &stated.places),
                    )?)
            {
                inside.push(id);
                if below_country {
                    held_below_country.insert(id);
                }
            }
            agreeing.insert(id, agrees);
        }
        let written = as_written(query_text, text);
        let fallback = inside.is_empty() && unknown.is_empty() && !containers.is_empty();
        if fallback {
            if guessed || *label == Label::Postcode {
                return Ok(None);
            }
            for &id in containers
                .iter()
                .filter(|(_, container)| container.countries.is_empty())
                .flat_map(|(_, container)| &container.places)
            {
                if table.entry(id)?.tier == Some(PlaceLayer::Locality) {
                    return Ok(None);
                }
            }
        }
        let mut chosen = if fallback { candidates } else { inside };
        let bare = containers.is_empty();
        let order = if bare {
            PlaceOrder::Bare
        } else if typing && !fallback && matches!(containers.as_slice(), [(Label::Country, _)]) {
            PlaceOrder::TypedInCountry
        } else {
            PlaceOrder::Qualified
        };
        self.order_places(&mut chosen, *label, &written, focus, order)?;
        if fallback {
            let labels = containers
                .iter()
                .map(|(label, _)| *label)
                .collect::<Vec<_>>();
            by_agreement(&mut chosen, &labels, &agreeing);
        } else {
            chosen.sort_by_key(|id| !held_below_country.contains(id));
            self.order_places(&mut unknown, *label, &written, focus, order)?;
            chosen.extend(unknown);
        }
        if queries.places
            && bare
            && !postcode
            && filters.layer.is_none()
            && let Some(&first) = chosen.first()
            && table.entry(first)?.importance == 0
            && let Some(name) = search_key(query_text)
            && self
                .by_name(
                    &name,
                    query_text,
                    filters,
                    focus,
                    NAMED_PLACES_WINDOW,
                    &[],
                    &[],
                )?
                .iter()
                .any(|(hit, by_name)| by_name.exact && hit.record.layer == Layer::Poi.as_str())
        {
            return Ok(None);
        }
        let mut kept = Vec::<u32>::with_capacity(limit);
        for id in chosen {
            if !self.same_place_as(&kept, id)? {
                kept.push(id);
            }
        }
        let mut answers = Vec::with_capacity(kept.len() + containers.len());
        answers.extend(kept.first().map(|id| (*id, *label, fallback)));
        if !fallback && let Some(&first) = kept.first() {
            let extent = table.extent(first)?;
            let mut coarser = Vec::new();
            let first_country = table.entry(first)?.country;
            for (outer, stated) in &containers {
                if stated.matches_country(first_country) {
                    continue;
                }
                let mut nesting = Vec::new();
                for &id in &stated.places {
                    if id != first && table.extent(id)?.intersects(&extent) {
                        nesting.push(id);
                    }
                }
                let text = runs
                    .iter()
                    .find(|(written, _)| written == outer)
                    .map_or("", |(_, text)| text.as_str());
                self.order_places(
                    &mut nesting,
                    *outer,
                    &as_written(query_text, text),
                    focus,
                    PlaceOrder::Qualified,
                )?;
                if let Some(&id) = nesting.first()
                    && let Some(row) = table.entry(id)?.row
                {
                    let rank = self.row_rank(row)?.unwrap_or(0);
                    coarser.push((Reverse(rank), id, *outer));
                }
            }
            coarser.sort();
            for (_, id, outer) in coarser {
                if !kept.contains(&id) {
                    answers.push((id, outer, false));
                }
            }
        }
        for &id in kept.iter().skip(1) {
            answers.push((id, *label, fallback));
        }
        let mut hits = Vec::with_capacity(answers.len());
        for (id, asked, marked) in answers {
            let Some(row) = table.entry(id)?.row else {
                continue;
            };
            let mut hit =
                TextSearchHit::of_record(row, self.completion.documents.pack.record_summary(row)?);
            if !filters.admit(&hit) {
                continue;
            }
            hit.named_place = true;
            hit.fallback = marked;
            let whole = search_key(&hit.record.name) == search_key(&written);
            if let Some(slot) = named_part(&hit.record.layer)
                .or(Some(asked))
                .and_then(|part| part_of(&mut hit.matched, part))
            {
                *slot = Some(if whole {
                    PartMatch::Matched
                } else {
                    PartMatch::Partial
                });
            }
            let agrees = agreeing.get(&id);
            for (at, (label, _)) in containers.iter().enumerate() {
                let role = agrees.and_then(|entries| entries[at]).unwrap_or(*label);
                if let Some(slot) = part_of(&mut hit.matched, role)
                    && slot.is_none()
                {
                    *slot = Some(container_match(marked, agrees, at));
                }
            }
            hits.push(hit);
        }
        if hits.is_empty() {
            return Ok(None);
        }
        one_per_item(self.completion.documents.pack, &mut hits, limit)?;
        Ok(Some((hits, plan, containers.is_empty())))
    }

    fn row_rank(&self, row: RowIndex) -> Result<Option<u8>> {
        let records = self.completion.documents.pack.records();
        Ok(records.place_type(row)?.as_deref().and_then(place_rank))
    }

    fn order_places(
        &self,
        ids: &mut [u32],
        label: Label,
        text: &str,
        focus: Option<[f64; 2]>,
        order: PlaceOrder,
    ) -> Result<()> {
        let written = text.to_lowercase();
        let key = search_key(text);
        let table = self.completion.documents.queries.place_table;
        let records = self.completion.documents.pack.records();
        let mut keyed = Vec::with_capacity(ids.len());
        for &id in ids.iter() {
            let entry = table.entry(id)?;
            let Some(row) = entry.row else {
                keyed.push((None, id));
                continue;
            };
            let layer = records.header(row)?.layer;
            let name = records.summary(row)?.name;
            let named = if name.to_lowercase() == written {
                0u8
            } else if search_key(&name) == key
                || key.as_deref().is_some_and(|key| {
                    super::names::is_code_of(
                        self.completion.documents.pack,
                        self.completion.documents.queries.tagger.dictionaries(),
                        key,
                        row,
                        layer.as_str(),
                    )
                })
            {
                1
            } else {
                2
            };
            let fits = layer_fit(label, layer);
            let rank = self.row_rank(row)?.unwrap_or(u8::MAX);
            let parent = entry
                .parent
                .map(|parent| table.entry(parent).map(|parent| parent.importance))
                .transpose()?
                .unwrap_or(0);
            let away = focus.map_or(0, |[lon, lat]| {
                haversine_m(
                    lon,
                    lat,
                    f64::from(entry.point[0]) / 1e7,
                    f64::from(entry.point[1]) / 1e7,
                ) as u64
            });
            let known = match order {
                PlaceOrder::Bare => (named == 2, Reverse(entry.importance)),
                PlaceOrder::Qualified => (false, Reverse(0)),
                PlaceOrder::TypedInCountry => (layer != Layer::Locality, Reverse(entry.importance)),
            };
            keyed.push((
                Some((
                    known,
                    named,
                    !matches!(order, PlaceOrder::Bare) && layer == Layer::Region,
                    fits,
                    Reverse(entry.importance),
                    Reverse(parent),
                    rank,
                    entry.tier,
                    away,
                )),
                id,
            ));
        }
        keyed.sort_by(|(one, one_id), (two, two_id)| {
            (one.is_none(), one, one_id).cmp(&(two.is_none(), two, two_id))
        });
        for (slot, (_, id)) in ids.iter_mut().zip(keyed) {
            *slot = id;
        }
        Ok(())
    }

    fn same_place_as(&self, kept: &[u32], id: u32) -> Result<bool> {
        let table = self.completion.documents.queries.place_table;
        let records = self.completion.documents.pack.records();
        let ancestors = |id: u32| -> Result<Vec<u32>> {
            let mut held = Vec::new();
            let mut at = table.entry(id)?.parent;
            while let Some(parent) = at
                && held.len() < SAME_PLACE_DEPTH
            {
                held.push(parent);
                at = table.entry(parent)?.parent;
            }
            Ok(held)
        };
        let name = |id: u32| -> Result<Option<String>> {
            let Some(row) = table.entry(id)?.row else {
                return Ok(None);
            };
            Ok(search_key(&records.summary(row)?.name))
        };
        let own = ancestors(id)?;
        let named = name(id)?;
        for &held in kept {
            if held == id {
                return Ok(true);
            }
            let related = own.contains(&held) || ancestors(held)?.contains(&id);
            if related && name(held)? == named {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(super) fn places_by_name(
        &self,
        query_text: &str,
        filters: &Filters<'_>,
        focus: Option<[f64; 2]>,
        limit: usize,
    ) -> Result<Vec<TextSearchHit>> {
        self.places_by_name_keeping(query_text, filters, focus, limit, false)
    }

    pub(super) fn places_by_name_keeping(
        &self,
        query_text: &str,
        filters: &Filters<'_>,
        focus: Option<[f64; 2]>,
        limit: usize,
        little_known_too: bool,
    ) -> Result<Vec<TextSearchHit>> {
        let Some(key) = search_key(query_text) else {
            return Ok(Vec::new());
        };
        let found = self.by_name(
            &key,
            query_text,
            filters,
            focus,
            limit.max(NAMED_PLACES_WINDOW),
            &[],
            &[],
        )?;
        let mut hits = Vec::with_capacity(found.len());
        for (mut hit, by_name) in found {
            if !self.completion.documents.queries.places {
                let layer = hit.record.layer.as_str();
                let kept = by_name.known
                    || little_known_too
                        && (reach::is_place(layer) || layer == Layer::Street.as_str());
                if !(by_name.exact && kept) {
                    continue;
                }
                let split = Tokens::new(query_text).breaks.contains(&true);
                if let Some(slot) =
                    named_part(&hit.record.layer).and_then(|part| part_of(&mut hit.matched, part))
                {
                    *slot = Some(if split {
                        PartMatch::Partial
                    } else {
                        PartMatch::Matched
                    });
                }
            }
            hits.push(hit);
        }
        one_per_item(self.completion.documents.pack, &mut hits, limit)?;
        Ok(hits)
    }

    pub(super) fn qualified_pois(
        &self,
        options: &TextAutocompleteOptions,
        named: PoiNames,
    ) -> Result<Vec<TextSearchHit>> {
        let query = options.query.trim();
        let filters = Filters::new(Some("poi"), &options.countries, options.bbox);
        let limit = effective_limit(options.limit);
        let request = self.completion.request;
        let mut splits = Vec::new();
        let lowercase = query.to_ascii_lowercase();
        if let Some((at, connector)) = [" near ", " in "]
            .into_iter()
            .find_map(|connector| lowercase.find(connector).map(|at| (at, connector)))
        {
            splits.push((&query[..at], &query[at + connector.len()..]));
        } else if let Some((name, suffix)) = query.split_once(',') {
            splits.push((name, suffix));
        } else {
            for (at, _) in query.rmatch_indices(char::is_whitespace).take(3) {
                let suffix = query[at..].trim();
                let Some(key) = dictionary_key(suffix) else {
                    continue;
                };
                if completion::Area::of(
                    &self.judging,
                    &[suffix],
                    &options.countries,
                    completion::still_typing(query),
                )?
                .resolves(0)
                    || suffix.split_whitespace().any(|word| {
                        search_key(word).is_some_and(|key| {
                            self.completion
                                .documents
                                .queries
                                .tagger
                                .dictionaries()
                                .describes_street(&key)
                        })
                    })
                    || (options.focus.is_some() && area_initials(&key))
                {
                    splits.push((&query[..at], suffix));
                }
            }
            splits.reverse();
        }
        for (name, suffix) in splits {
            let Some(key) = search_key(name) else {
                continue;
            };
            if key.chars().count() < 3 || crate::categories::of_query(&key).is_some() {
                continue;
            }
            let qualifiers = suffix.split(',').filter_map(search_key).collect::<Vec<_>>();
            if qualifiers.is_empty() {
                continue;
            }
            let words = qualifiers
                .iter()
                .flat_map(|part| {
                    expand_address_abbreviations(part)
                        .split_whitespace()
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>();
            let allow_initials = qualifiers.len() == 1 && area_initials(&qualifiers[0]);
            let nearby = options.focus.filter(|_| allow_initials);
            let qualified_filters = Filters {
                bbox: filters.bbox.or_else(|| nearby.map(bias_bounds)),
                ..filters
            };
            let mut candidates = self.by_name(
                &key,
                name,
                &filters,
                options.focus,
                limit.max(32),
                &words,
                &[],
            )?;
            if candidates.is_empty() && nearby.is_some() {
                candidates = self.by_name(
                    &key,
                    name,
                    &qualified_filters,
                    options.focus,
                    limit.max(32),
                    &[],
                    &[],
                )?;
            }
            let mut hits = candidates
                .into_iter()
                .filter_map(|(hit, evidence)| evidence.exact.then_some(hit))
                .collect::<Vec<_>>();
            if hits.is_empty() && named == PoiNames::Whole {
                continue;
            }
            if hits.is_empty() {
                let local = TextAutocompleteOptions {
                    query: name.to_string(),
                    limit: limit.max(32),
                    layer: Some("poi".to_string()),
                    ..options.clone()
                };
                hits = self.completion.autocomplete_as(&local, Completion::Typos)?;
            }
            let parts = qualifiers.iter().map(String::as_str).collect::<Vec<_>>();
            let area = completion::Area::of(
                &self.judging,
                &parts,
                &options.countries,
                completion::still_typing(&options.query),
            )?;
            let mut matched = Vec::new();
            for mut hit in hits {
                if !self.matches_poi_name(&hit, &key)? {
                    continue;
                }
                let mut matches_initials = false;
                if let Some(point) = nearby
                    && within_bias(&hit, point)
                {
                    for id in &self.judging.read_areas(hit.record_id)?.chain {
                        if let Some(area) = self.completion.documents.pack.context_record(*id)?
                            && search_key(&area.name).is_some_and(|name| {
                                name.split_whitespace()
                                    .filter_map(|word| word.chars().next())
                                    .eq(qualifiers[0].chars())
                            })
                        {
                            matches_initials = true;
                            break;
                        }
                    }
                }
                let on_road = |part: &str| {
                    hit.record
                        .address
                        .street
                        .as_deref()
                        .is_some_and(|street| road::same_road(street, part))
                };
                let placed = qualifiers
                    .iter()
                    .enumerate()
                    .all(|(at, part)| area.resolves(at) || on_road(part))
                    && (qualifiers.iter().all(|part| on_road(part))
                        || area.holds(&hit, request)?);
                if matches_initials || placed {
                    hit.highlights = typed_highlights(query, &hit.record.label);
                    matched.push(hit);
                }
            }
            one_per_item(self.completion.documents.pack, &mut matched, limit)?;
            if !matched.is_empty() {
                return Ok(matched);
            }
        }
        Ok(Vec::new())
    }

    pub(super) fn matches_poi_name(&self, hit: &TextSearchHit, query: &str) -> Result<bool> {
        let sought = query.split_whitespace().collect::<Vec<_>>();
        for name in self
            .completion
            .documents
            .pack
            .records()
            .names(hit.record_id)?
        {
            let Some(name) = search_key(&name) else {
                continue;
            };
            let words = name.split_whitespace().collect::<Vec<_>>();
            let mut corrections = 0;
            if sought.iter().all(|word| {
                if words.iter().any(|held| types_word(word, held, false)) {
                    return true;
                }
                corrections += 1;
                corrections == 1 && words.iter().any(|held| typo_distance(word, held).is_some())
            }) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the arguments are separate parts of one query"
    )]
    pub(super) fn by_name(
        &self,
        key: &str,
        written: &str,
        filters: &Filters<'_>,
        focus: Option<[f64; 2]>,
        window: usize,
        context: &[String],
        except: &[Layer],
    ) -> Result<Vec<(TextSearchHit, ByName)>> {
        let as_indexed = expand_address_abbreviations(key);
        let words = as_indexed.split_whitespace().collect::<Vec<_>>();
        if words.is_empty() {
            return Ok(Vec::new());
        }
        let searcher = self.completion.documents.queries.reader.searcher();
        for word in &words {
            let term =
                Term::from_field_text(self.completion.documents.queries.fields.name_text, word);
            if searcher.doc_freq(&term)? == 0 {
                return Ok(Vec::new());
            }
        }
        let mut clauses = words
            .iter()
            .map(|word| {
                (
                    Occur::Must,
                    Box::new(TermQuery::new(
                        Term::from_field_text(
                            self.completion.documents.queries.fields.name_text,
                            word,
                        ),
                        IndexRecordOption::WithFreqs,
                    )) as Box<dyn Query>,
                )
            })
            .collect::<Vec<_>>();
        clauses.extend(self.completion.documents.queries.scope_clauses(&Filters {
            bbox: None,
            ..*filters
        }));
        for layer in except {
            clauses.push((
                Occur::MustNot,
                self.completion
                    .documents
                    .queries
                    .layer_query(layer.as_str()),
            ));
        }
        for word in context {
            let either = [
                self.completion.documents.queries.fields.context_text,
                self.completion.documents.queries.fields.content_text,
            ]
            .map(|field| {
                self.completion
                    .documents
                    .queries
                    .term_query(Term::from_field_text(field, word), IndexRecordOption::Basic)
            });
            clauses.push((Occur::Must, Box::new(Union::sum(either.into()))));
        }
        clauses.push(self.completion.documents.queries.product_clause());
        clauses.push(self.completion.documents.queries.parcel_clause());
        let ranking = Ranking {
            query_words: QueryWords::new(written),
            focus,
            ..Ranking::default()
        };
        let query: Box<dyn Query> = Box::new(BooleanQuery::new(clauses));
        let query = match filters.bbox {
            Some(bbox) => Box::new(self.completion.documents.queries.bounded(query, &[bbox])),
            None => query,
        };
        let docs = self.completion.documents.queries.house_search(
            &searcher,
            &query,
            &TopDocs::with_limit(window).tweak_score(FameKeys {
                columns: self.completion.documents.columns,
                focus,
            }),
        )?;
        let mut grouped = HashMap::with_capacity(docs.len());
        for (_, doc) in &docs {
            let (first, count) =
                document_records(self.completion.documents.columns, &searcher, *doc)?;
            grouped.insert(first, count);
        }
        let top_docs = docs
            .into_iter()
            .map(|((_, _, text_score), doc)| (RankKey::text(text_score), doc))
            .collect();
        let hits = self
            .completion
            .documents
            .rank_window(&searcher, &ranking)
            .rank_documents(top_docs, window, &mut |hit| Ok(filters.admit(hit)))?;
        let mut found = Vec::with_capacity(hits.len());
        for hit in hits {
            let names = self.completion.documents.queries.own_names(hit.record_id)?;
            let exact = names.iter().any(|name| name == key);
            let known = self
                .completion
                .documents
                .pack
                .hydrated(hit.record_id)?
                .prominence;
            let order = (
                Reverse(exact),
                self.completion.documents.queries.renown(&hit, key, focus)?,
            );
            let grouped = grouped.get(&hit.record_id).copied().unwrap_or(1);
            found.push((
                order,
                hit,
                ByName {
                    exact,
                    known: known.is_some(),
                    grouped,
                },
            ));
        }
        found.sort_by_key(|(order, _, _)| *order);
        Ok(found
            .into_iter()
            .map(|(_, hit, by_name)| (hit, by_name))
            .collect())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PoiNames {
    Whole,
    Started,
}

type NamedRun = (Label, String);

const TYPED_NAMES: usize = 64;
const SAME_PLACE_DEPTH: usize = 8;

struct Container<'a> {
    countries: &'a [CountryCode],
    code: Option<&'a str>,
    places: Vec<u32>,
}

impl Container<'_> {
    fn matches_country(&self, country: Option<CountryCode>) -> bool {
        country.is_some_and(|country| self.countries.contains(&country))
    }
}

fn layer_fit(label: Label, layer: Layer) -> u8 {
    let asked = area_layers(label);
    if asked.first() == Some(&layer) {
        0
    } else if asked.contains(&layer) {
        1
    } else {
        2
    }
}

fn container_match(marked: bool, agrees: Option<&Vec<Option<Label>>>, at: usize) -> PartMatch {
    if !marked || agrees.is_some_and(|agrees| agrees[at].is_some()) {
        PartMatch::Matched
    } else {
        PartMatch::Unmatched
    }
}

fn by_agreement(ids: &mut [u32], labels: &[Label], agreeing: &HashMap<u32, Vec<Option<Label>>>) {
    let mut finer_first = (0..labels.len()).collect::<Vec<_>>();
    finer_first.sort_by_key(|&at| fineness(labels[at]));
    ids.sort_by_cached_key(|id| {
        let agrees = agreeing.get(id);
        finer_first
            .iter()
            .map(|&at| agrees.is_none_or(|agrees| agrees[at].is_none()))
            .collect::<Vec<_>>()
    });
}

fn as_written(query_text: &str, text: &str) -> String {
    let key = search_key(text);
    query_text
        .split([',', ';'])
        .map(str::trim)
        .find(|field| search_key(field) == key)
        .unwrap_or(text)
        .to_string()
}

struct Stated {
    runs: Vec<NamedRun>,
    readings: Vec<Vec<u32>>,
    named: Vec<Vec<u32>>,
    typed: Option<usize>,
    guessed: bool,
}

fn places_among(table: &places::Reader, ids: &[u32]) -> Result<Vec<u32>> {
    let mut kept = Vec::with_capacity(ids.len());
    for &id in ids {
        if !matches!(
            table.entry(id)?.kind,
            places::Kind::Named | places::Kind::Postal
        ) {
            kept.push(id);
        }
    }
    Ok(kept)
}

fn only_wider_region_holds(table: &places::Reader, named: &[u32], held: &[u32]) -> Result<bool> {
    use crate::record::PlaceLayer;

    let mut regions = Vec::new();
    for &id in held {
        match table.entry(id)?.tier {
            Some(PlaceLayer::Locality) => return Ok(false),
            Some(PlaceLayer::Region) => regions.push(table.extent(id)?),
            _ => {}
        }
    }
    if regions.is_empty() {
        return Ok(false);
    }
    for &id in named {
        if table.entry(id)?.tier == Some(PlaceLayer::Locality) {
            let town = table.extent(id)?;
            if regions.iter().any(|region| region.intersects(&town)) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn stated_places(
    table: &places::Reader,
    query_text: &str,
    pieces: &[Tagged],
    tail: Option<&str>,
) -> Result<Option<Stated>> {
    let ends_typed = |text: &str| {
        tail.is_some_and(|tail| {
            search_key(text).is_some_and(|key| key == tail || key.ends_with(&format!(" {tail}")))
        })
    };
    if pieces.iter().any(|piece| {
        !matches!(
            piece.label,
            Label::Locality | Label::Region | Label::Postcode | Label::Country | Label::Other
        )
    }) {
        return Ok(None);
    }
    let fields = readings::query_fields(query_text, pieces, |_, word, joiner| {
        (joiner, word.to_owned())
    });
    let exact = |text: &str| Ok(!table.exact(text).is_empty());
    let names = |text: &str| {
        if ends_typed(text) {
            Ok(!table.prefix(text, None, 1)?.is_empty())
        } else {
            exact(text)
        }
    };
    let Some(mut parsed) = place_runs(&fields, names)? else {
        return Ok(None);
    };
    if tail.is_some()
        && let Some(split) = place_runs(&fields, exact)?
        && split.runs.len() > parsed.runs.len()
        && !(split.guessed
            && parsed.runs.len() == 1
            && pieces.iter().all(|piece| piece.label == Label::Locality))
    {
        let mut split_named = Vec::with_capacity(split.runs.len());
        for (_, text) in &split.runs {
            split_named.push(places_among(table, &table.exact(text))?);
        }
        if nests(table, &split_named)? {
            parsed = split;
        }
    }
    let PlaceRuns {
        runs,
        guessed,
        own_field,
    } = parsed;
    let typed = runs
        .last()
        .filter(|(_, text)| ends_typed(text))
        .map(|_| runs.len() - 1);
    let mut readings = Vec::with_capacity(runs.len());
    for (at, (_, text)) in runs.iter().enumerate() {
        readings.push(if typed == Some(at) {
            Vec::new()
        } else {
            table.exact(text)
        });
    }
    let mut named = Vec::with_capacity(runs.len());
    for ids in &readings {
        named.push(places_among(table, ids)?);
    }
    if let Some(at) = typed {
        let text = &runs[at].1;
        let holding_tier = |id: u32| -> Result<Option<PlaceLayer>> {
            let Some(tier) = table.entry(id)?.tier else {
                return Ok(None);
            };
            let extent = table.extent(id)?;
            let mut stated = false;
            for ids in named.iter().filter(|ids| !ids.is_empty()) {
                let mut held = false;
                for &inner in ids {
                    held |= inner != id
                        && table.entry(inner)?.tier.is_some_and(|inner| tier < inner)
                        && table.extent(inner)?.intersects(&extent);
                }
                if !held {
                    return Ok(None);
                }
                stated = true;
            }
            Ok(stated.then_some(tier))
        };
        let mut kept = Vec::new();
        let exact = table.exact(text);
        for &id in &exact {
            if holding_tier(id)?.is_some() {
                kept.push(id);
            }
        }
        if !own_field && kept.len() < exact.len() && only_wider_region_holds(table, &exact, &kept)?
        {
            return Ok(None);
        }
        if kept.is_empty() && own_field {
            let mut begun = Vec::new();
            for id in table.prefix(text, None, TYPED_NAMES)? {
                if let Some(tier) = holding_tier(id)? {
                    begun.push((tier, id));
                }
            }
            let nearest = begun.iter().map(|(tier, _)| *tier).max();
            kept.extend(
                begun
                    .into_iter()
                    .filter(|(tier, _)| Some(*tier) == nearest)
                    .map(|(_, id)| id),
            );
            if kept.is_empty() {
                kept = places_among(table, &exact)?;
            }
        }
        if kept.is_empty() {
            return Ok(None);
        }
        named[at].clone_from(&kept);
        readings[at] = kept;
    }
    Ok(Some(Stated {
        runs,
        readings,
        named,
        typed,
        guessed,
    }))
}

type Run = (Vec<(Option<char>, String)>, Label);

#[derive(Default)]
struct PlaceRuns {
    runs: Vec<NamedRun>,
    guessed: bool,
    own_field: bool,
}

fn run_text<'a>(words: impl IntoIterator<Item = &'a (Option<char>, String)>) -> String {
    let mut text = String::new();
    for (at, (joiner, word)) in words.into_iter().enumerate() {
        if at > 0 {
            text.push(joiner.unwrap_or(' '));
        }
        text.push_str(word);
    }
    text
}

fn held_together<'a>(
    table: &places::Reader,
    id: u32,
    others: impl Iterator<Item = &'a Vec<u32>>,
) -> Result<bool> {
    let mut groups = vec![vec![table.extent(id)?]];
    for ids in others {
        let mut group = Vec::new();
        for &other in ids {
            if other != id {
                group.push(table.extent(other)?);
            }
        }
        if group.is_empty() {
            return Ok(false);
        }
        groups.push(group);
    }
    Ok(placement::share_atom(
        &groups.iter().map(Vec::as_slice).collect::<Vec<_>>(),
    ))
}

fn nests(table: &places::Reader, named: &[Vec<u32>]) -> Result<bool> {
    for (at, ids) in named.iter().enumerate() {
        for &id in ids {
            if held_together(table, id, named[..at].iter().chain(&named[at + 1..]))? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn place_runs(
    fields: &[Vec<Run>],
    names: impl Fn(&str) -> Result<bool>,
) -> Result<Option<PlaceRuns>> {
    let mut parsed = PlaceRuns::default();
    for field in fields {
        if field.len() > 1 {
            let text = run_text(field.iter().flat_map(|(words, _)| words));
            if names(&text)? {
                let label = field
                    .iter()
                    .map(|(_, label)| *label)
                    .min_by_key(|label| fineness(*label))
                    .expect("the field has several labels");
                parsed.runs.push((label, text));
                parsed.own_field = fields.len() > 1;
                continue;
            }
        }
        let before = parsed.runs.len();
        for (words, label) in field {
            let mut from = 0;
            'split: while from < words.len() {
                for to in (from + 1..=words.len()).rev() {
                    let text = run_text(&words[from..to]);
                    if names(&text)? {
                        parsed.runs.push((*label, text));
                        parsed.guessed |= from > 0;
                        from = to;
                        continue 'split;
                    }
                }
                return Ok(None);
            }
        }
        parsed.own_field = fields.len() > 1 && parsed.runs.len() == before + 1;
    }
    Ok((!parsed.runs.is_empty()).then_some(parsed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{record::PoiDetails, search::test_corpus::*};

    #[test]
    fn splitting_a_name_requires_a_common_atom_across_all_of_its_parts() -> Result<()> {
        let dir = crate::test_support::TempDir::new("joint-place");
        let path = dir.join("places");
        let mut builder = places::Builder::default();
        let mut add = |atoms| {
            builder.add(
                places::Entry {
                    row: None,
                    point: [0; 2],
                    bbox: [0; 4],
                    parent: None,
                    kind: places::Kind::Outline,
                    tier: None,
                    secondary: None,
                    country: None,
                    importance: 0,
                    prominence: 0,
                    reach: 0,
                },
                atoms,
            )
        };
        let left = add(vec![1, 2]);
        let middle = add(vec![2, 3]);
        let right = add(vec![1, 3]);
        let namesake = add(vec![2]);
        builder.write(&path, 5)?;
        let table = places::Reader::open(&path, 5)?;
        let mut groups = [vec![left], vec![middle], vec![right]];
        for _ in 0..groups.len() {
            groups.rotate_left(1);
            assert!(!nests(&table, &groups)?);
        }
        groups[2].push(namesake);
        assert!(nests(&table, &groups)?);
        Ok(())
    }

    #[test]
    fn with_nothing_inside_every_stated_place_the_namesake_in_the_stated_region_leads() {
        let labels = [Label::Other, Label::Region];
        let agreeing = HashMap::from([
            (1, vec![None, None]),
            (2, vec![None, Some(Label::Region)]),
            (3, vec![None, None]),
        ]);
        let mut ids = [1, 2, 3];
        by_agreement(&mut ids, &labels, &agreeing);
        assert_eq!(ids, [2, 1, 3]);
        assert_eq!(
            [
                container_match(true, agreeing.get(&2), 1),
                container_match(true, agreeing.get(&1), 1),
                container_match(false, agreeing.get(&1), 1),
            ],
            [PartMatch::Matched, PartMatch::Unmatched, PartMatch::Matched]
        );
    }

    #[test]
    fn a_word_still_being_typed_reads_as_a_place_holding_the_others() {
        use crate::country::CountryCode;
        use crate::record::PlaceLayer;

        let dir = crate::test_support::TempDir::new("typed-containers");
        let mut builder = places::Builder::default();
        let mut add = |row, tier, importance, extent: &[u32], names: &[&str]| {
            let id = builder.add(
                places::Entry {
                    row: Some(row),
                    point: [0, 0],
                    bbox: [0, 0, 0, 0],
                    parent: None,
                    kind: places::Kind::Outline,
                    tier: Some(tier),
                    secondary: None,
                    country: CountryCode::parse("US"),
                    importance,
                    prominence: 0,
                    reach: 0,
                },
                extent.to_vec(),
            );
            for name in names {
                builder.name((*name).to_string(), id);
            }
            id
        };
        let corvania = add(
            1,
            PlaceLayer::Country,
            200,
            &[1, 2, 3, 4, 5, 6],
            &["corvania", "mervania"],
        );
        let halvern = add(2, PlaceLayer::Region, 120, &[1, 2, 3], &["halvern", "hv"]);
        let marrow = add(3, PlaceLayer::Region, 110, &[4, 5], &["marrow"]);
        let musewick = add(4, PlaceLayer::Region, 100, &[1, 2, 6], &["musewick"]);
        add(5, PlaceLayer::Locality, 80, &[1, 2], &["brindlemoor"]);
        add(6, PlaceLayer::Locality, 60, &[4], &["brindlemoor"]);
        add(7, PlaceLayer::Neighbourhood, 0, &[2], &["c"]);
        add(8, PlaceLayer::Locality, 0, &[6], &["m"]);
        let ostwold = add(9, PlaceLayer::Region, 90, &[7], &["ostwold"]);
        let rivermere = add(10, PlaceLayer::Region, 140, &[8, 9], &["rivermere"]);
        add(11, PlaceLayer::Locality, 180, &[8], &["rivermere"]);
        add(12, PlaceLayer::Neighbourhood, 10, &[9], &["windmill"]);
        add(13, PlaceLayer::Neighbourhood, 10, &[8], &["millbank"]);
        let path = dir.join("pack.places");
        builder.write(&path, 1).expect("write");
        let table = places::Reader::open(&path, 1).expect("open");
        let typed_as = |query: &str, labels: &[Label]| {
            let tokens = Tokens::new(query);
            let pieces = tokens
                .words
                .iter()
                .zip(labels)
                .map(|(word, label)| Tagged {
                    token: word.clone(),
                    label: *label,
                })
                .collect::<Vec<_>>();
            let tail = tokens.words.last().and_then(|word| search_key(word));
            stated_places(&table, query, &pieces, tail.as_deref())
                .expect("stated")
                .map(|stated| {
                    let at = stated.typed.expect("the typed word is a run");
                    stated.readings[at].clone()
                })
        };

        assert_eq!(
            typed_as("Windmill Rivermere", &[Label::Locality, Label::Locality]),
            None,
            "a name held only by the wider region can still name a landmark in the city"
        );
        assert_eq!(
            typed_as("Millbank Rivermere", &[Label::Locality, Label::Locality]),
            Some(table.exact("rivermere")),
            "the named neighbourhood lies in the city itself"
        );
        assert_eq!(
            typed_as("Windmill, Rivermere", &[Label::Locality, Label::Region]),
            Some(vec![rivermere]),
            "a separate field can name the wider region"
        );
        assert_eq!(
            typed_as("Halvern, C", &[Label::Region, Label::Country]),
            Some(vec![corvania]),
            "a letter after a comma begins the country holding the region, never a quarter inside it"
        );
        assert_eq!(
            typed_as("Brindlemoor, Hal", &[Label::Locality, Label::Region]),
            Some(vec![halvern])
        );
        assert_eq!(
            typed_as("Brindlemoor, M", &[Label::Locality, Label::Region]),
            Some(vec![marrow, musewick]),
            "a place named by the letter alone holds no Brindlemoor, so the nearest places it begins do"
        );
        assert_eq!(
            typed_as("Brindlemoor hv", &[Label::Locality, Label::Region]),
            Some(vec![halvern]),
            "a whole name may close the field it shares"
        );
        assert_eq!(
            typed_as("Brindlemoor Muse", &[Label::Locality, Label::Region]),
            None,
            "a word only begun in the field of a name may go on to name a record"
        );
        assert_eq!(
            typed_as("Brindlemoor Muse", &[Label::Locality, Label::Locality]),
            None
        );
        assert_eq!(
            typed_as("Brindlemoor, Ostwold", &[Label::Locality, Label::Region]),
            Some(vec![ostwold]),
            "a whole name in its own field is the place stated, even one holding no Brindlemoor"
        );
    }

    #[test]
    fn pois_named_after_a_place_or_street_are_found_apart_from_it() {
        let searcher = TextSearcher::open(&*PLACES).expect("searcher");
        let top = |query: &str| top_ids(&searcher, query)[0].clone();

        assert_eq!(top("Muskoka Lakes Township"), "osm:relation:101");
        assert_eq!(top("Lowther Avenue"), "osm:node:103");
        let places = searcher.places();
        let place = |query: &str| top_ids(&places, query)[0].clone();
        assert_eq!(place("Lowther Avenue Parkette"), "osm:node:104");
        assert_eq!(
            place("Fire Station, Muskoka Lakes Township"),
            "osm:node:102"
        );
    }

    #[test]
    fn address_search_answers_no_poi_and_place_search_finds_them() {
        let searcher = TextSearcher::open(&*PLACES).expect("searcher");
        let places = searcher.places();
        let layers_of = |searcher: &TextSearcher, query: &str| {
            searcher
                .search(&TextSearchOptions::new(query, 5))
                .expect("search")
                .into_iter()
                .map(|hit| (hit.record.id, hit.record.layer))
                .collect::<Vec<_>>()
        };
        let no_poi = |hits: &[(String, String)]| hits.iter().all(|(_, layer)| layer != "poi");

        let street = layers_of(&searcher, "Walmer Road");
        assert!(no_poi(&street), "{street:?}");
        let numbered = layers_of(&searcher, "4 Walmer Road");
        assert_eq!(numbered[0].0, "osm:node:204", "{numbered:?}");
        assert!(no_poi(&numbered), "{numbered:?}");
        assert!(no_poi(&layers_of(&searcher, "Walmer Road Bakery")));
        let confirmed = layers_of(&places, "Corner Store 4 Walmer Road");
        assert_eq!(confirmed[0].0, "osm:node:211", "{confirmed:?}");
        assert_eq!(
            layers_of(&places, "Walmer Road Bakery")[0].0,
            "osm:node:212"
        );
        assert_eq!(
            layers_of(&places, "Walmer Road Variety")[0].0,
            "osm:node:210"
        );
    }

    #[test]
    fn the_best_known_of_more_same_named_pois_than_the_name_window_wins() {
        let searcher = TextSearcher::open(&*PLACES).expect("searcher");
        assert_eq!(top_ids(&searcher.places(), "Paris")[0], "osm:node:19998");
    }

    #[test]
    fn a_place_named_by_any_of_its_names_leads_by_fame() {
        let searcher = TextSearcher::open(&*PLACES).expect("searcher");

        assert_eq!(
            top_ids(&searcher, "Rome")[..2],
            ["osm:node:401", "osm:node:403"],
            "Roma mapped twice answers once, ahead of the lesser Rome and the Rome street"
        );
        assert_eq!(top_ids_limited(&searcher, "Rome", 1), ["osm:node:401"]);
        assert_eq!(
            top_ids(&searcher, "Lagos"),
            ["osm:node:405", "osm:node:406"],
            "the city named Lagos before Laos, which only has it as another name"
        );
        let near = searcher
            .search(&TextSearchOptions {
                focus: Some([-85.16, 34.26]),
                ..TextSearchOptions::new("Rome", 1)
            })
            .expect("search");
        assert_eq!(
            hit_ids(&near),
            ["osm:node:403"],
            "the Rome nearest the caller"
        );
    }

    #[test]
    fn a_poi_mapped_twice_answers_once() {
        let places = TextSearcher::open(&*PLACES).expect("searcher").places();
        assert_eq!(
            top_ids(&places, "Colosseum"),
            ["osm:node:501", "osm:node:503"]
        );
    }

    #[test]
    fn finds_the_nearest_pois_of_a_category() {
        let places = TextSearcher::open(&*PLACES).expect("searcher").places();

        let ids = |category: &'static str, bbox| {
            places
                .of_kinds(
                    OfKinds {
                        kinds: &[Kind::from(category)],
                        name: "",
                        around: Some(([4.89, 52.37], BIAS_RADIUS_M)),
                        limit: 5,
                    },
                    &[],
                    bbox,
                    &places.request(),
                )
                .expect("nearest")
                .into_iter()
                .map(|hit| hit.record.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids("amenity pharmacy", None),
            ["osm:node:701", "osm:node:702"]
        );
        let amsterdam = BoundingBox {
            min_lon: 4.8,
            min_lat: 52.3,
            max_lon: 5.0,
            max_lat: 52.4,
        };
        assert_eq!(ids("amenity pharmacy", Some(amsterdam)), ["osm:node:701"]);
        assert!(
            places
                .count_of_kinds(&[Kind::from("amenity fast_food")])
                .expect("count")
                > 0
        );
        assert_eq!(ids("amenity fast_food", None), ["osm:node:706"]);
    }

    #[test]
    fn each_kind_in_the_catalog_finds_every_place_with_its_tags_and_no_other() {
        let stated = crate::categories::every_kind()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .map(|kind| {
                let category = match kind.category.split_once(' ') {
                    Some((key, value)) => format!("{key}:{value}"),
                    None => format!("{}:yes", kind.category),
                };
                (kind, category)
            })
            .collect::<Vec<_>>();
        let dir = corpus("search-every-kind", |writer| {
            for (at, (kind, category)) in stated.iter().enumerate() {
                let east = 4.0 + at as f64 * 1e-4;
                let mut record = poi(at as i64 + 1, "Somewhere", category, [east, 52.0]);
                record.details = PoiDetails {
                    tags: kind.tags.to_vec(),
                    ..PoiDetails::default()
                }
                .kept();
                writer.add(&Record::Poi(record), None).expect("place");
            }
        });
        let places = TextSearcher::open(&*dir).expect("searcher").places();
        for (kind, _) in &stated {
            let found = places
                .of_kinds(
                    OfKinds {
                        kinds: &[*kind],
                        name: "",
                        around: None,
                        limit: stated.len(),
                    },
                    &[],
                    None,
                    &places.request(),
                )
                .expect("places of a kind")
                .into_iter()
                .map(|hit| hit.record.id)
                .collect::<std::collections::BTreeSet<_>>();
            let wanted = stated
                .iter()
                .enumerate()
                .filter(|(_, (other, category))| kind.is_of(category, other.tags))
                .map(|(at, _)| format!("osm:node:{}", at + 1))
                .collect::<std::collections::BTreeSet<_>>();
            assert_eq!(found, wanted, "{kind:?}");
            assert!(places.count_of_kinds(&[*kind]).expect("count") >= wanted.len() as u64);
        }
    }

    #[test]
    fn a_place_mapped_as_a_node_and_a_boundary_answers_the_boundary() {
        let searcher = TextSearcher::open(&*PLACES).expect("searcher");
        let hits = searcher
            .search(&TextSearchOptions::new("Exeter", 5))
            .expect("search");
        let ids = hits
            .iter()
            .map(|hit| (hit.record.id.as_str(), hit.record.bbox.is_some()))
            .collect::<Vec<_>>();
        assert_eq!(ids, [("osm:relation:807", true)]);
    }

    #[test]
    fn a_poi_mapped_as_a_node_and_a_building_answers_the_node() {
        let searcher = TextSearcher::open(&*PLACES).expect("searcher").places();
        assert_eq!(top_ids(&searcher, "Providence"), ["osm:node:909"]);
    }

    #[test]
    fn a_named_place_is_near_else_best_known() {
        let searcher = TextSearcher::open(&*PLACES).expect("searcher");
        let request = searcher.request();
        let unstated = searcher
            .typed_places("", &[], &request)
            .expect("typed places");

        let from_seattle = searcher
            .place_search(&Request::new(Budget::DEFAULT))
            .place_point("amsterdam", Some([-122.33, 47.61]), None, &unstated)
            .expect("place");
        assert_eq!(from_seattle.near, None);
        assert_eq!(from_seattle.known, Some([4.89, 52.37]));
        let from_bozeman = searcher
            .place_search(&Request::new(Budget::DEFAULT))
            .place_point("amsterdam", Some([-111.2, 45.7]), None, &unstated)
            .expect("place");
        assert_eq!(from_bozeman.near, Some([-111.3, 45.8]));
    }

    #[test]
    fn a_named_place_may_be_an_alternate_name_or_a_street() {
        let searcher = TextSearcher::open(&*PLACES).expect("searcher");
        let request = searcher.request();
        let unstated = searcher
            .typed_places("", &[], &request)
            .expect("typed places");

        let near = |words| {
            searcher
                .place_search(&Request::new(Budget::DEFAULT))
                .place_point(words, Some([-82.01, 42.0]), None, &unstated)
                .expect("place")
                .near
        };
        assert_eq!(near("florence"), Some([-82.0, 42.0]));
        assert!(near("queen street").is_some());
    }

    #[test]
    fn a_postal_town_or_a_settlement_point_nearby_agrees_with_a_record_outside_it() {
        let searcher = TextSearcher::open(&*AREAS).expect("searcher");

        assert_eq!(
            answer(
                &searcher,
                "hollyhock/street lane/street lorton/locality 22079/postcode"
            ),
            ["osm:way:9020"]
        );
        assert!(
            answer(
                &searcher,
                "hollyhock/street lane/street peoria/locality 22079/postcode"
            )
            .is_empty()
        );
        assert!(answer(&searcher, "hollyhock/street lane/street lorton/locality").is_empty());
        assert_eq!(
            answer(&searcher, "knowsley/street road/street bootle/locality"),
            ["osm:way:9021"]
        );
        assert!(answer(&searcher, "knowsley/street road/street peoria/locality").is_empty());
    }

    #[test]
    fn a_town_being_typed_after_a_place_it_does_not_hold_reads_no_town_written_only_on_addresses() {
        use crate::record::PlaceLayer::{Country, Locality};
        let dir = corpus("coarse-typed-written-town", |writer| {
            let [home] = countries(writer, [("VA", "Varnland", 1, [20.0, 50.0])]);
            let in_home = || chain(&[(Country, home)]);
            let town = place(
                writer,
                Locality,
                "Larkfield",
                ObjectType::Relation,
                2,
                [20.1, 50.1],
                in_home(),
            );
            place(
                writer,
                Locality,
                "Quillmoor",
                ObjectType::Relation,
                3,
                [24.0, 52.0],
                in_home(),
            );
            for (at, number) in ["2", "4", "6"].into_iter().enumerate() {
                write_located(
                    writer,
                    address_record(
                        &format!("osm:node:{}", 8101 + at),
                        number,
                        "Tallow Lane",
                        Some("Larkfield"),
                        None,
                    ),
                    [20.101 + at as f64 * 0.001, 50.101],
                    chain(&[(Country, home), (Locality, town)]),
                );
            }
        });
        let searcher = TextSearcher::open(&dir).expect("searcher");
        let table = &searcher.place_table;
        assert!(
            table.exact("larkfield").iter().any(|&id| table
                .entry(id)
                .expect("entry")
                .row
                .is_none()),
            "the town written on addresses is a name with no record"
        );
        let request = Request::new(Budget::DEFAULT);
        let reading = "quillmoor/locality larkfield/locality";
        let read = Readings {
            plans: vec![reading_plan(&searcher, reading)],
            scores: vec![0.0],
            pieces: vec![tagged(reading)],
            nestings: vec![PlaceNesting::Nested],
            explanation: None,
            text_count: 1,
        };
        searcher
            .place_search(&request)
            .coarse_read(
                "Quillmoor, Larkfield",
                read,
                &Filters::default(),
                None,
                5,
                true,
            )
            .expect("a typed town that holds no stated place reads without failing");
    }

    #[test]
    fn a_typed_country_keeps_the_best_known_city_across_spellings() {
        use crate::record::{Prominence, SourceProvenance};
        let dir = corpus("typed-city-country", |writer| {
            let [home] = countries(writer, [("ES", "Spain", 1, [-3.0, 40.0])]);
            for (id, layer, name, importance) in [
                (2, PlaceLayer::Region, "Ardela", 123),
                (3, PlaceLayer::Locality, "Ardela", 0),
                (4, PlaceLayer::Locality, "Ardéla", 112),
            ] {
                let mut record = place_record(
                    name,
                    "city",
                    [-3.0, 40.0],
                    SourceProvenance::osm(ObjectType::Node, id),
                );
                record.prominence = Prominence {
                    importance,
                    linked: true,
                    languages: 10,
                };
                let mut context = chain(&[(PlaceLayer::Country, home)]).expect("country");
                context.enclosing = vec![home];
                writer
                    .add(&Record::Place(layer, record), Some(context))
                    .expect("place");
            }
        });
        let searcher = TextSearcher::open(&dir).expect("searcher");
        for reading in [
            "ardela/locality spain/country",
            "ardela/region spain/country",
        ] {
            let read = Readings {
                plans: vec![reading_plan(&searcher, reading)],
                scores: vec![0.0],
                pieces: vec![tagged(reading)],
                nestings: vec![PlaceNesting::Nested],
                explanation: None,
                text_count: 1,
            };
            let (hits, _, _) = searcher
                .place_search(&Request::new(Budget::DEFAULT))
                .coarse_read("ardela spain", read, &Filters::default(), None, 5, true)
                .expect("coarse")
                .expect("named city");
            assert_eq!(hits[0].record.id, "osm:node:4");
        }
    }

    #[test]
    fn a_multiword_town_prefix_keeps_its_last_letter_in_the_name() {
        let dir = corpus("typed-town-prefix", |writer| {
            let region = boundary(writer, PlaceLayer::Region, "H", 1, [1.0, 1.0], None);
            let mut context = chain(&[(PlaceLayer::Region, region)]).expect("region");
            context.enclosing = vec![region];
            boundary(
                writer,
                PlaceLayer::Locality,
                "Delta",
                2,
                [1.0, 1.0],
                Some(context),
            );
            boundary(
                writer,
                PlaceLayer::Locality,
                "Delta Heights",
                3,
                [2.0, 2.0],
                None,
            );
        });
        let searcher = TextSearcher::open(&dir).expect("searcher");
        assert!(
            stated_places(
                searcher.queries().place_table,
                "delta h",
                &tagged("delta/locality h/locality"),
                Some("h")
            )
            .expect("places")
            .is_none()
        );
    }

    #[test]
    fn an_unseparated_direction_after_a_street_type_is_not_a_place() {
        for street_type in ["blvd", "st", "avenue", "road"] {
            for direction in ["n", "s", "e", "w", "ne", "sw", "nw", "se"] {
                for label in ["locality", "country"] {
                    let pieces = tagged(&format!(
                        "birch/street {street_type}/street {direction}/{label}"
                    ));
                    let separated = |boundary| {
                        QueryPlan::from_tagged(
                            &pieces,
                            &[],
                            &[false, false, boundary],
                            &[],
                            is_street_type,
                        )
                        .expect("plan")
                    };
                    let joined = separated(false);
                    assert!(joined.context.is_empty(), "{pieces:?}");
                    assert_eq!(
                        joined.subject_texts().last().map(String::as_str),
                        direction_word(direction)
                    );
                    let split = separated(true);
                    assert_eq!(split.context[0].words, [direction], "{pieces:?}");
                }
            }
        }
    }

    #[test]
    fn a_bare_name_in_place_search_admits_a_better_known_poi_at_every_limit() {
        use crate::record::{Prominence, SourceProvenance};
        let dir = corpus("bare-place-and-poi", |writer| {
            for (id, name) in [(101, "Veldar"), (103, "Pernix")] {
                let town = place_record(
                    name,
                    "village",
                    [1.0, 1.0],
                    SourceProvenance::osm(ObjectType::Node, id),
                );
                writer
                    .add(&Record::Place(PlaceLayer::Locality, town), None)
                    .expect("place");
                let mut store = poi(id + 1, name, "amenity:fuel", [2.0, 2.0]);
                store.prominence = Prominence {
                    importance: 150,
                    linked: true,
                    languages: 14,
                };
                writer.add(&store.into(), None).expect("poi");
            }
        });
        let s = TextSearcher::open(&dir).expect("searcher");
        for name in ["Veldar", "Pernix"] {
            for limit in [1, 3, 5, 10] {
                let opts = TextSearchOptions::new(name, limit);
                let places = s.places();
                let hits = places.search(&opts).expect("places");
                assert_eq!(hits[0].record.layer, "poi", "{name} {limit}");
                assert_eq!(
                    s.search(&opts).expect("address")[0].record.layer,
                    "locality"
                );
            }
        }
    }

    #[test]
    fn a_postcode_outside_the_stated_town_is_no_place_answer() {
        use crate::record::PlaceLayer::{Country, Locality};
        let enclosed = |tiers: &[(PlaceLayer, RowIndex)], enclosing: &[RowIndex]| {
            let mut context = chain(tiers).expect("chain");
            context.enclosing = enclosing.to_vec();
            Some(context)
        };
        let dir = corpus("coarse-postcode-outside", |writer| {
            let [home, away] = countries(
                writer,
                [
                    ("CH", "Helvaria", 1, [7.9, 46.6]),
                    ("NO", "Nordmark", 2, [10.5, 59.9]),
                ],
            );
            let town = place(
                writer,
                Locality,
                "Wellmoor",
                ObjectType::Relation,
                3,
                [7.9, 46.6],
                enclosed(&[(Country, home)], &[home]),
            );
            writer
                .add(
                    &postcode_record("3825", None, [7.9, 46.6]),
                    enclosed(&[(Country, home), (Locality, town)], &[town, home]),
                )
                .expect("postcode");
            writer
                .add(
                    &postcode_record("4821", None, [10.5, 59.9]),
                    enclosed(&[(Country, away)], &[away]),
                )
                .expect("postcode");
        });
        let searcher = TextSearcher::open(&dir).expect("searcher");
        let request = Request::new(Budget::DEFAULT);
        let coarse = |reading: &str| {
            let read = Readings {
                plans: vec![reading_plan(&searcher, reading)],
                scores: vec![0.0],
                pieces: vec![tagged(reading)],
                nestings: vec![PlaceNesting::Nested],
                explanation: None,
                text_count: 1,
            };
            let text = tagged(reading)
                .into_iter()
                .map(|piece| piece.token)
                .collect::<Vec<_>>()
                .join(" ");
            searcher
                .place_search(&request)
                .coarse_read(&text, read, &Filters::default(), None, 5, false)
                .expect("coarse")
                .map(|(hits, _, _)| {
                    hits.into_iter()
                        .map(|hit| (hit.record.layer, hit.fallback))
                        .collect::<Vec<_>>()
                })
        };
        assert_eq!(
            coarse("3825/postcode wellmoor/locality").expect("the town's own postcode")[0],
            ("postcode".to_string(), false)
        );
        assert_eq!(coarse("4821/postcode wellmoor/locality"), None);
    }

    #[test]
    fn a_place_search_answers_with_the_places_so_named_the_best_known_first() {
        let places = TextSearcher::open(&*PLACES).expect("searcher").places();
        assert_eq!(top_ids(&places, "Stedelijk Museum")[0], "osm:node:1302");
        assert_eq!(top_ids(&places, "Van Gogh Museum")[0], "osm:node:1303");
        assert_eq!(
            top_ids(&places, "AMS")[0],
            "osm:node:1305",
            "an exact other name of the better known"
        );
    }

    const SCOPE_LIMIT: usize = 5;

    const SCOPE_WIDE_LIMIT: usize = 50;

    #[test]
    fn a_place_named_with_an_area_obeys_the_requested_country() {
        let searcher = TextSearcher::open(&*SCOPES).expect("searcher");
        let mut options = TextSearchOptions::new("Lindon Belgium", SCOPE_LIMIT);
        assert_eq!(
            hit_ids(
                &searcher
                    .place_in_area(&options, &searcher.request())
                    .expect("place in area")
            ),
            ["osm:node:9202"],
        );
        options.countries.push("FR".to_owned());
        assert!(
            searcher
                .place_in_area(&options, &searcher.request())
                .expect("area")
                .is_empty()
        );
    }

    #[test]
    fn an_area_being_typed_holds_a_place_only_after_a_comma() {
        let searcher = TextSearcher::open(&*SCOPES).expect("searcher");
        let typed = |query: &str| {
            searcher
                .place_in_area(
                    &TextSearchOptions::new(query, SCOPE_LIMIT),
                    &searcher.request(),
                )
                .expect("place in area")
                .into_iter()
                .map(|hit| hit.record.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(typed("Lindon, Belg"), ["osm:node:9202"]);
        assert!(
            typed("Lindon Belg").is_empty(),
            "a word begun in the field of a name may go on to name a record"
        );
    }

    fn in_scope_of(pack: &pack::Reader, options: &TextSearchOptions, hit: &TextSearchHit) -> bool {
        let layer = options
            .layer
            .as_deref()
            .is_none_or(|layer| layer == hit.record.layer);
        let bbox = options.bbox.is_none_or(|bbox| {
            hit.record
                .point
                .is_some_and(|point| bbox.contains(point.lon, point.lat))
        });
        let country = options.countries.is_empty()
            || reach::country_of(pack, hit.record_id)
                .expect("country")
                .is_some_and(|code| {
                    options
                        .countries
                        .iter()
                        .any(|wanted| wanted == code.as_str())
                });
        layer && bbox && country
    }

    type EntryPoint<'a> = (
        &'static str,
        bool,
        Box<dyn Fn(&TextSearchOptions) -> Vec<TextSearchHit> + Sync + 'a>,
    );

    fn entry_points<'a>(
        searcher: &'a TextSearcher,
        places: &'a TextSearcher,
    ) -> Vec<EntryPoint<'a>> {
        let geocode = |options: &TextSearchOptions| {
            let fields = AddressGeocodeOptions {
                countries: options.countries.clone(),
                address: options.query.clone(),
                locality: None,
                region: None,
                postcode: None,
                limit: options.limit,
                layer: options.layer.clone(),
            };
            searcher
                .geocode_address_scoped(&fields, None, options.bbox)
                .expect("geocode")
                .map(|found| found.hit)
                .into_iter()
                .collect()
        };
        vec![
            (
                "search",
                true,
                Box::new(|options| searcher.search(options).expect("search")),
            ),
            (
                "places",
                true,
                Box::new(|options| places.search(options).expect("places")),
            ),
            (
                "autocomplete",
                true,
                Box::new(|options| searcher.autocomplete_text(options).expect("autocomplete")),
            ),
            (
                "place autocomplete",
                true,
                Box::new(|options| places.autocomplete_text(options).expect("autocomplete")),
            ),
            (
                "short name",
                true,
                Box::new(|options| {
                    searcher
                        .completion(&Request::new(Budget::DEFAULT))
                        .short_named(options)
                        .expect("short name")
                }),
            ),
            (
                "suggest",
                false,
                Box::new(|options| suggest_text(searcher, places, options).expect("suggest")),
            ),
            (
                "place in area",
                false,
                Box::new(|options| {
                    searcher
                        .place_in_area(options, &searcher.request())
                        .expect("area")
                }),
            ),
            (
                "postcode",
                false,
                Box::new(|options| searcher.postcode_reading(options).expect("postcode")),
            ),
            ("geocode fields", true, Box::new(geocode)),
        ]
    }

    #[test]
    fn every_entry_point_answers_inside_its_scope_and_misses_no_hit_there() {
        let searcher = TextSearcher::open(&*SCOPES).expect("searcher");
        let places = searcher.places();
        let queries = [
            "12 Maple Street",
            "Maple Street",
            "Lindon",
            "Lind",
            "Lindon Bakery",
            "4410",
        ];
        let layers = [
            None,
            Some(Layer::Address),
            Some(Layer::Street),
            Some(Layer::Locality),
            Some(Layer::Poi),
            Some(Layer::Postcode),
        ];
        let country_sets: [&[&str]; 5] =
            [&[], &["FR"], &["BE"], &["FR", "NL"], &["FR", "BE", "NL"]];
        let boxes = [
            None,
            Some(BoundingBox {
                min_lon: 1.5,
                min_lat: 46.5,
                max_lon: 2.5,
                max_lat: 47.5,
            }),
            Some(BoundingBox {
                min_lon: 3.5,
                min_lat: 49.5,
                max_lon: 5.5,
                max_lat: 52.5,
            }),
        ];
        let entries = entry_points(&searcher, &places);
        let cells = entries
            .iter()
            .flat_map(|entry| queries.iter().map(move |query| (entry, *query)))
            .collect::<Vec<_>>();
        let next = std::sync::atomic::AtomicUsize::new(0);
        let threads = std::thread::available_parallelism().map_or(1, usize::from);
        std::thread::scope(|scope| {
            for _ in 0..threads {
                scope.spawn(|| {
                    while let Some(&((entry, layered, answer), query)) =
                        cells.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
                    {
                        let everything = answer(&TextSearchOptions::new(query, SCOPE_WIDE_LIMIT));
                        for layer in layers.iter().filter(|layer| *layered || layer.is_none()) {
                            for countries in country_sets {
                                for bbox in boxes {
                                    let scope = TextSearchOptions {
                                        layer: layer.map(|layer| layer.as_str().to_owned()),
                                        countries: countries
                                            .iter()
                                            .map(|code| (*code).to_owned())
                                            .collect(),
                                        bbox,
                                        ..TextSearchOptions::new(query, SCOPE_LIMIT)
                                    };
                                    let hits = answer(&scope);
                                    for hit in &hits {
                                        assert!(
                                            in_scope_of(&searcher.pack, &scope, hit),
                                            "{entry} answered {} ({}) outside {scope:?}",
                                            hit.record.id,
                                            hit.record.layer,
                                        );
                                    }
                                    let inside = everything
                                        .iter()
                                        .filter(|hit| {
                                            !hit.fallback
                                                && in_scope_of(&searcher.pack, &scope, hit)
                                        })
                                        .map(|hit| hit.record.id.as_str())
                                        .collect::<HashSet<_>>();
                                    assert!(
                                        hits.len() >= inside.len().min(SCOPE_LIMIT),
                                        "{entry} answered {} of the {} hits inside {scope:?}",
                                        hits.len(),
                                        inside.len(),
                                    );
                                    if inside.len() <= SCOPE_LIMIT {
                                        let answered = hits
                                            .iter()
                                            .filter(|hit| !hit.fallback)
                                            .map(|hit| hit.record.id.as_str())
                                            .collect::<HashSet<_>>();
                                        assert!(
                                            inside.is_subset(&answered),
                                            "{entry} answered {answered:?}, expected {inside:?} inside {scope:?}",
                                        );
                                    }
                                }
                            }
                        }
                    }
                });
            }
        });
    }

    #[test]
    fn a_country_asked_for_under_its_own_code_is_found_by_its_name_a_typo_and_a_prefix() {
        let searcher = TextSearcher::open(&*SCOPES).expect("searcher");
        let places = searcher.places();
        let entries = entry_points(&searcher, &places);
        for (name, queries) in [
            ("search", ["Belgium", "Belgum"].as_slice()),
            ("geocode fields", &["Belgium", "Belgum"]),
            ("autocomplete", &["Belgium", "Belgum", "Belg"]),
            ("suggest", &["Belgium", "Belgum", "Belg"]),
        ] {
            let (.., answer) = entries
                .iter()
                .find(|(entry, ..)| *entry == name)
                .expect("entry point");
            for query in queries {
                let hits = answer(&TextSearchOptions {
                    countries: vec!["BE".to_owned()],
                    ..TextSearchOptions::new(*query, SCOPE_LIMIT)
                });
                assert_eq!(hit_ids(&hits), ["osm:relation:9102"], "{name} {query}");
            }
        }
    }
}
