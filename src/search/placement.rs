use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Tier {
    Country,
    Region,
    District,
    Town,
}

impl Tier {
    fn of(layer: Layer) -> Option<Self> {
        match layer {
            Layer::Country => Some(Self::Country),
            Layer::Region => Some(Self::Region),
            Layer::District => Some(Self::District),
            Layer::Locality | Layer::Neighbourhood | Layer::Place => Some(Self::Town),
            Layer::Address
            | Layer::Interpolation
            | Layer::Poi
            | Layer::Postcode
            | Layer::Street => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Area {
    pub(super) id: RowIndex,
    pub(super) tier: Tier,
    pub(super) point: bool,
}

#[derive(Debug, Clone)]
pub(super) struct Stated {
    pub(super) label: Label,
    pub(super) names: Vec<Vec<String>>,
    pub(super) ids: Vec<Area>,
    pub(super) postal: bool,
    pub(super) crowded: Vec<RowIndex>,
    pub(super) adopted: bool,
}

impl Stated {
    fn holds_id(&self, id: RowIndex) -> bool {
        self.ids.iter().any(|area| area.id == id)
    }

    fn has_points(&self) -> bool {
        self.ids.iter().any(|area| area.point)
    }

    fn named(&self, name: &str) -> bool {
        let words = name.split_whitespace().collect::<Vec<_>>();
        self.names.iter().any(|stated| {
            stated.len() == words.len() && stated.iter().all(|word| words.contains(&word.as_str()))
        })
    }

    fn within(&self, name: &str) -> bool {
        let words = name.split_whitespace().collect::<Vec<_>>();
        self.names.iter().any(|stated| {
            stated.len() < words.len() && stated.iter().all(|word| words.contains(&word.as_str()))
        })
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct StatedPlaces {
    pub(super) countries: Vec<CountryCode>,
    pub(super) requested: bool,
    pub(super) region: Option<Stated>,
    pub(super) district: Option<Stated>,
    pub(super) town: Option<Stated>,
    pub(super) detail: Option<Stated>,
    pub(super) region_town: Option<Stated>,
    pub(super) postcode: QueryPostcode,
}

impl StatedPlaces {
    pub(super) fn with_best(
        mut self,
        plan: &QueryPlan,
        best: &Self,
        best_plan: &QueryPlan,
    ) -> Self {
        let placed = plan
            .context
            .iter()
            .flat_map(|part| &part.words)
            .collect::<HashSet<_>>();
        let unread = |words: &[&String]| words.iter().all(|word| !placed.contains(word));
        let adopt = |own: &mut Option<Stated>, best: &Option<Stated>| {
            if own.is_none()
                && let Some(best) = best
                && unread(&best.names.iter().flatten().collect::<Vec<_>>())
            {
                *own = Some(best.clone());
            }
        };
        let had_region = self.region.is_some();
        adopt(&mut self.region, &best.region);
        if !had_region && self.region.is_some() {
            self.region_town.clone_from(&best.region_town);
        }
        adopt(&mut self.district, &best.district);
        adopt(&mut self.town, &best.town);
        let had_detail = self.detail.is_some();
        adopt(&mut self.detail, &best.detail);
        if !had_detail && let Some(detail) = &mut self.detail {
            detail.adopted = true;
        }
        let unread_countries = unread(
            &best_plan
                .context
                .iter()
                .filter(|part| part.label == Label::Country)
                .flat_map(|part| &part.words)
                .collect::<Vec<_>>(),
        );
        if self.countries.is_empty() && unread_countries {
            self.countries.clone_from(&best.countries);
        }
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Stand {
    Holds,
    Partly,
    Silent,
    Contradicts,
}

impl Stand {
    fn holds(self) -> bool {
        matches!(self, Self::Holds | Self::Partly)
    }

    pub(super) fn part(stand: Option<Self>) -> PartMatch {
        match stand {
            Some(Self::Holds) => PartMatch::Matched,
            Some(Self::Partly) => PartMatch::Partial,
            Some(Self::Silent | Self::Contradicts) | None => PartMatch::Unmatched,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Placement {
    #[default]
    Held,
    Detail,
    Silent,
    Postcode,
    Outside,
    Abroad,
}

impl Placement {
    pub(super) fn is_outside(self) -> bool {
        matches!(self, Self::Outside | Self::Abroad)
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Verdict {
    pub(super) placement: Placement,
    pub(super) country: Option<Stand>,
    pub(super) region: Option<Stand>,
    pub(super) district: Option<Stand>,
    pub(super) town: Option<Stand>,
    pub(super) detail: Option<Stand>,
    pub(super) postcode: Option<Stand>,
}

impl Verdict {
    fn only_the_town_contradicts(self) -> bool {
        [
            self.country,
            self.region,
            self.district,
            self.detail,
            self.postcode,
        ]
        .into_iter()
        .all(|stand| stand != Some(Stand::Contradicts))
    }
}

#[derive(Debug, Default)]
pub(super) struct Chain {
    country: Option<CountryCode>,
    regions: Vec<RowIndex>,
    districts: Vec<RowIndex>,
    towns: Vec<RowIndex>,
    polygon_towns: bool,
    district_names: Vec<String>,
    town_names: Vec<(RowIndex, String)>,
    finer: Vec<(RowIndex, String)>,
}

impl Chain {
    fn shares(&self, homes: &[RowIndex]) -> bool {
        homes
            .iter()
            .any(|home| self.districts.contains(home) || self.regions.contains(home))
    }
}

#[derive(Debug, Clone)]
pub(super) struct Settlement {
    pub(super) id: RowIndex,
    pub(super) names: Vec<String>,
}

pub(super) struct Placer<'j, 'a> {
    pub(super) judging: &'j judging::Judging<'a>,
}

struct Record<'h> {
    hit: &'h TextSearchHit,
    chain: Rc<Chain>,
    tier: Option<Tier>,
    towns: Vec<String>,
}

impl Record<'_> {
    fn finer(&self, level: Tier) -> bool {
        self.tier.is_some_and(|tier| level > tier)
    }

    fn in_chain(&self, area: &Area, town: &Stated) -> bool {
        let chain = &self.chain;
        chain.regions.contains(&area.id)
            || chain.towns.contains(&area.id)
            || (chain.districts.contains(&area.id)
                && (chain.towns.is_empty() || !town.crowded.contains(&area.id)))
    }

    fn is(&self, stated: &Stated) -> bool {
        stated.holds_id(self.hit.record_id)
    }
}

impl Placer<'_, '_> {
    fn pack(&self) -> &pack::Reader {
        self.judging.postcodes.queries.pack
    }

    fn dictionaries(&self) -> &Dictionaries {
        self.judging.postcodes.queries.tagger.dictionaries()
    }

    pub(super) fn resolve(&self, plan: &QueryPlan, requested: &[String]) -> Result<StatedPlaces> {
        let dictionaries = self.dictionaries();
        let covered = |country: &CountryCode| dictionaries.country_weight(*country) > 0.0;
        let mut places = StatedPlaces {
            postcode: self.judging.postcodes.query_postcode(plan)?,
            ..StatedPlaces::default()
        };
        let mut countries_written = false;
        let mut candidates = Vec::<(Stated, Origin)>::new();
        let known = self
            .judging
            .postcodes
            .queries
            .known_area_words(plan.locality_words())?;
        for (piece, part) in plan.context.iter().enumerate() {
            match part.label {
                Label::Country => {
                    countries_written = true;
                    let country = dictionary_key(&part.words.join(" "))
                        .and_then(|key| dictionaries.get(NameField::Country, &key))
                        .and_then(|entry| entry.country)
                        .filter(covered);
                    if let Some(country) = country
                        && !places.countries.contains(&country)
                    {
                        places.countries.push(country);
                    }
                }
                Label::Region if places.region.is_none() => {
                    let ids = self.areas_named(&part.words, part.corrected.as_deref(), |key| {
                        dictionaries.regions(key)
                    })?;
                    if !ids.is_empty() {
                        places.region = Some(Stated {
                            label: Label::Region,
                            names: vec![part.words.clone()],
                            ids,
                            postal: false,
                            crowded: Vec::new(),
                            adopted: false,
                        });
                    }
                }
                Label::Locality => {
                    candidates.extend(self.localities(piece, part, &known)?);
                }
                _ => {}
            }
        }
        places.requested = !countries_written && !requested.is_empty();
        let mut towns = Vec::<(Stated, Origin)>::new();
        let mut districts = Vec::<(Stated, Origin)>::new();
        for (stated, origin) in candidates {
            let only = |tier: Tier| {
                !stated.ids.is_empty() && stated.ids.iter().all(|area| area.tier == tier)
            };
            if only(Tier::Region) {
                match &places.region {
                    None => places.region = Some(stated),
                    Some(region) if stated.ids.iter().any(|area| region.holds_id(area.id)) => {}
                    Some(_) => towns.push((stated, origin)),
                }
            } else if only(Tier::District) {
                districts.push((stated, origin));
            } else {
                towns.push((stated, origin));
            }
        }
        for (district, origin) in districts {
            let with_town = places.district.is_none()
                && towns
                    .iter()
                    .any(|(town, _)| self.nest(&district.ids, &town.ids));
            if with_town {
                places.district = Some(district);
            } else {
                towns.push((district, origin));
            }
        }
        towns.sort_by_key(|(_, origin)| *origin);
        let mut towns = towns.into_iter();
        match (towns.next(), towns.next()) {
            (Some((town, _)), None) => places.town = Some(town),
            (Some(first), Some(second)) => {
                let (town, detail) = self.town_and_detail(first, second)?;
                places.town = Some(town);
                places.detail = Some(detail);
            }
            (None, _) => {}
        }
        if let Some(town) = &mut places.town {
            town.crowded = self.crowded(&town.ids)?;
        }
        if places.town.is_none()
            && let Some(region) = &places.region
            && region.label == Label::Region
        {
            let ids = region
                .names
                .iter()
                .map(|name| self.areas_named(name, None, |key| dictionaries.areas(key)))
                .collect::<Result<Vec<_>>>()?
                .into_iter()
                .flatten()
                .filter(|area| area.tier == Tier::Town)
                .collect::<Vec<_>>();
            let known = self
                .judging
                .postcodes
                .queries
                .known_area_words(region.names.iter().flatten())?;
            let named = region
                .names
                .iter()
                .flatten()
                .all(|word| known.contains(word));
            if !ids.is_empty() || named {
                places.region_town = Some(Stated {
                    label: Label::Locality,
                    names: region.names.clone(),
                    ids,
                    postal: false,
                    crowded: Vec::new(),
                    adopted: false,
                });
            }
        }
        self.keep_nesting(&mut places);
        if let Some(town) = &mut places.town
            && !places.postcode.forms.is_empty()
        {
            town.postal = self
                .judging
                .postcodes
                .queries
                .postal_town(&town.names, &places.postcode.exact)?;
        }
        Ok(places)
    }

    fn localities(
        &self,
        piece: usize,
        part: &ContextPart,
        known: &HashSet<String>,
    ) -> Result<Vec<(Stated, Origin)>> {
        let dictionaries = self.dictionaries();
        let stated = |names: Vec<Vec<String>>, ids: Vec<Area>| Stated {
            label: Label::Locality,
            names,
            ids,
            postal: false,
            crowded: Vec::new(),
            adopted: false,
        };
        let whole = self.areas_named(&part.words, part.corrected.as_deref(), |key| {
            dictionaries.areas(key)
        })?;
        if !whole.is_empty() {
            return Ok(vec![(
                stated(vec![part.words.clone()], whole),
                Origin { piece, run: 0 },
            )]);
        }
        let runs = self
            .judging
            .postcodes
            .queries
            .place_runs(&part.words, known);
        if runs.is_empty() {
            return Ok(if part.words.iter().all(|word| known.contains(word)) {
                vec![(
                    stated(vec![part.words.clone()], Vec::new()),
                    Origin { piece, run: 0 },
                )]
            } else {
                Vec::new()
            });
        }
        let ids = runs
            .iter()
            .map(|run| self.areas_named(run, None, |key| dictionaries.areas(key)))
            .collect::<Result<Vec<_>>>()?;
        let any = runs.len() > 1
            && ids.iter().all(|ids| !ids.is_empty())
            && ids
                .iter()
                .enumerate()
                .all(|(index, left)| ids[index + 1..].iter().all(|right| !self.nest(left, right)));
        if any {
            return Ok(vec![(
                stated(runs, ids.into_iter().flatten().collect()),
                Origin { piece, run: 0 },
            )]);
        }
        Ok(runs
            .into_iter()
            .zip(ids)
            .enumerate()
            .map(|(run, (name, ids))| (stated(vec![name], ids), Origin { piece, run }))
            .collect())
    }

    fn areas_named(
        &self,
        words: &[String],
        corrected: Option<&[String]>,
        lookup: impl Fn(&str) -> Vec<u32>,
    ) -> Result<Vec<Area>> {
        let expanded = words
            .iter()
            .map(|word| {
                PLACE_SHORT_FORMS
                    .iter()
                    .find(|(short, _)| short == word)
                    .map_or(word.as_str(), |(_, long)| *long)
            })
            .collect::<Vec<_>>()
            .join(" ");
        let initials = (words.len() > 1 && words.iter().all(|word| word.chars().count() == 1))
            .then(|| words.concat());
        let keys = std::iter::once(words.join(" "))
            .chain(corrected.map(|corrected| corrected.join(" ")))
            .chain(std::iter::once(expanded))
            .chain(initials);
        let Some(ids) = keys
            .filter_map(|text| dictionary_key(&text))
            .map(|key| lookup(&key))
            .find(|ids| !ids.is_empty())
        else {
            return Ok(Vec::new());
        };
        let records = self.pack().records();
        let mut areas = Vec::with_capacity(ids.len());
        for id in ids {
            let id = RowIndex::from(id);
            let header = records.header(id)?;
            if let Some(tier) = Tier::of(header.layer) {
                areas.push(Area {
                    id,
                    tier,
                    point: header.object()?.0 == ObjectType::Node,
                });
            }
        }
        Ok(areas)
    }

    fn crowded(&self, ids: &[Area]) -> Result<Vec<RowIndex>> {
        let towns = ids
            .iter()
            .filter(|area| area.tier == Tier::Town)
            .copied()
            .collect::<Vec<_>>();
        let mut crowded = Vec::new();
        for district in ids.iter().filter(|area| area.tier == Tier::District) {
            if self.encloses(std::slice::from_ref(district), &towns)? {
                crowded.push(district.id);
            }
        }
        Ok(crowded)
    }

    fn home_areas(&self, town: &Stated, session: &Session) -> Result<Rc<[RowIndex]>> {
        let key = format!("{:?}{:?}", town.names, town.ids);
        if let Some(homes) = session.homes.borrow().get(&key) {
            return Ok(Rc::clone(homes));
        }
        let mut places = town.ids.iter().map(|area| area.id).collect::<Vec<_>>();
        if places.is_empty() {
            for name in &town.names {
                if let Some(key) = search_key(&name.join(" ")) {
                    places.extend(self.judging.postcodes.queries.places_named(&key)?);
                }
            }
        }
        let mut homes = Vec::new();
        for place in places {
            let Some(context) = self.pack().boundary_context(place)? else {
                continue;
            };
            let entries = context.admin_context.entries();
            let tiered = |layers: [PlaceLayer; 2]| {
                entries
                    .iter()
                    .filter(|entry| layers.iter().any(|layer| entry.tiers.contains(*layer)))
                    .map(|entry| entry.record_id)
                    .collect::<Vec<_>>()
            };
            let districts = tiered([PlaceLayer::District, PlaceLayer::SubDistrict]);
            homes.extend(if districts.is_empty() {
                tiered([PlaceLayer::Region, PlaceLayer::SubRegion])
            } else {
                districts
            });
        }
        homes.sort_unstable();
        homes.dedup();
        let homes: Rc<[RowIndex]> = homes.into();
        session.homes.borrow_mut().insert(key, Rc::clone(&homes));
        Ok(homes)
    }

    fn nest(&self, left: &[Area], right: &[Area]) -> bool {
        let ids = |areas: &[Area]| {
            areas
                .iter()
                .filter_map(|area| u32::try_from(area.id).ok())
                .collect::<Vec<_>>()
        };
        left.iter()
            .any(|area| right.iter().any(|other| other.id == area.id))
            || self.dictionaries().nest(&ids(left), &ids(right))
    }

    fn encloses(&self, outer: &[Area], inner: &[Area]) -> Result<bool> {
        for area in inner {
            let Some(context) = self.pack().boundary_context(area.id)? else {
                continue;
            };
            if context
                .admin_context
                .entries()
                .iter()
                .any(|entry| outer.iter().any(|outer| outer.id == entry.record_id))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn town_and_detail(
        &self,
        (first, first_at): (Stated, Origin),
        (second, second_at): (Stated, Origin),
    ) -> Result<(Stated, Stated)> {
        match (first.ids.is_empty(), second.ids.is_empty()) {
            (false, false) if self.nest(&first.ids, &second.ids) => {
                if self.encloses(&first.ids, &second.ids)? {
                    Ok((first, second))
                } else {
                    Ok((second, first))
                }
            }
            (false, false) => Ok((first, second)),
            (false, true) if first_at.piece == second_at.piece => Ok((first, second)),
            _ => Ok((second, first)),
        }
    }

    fn keep_nesting(&self, places: &mut StatedPlaces) {
        let held = [
            &places.region,
            &places.district,
            &places.town,
            &places.detail,
        ]
        .map(|stated| {
            stated
                .as_ref()
                .map(|stated| stated.ids.clone())
                .unwrap_or_default()
        });
        let slots = [
            &mut places.region,
            &mut places.district,
            &mut places.town,
            &mut places.detail,
        ];
        for (index, slot) in slots.into_iter().enumerate() {
            let Some(stated) = slot else {
                continue;
            };
            let others = held
                .iter()
                .enumerate()
                .filter(|(other, ids)| *other != index && !ids.is_empty())
                .map(|(_, ids)| ids)
                .collect::<Vec<_>>();
            let nesting = stated
                .ids
                .iter()
                .filter(|area| {
                    others
                        .iter()
                        .all(|others| self.nest(std::slice::from_ref(area), others))
                })
                .copied()
                .collect::<Vec<_>>();
            if !nesting.is_empty() {
                stated.ids = nesting;
            }
        }
    }

    pub(super) fn judge(
        &self,
        stated: &StatedPlaces,
        hit: &TextSearchHit,
        session: &Session,
    ) -> Result<Verdict> {
        let record = self.record(hit, session)?;
        let country_of = record.hit.features.country.or(record.chain.country);
        let country = if stated.countries.is_empty() {
            stated.requested.then_some(Stand::Holds)
        } else {
            Some(match country_of {
                Some(country) if stated.countries.contains(&country) => Stand::Holds,
                Some(_) => Stand::Contradicts,
                None => Stand::Silent,
            })
        };
        let region = match stated.region.as_ref() {
            Some(region) => {
                let stand = self.region_stand(region, &record);
                let as_town = match &stated.region_town {
                    Some(town) if stand != Stand::Holds => {
                        self.town_stand(town, &stated.postcode, &record, session)? == Stand::Holds
                    }
                    _ => false,
                };
                Some(if as_town { Stand::Holds } else { stand })
            }
            None => None,
        };
        let district = stated.district.as_ref().map(|district| {
            if record.finer(Tier::District) {
                Stand::Silent
            } else if record.is(district)
                || district
                    .ids
                    .iter()
                    .any(|area| record.chain.districts.contains(&area.id))
            {
                Stand::Holds
            } else if record.chain.districts.is_empty() {
                Stand::Silent
            } else {
                Stand::Contradicts
            }
        });
        let town = stated
            .town
            .as_ref()
            .map(|town| self.town_stand(town, &stated.postcode, &record, session))
            .transpose()?;
        let detail = match &stated.detail {
            Some(detail) => Some(self.detail_stand(detail, stated.town.as_ref(), &record)?),
            None => None,
        };
        let postcode = if stated.postcode.forms.is_empty() {
            None
        } else {
            Some(
                match self
                    .judging
                    .postcodes
                    .postcode_standing(hit, &stated.postcode)?
                {
                    Some(Standing::Own) => Stand::Holds,
                    Some(Standing::Taken) => Stand::Partly,
                    Some(Standing::Contradicts) => Stand::Contradicts,
                    None => Stand::Silent,
                },
            )
        };
        let contradicts = |stand: Option<Stand>| stand == Some(Stand::Contradicts);
        let finest = detail.or(town).or(region).or(country);
        let placement = if contradicts(country) {
            Placement::Abroad
        } else if [region, district, town, detail]
            .into_iter()
            .any(contradicts)
        {
            Placement::Outside
        } else if contradicts(postcode) {
            Placement::Postcode
        } else if finest.is_none_or(Stand::holds) {
            Placement::Held
        } else if town.is_some_and(Stand::holds) && detail == Some(Stand::Silent) {
            Placement::Detail
        } else {
            Placement::Silent
        };
        Ok(Verdict {
            placement,
            country,
            region,
            district,
            town,
            detail,
            postcode,
        })
    }

    pub(super) fn names_stated_towns(
        &self,
        stated: &StatedPlaces,
        hit: &TextSearchHit,
        session: &Session,
    ) -> Result<bool> {
        let record = self.record(hit, session)?;
        let names = |stated: &Stated| {
            record.is(stated) || record.towns.iter().any(|town| stated.named(town))
        };
        Ok(stated.town.as_ref().is_some_and(names) && stated.detail.as_ref().is_none_or(names))
    }

    pub(super) fn keep_outside(
        &self,
        hits: &mut Vec<TextSearchHit>,
        outside: Vec<Candidate>,
        stated: &[StatedPlaces],
        numbered: Option<&QueryPlan>,
        limit: usize,
        session: &Session,
    ) -> Result<()> {
        let found_inside = numbered.is_some_and(|plan| {
            hits.iter()
                .any(|hit| !hit.placement.is_outside() && carries_asked_house(plan, &hit.record))
        });
        for candidate in outside {
            let stated = &stated[candidate.reading];
            let mut hit = candidate.hit;
            let kept = match (numbered, &stated.town) {
                (None, _) => true,
                (Some(_), Some(town)) if !found_inside => {
                    self.names_stated_towns(stated, &hit, session)?
                        || (self
                            .judge(stated, &hit, session)?
                            .only_the_town_contradicts()
                            && self
                                .chain(&hit, session)?
                                .shares(&self.home_areas(town, session)?))
                }
                (Some(_), _) => false,
            };
            if kept && !hits.iter().any(|held| held.record_id == hit.record_id) {
                hit.fallback = true;
                hits.push(hit);
            }
        }
        hits.truncate(limit.max(1));
        Ok(())
    }

    fn record<'h>(&self, hit: &'h TextSearchHit, session: &Session) -> Result<Record<'h>> {
        let chain = self.chain(hit, session)?;
        let address = &hit.record.address;
        let mut towns = [&address.locality, &address.place]
            .into_iter()
            .flatten()
            .chain(&address.areas)
            .filter_map(|name| normalized_for_match(Some(name)))
            .chain(chain.town_names.iter().map(|(_, name)| name.clone()))
            .collect::<Vec<_>>();
        if towns.is_empty() {
            towns.clone_from(&chain.district_names);
        }
        Ok(Record {
            hit,
            chain,
            tier: Layer::parse(&hit.record.layer).and_then(Tier::of),
            towns,
        })
    }

    fn chain(&self, hit: &TextSearchHit, session: &Session) -> Result<Rc<Chain>> {
        let pack = self.pack();
        let Some(reference) = pack.records().header(hit.record_id)?.context else {
            return Ok(Rc::default());
        };
        if let Some(chain) = session.chains.borrow().get(&reference.tuple_id) {
            return Ok(Rc::clone(chain));
        }
        let mut chain = Chain::default();
        if let Some(context) = pack.boundary_context(hit.record_id)? {
            let tuple = &context.admin_context;
            chain.country = tuple
                .country_record_id()
                .and_then(|country| pack.country_code(country));
            for entry in tuple.entries() {
                let tiers = &entry.tiers;
                let region =
                    tiers.contains(PlaceLayer::Region) || tiers.contains(PlaceLayer::SubRegion);
                let district =
                    tiers.contains(PlaceLayer::District) || tiers.contains(PlaceLayer::SubDistrict);
                let town = tiers.iter().any(|tier| tier > PlaceLayer::SubDistrict);
                let finer = tiers.iter().any(|tier| {
                    matches!(
                        tier,
                        PlaceLayer::SubLocality
                            | PlaceLayer::Neighbourhood
                            | PlaceLayer::SubNeighbourhood
                    )
                });
                if region {
                    chain.regions.push(entry.record_id);
                }
                if !(district || town) {
                    continue;
                }
                let names = pack
                    .context_record(entry.record_id)?
                    .into_iter()
                    .flat_map(|record| [record.label, record.name])
                    .filter_map(|name| normalized_for_match(Some(&name)))
                    .collect::<Vec<_>>();
                if district {
                    chain.districts.push(entry.record_id);
                    chain.district_names.extend(names.iter().cloned());
                }
                if finer {
                    chain
                        .finer
                        .extend(names.iter().map(|name| (entry.record_id, name.clone())));
                }
                if town {
                    chain.polygon_towns |= tiers
                        .iter()
                        .any(|tier| tier > PlaceLayer::SubDistrict && tier < PlaceLayer::Place)
                        && pack.records().header(entry.record_id)?.object()?.0 != ObjectType::Node;
                    chain.towns.push(entry.record_id);
                    chain
                        .town_names
                        .extend(names.into_iter().map(|name| (entry.record_id, name)));
                }
            }
        }
        let chain = Rc::new(chain);
        session
            .chains
            .borrow_mut()
            .insert(reference.tuple_id, Rc::clone(&chain));
        Ok(chain)
    }

    fn region_stand(&self, region: &Stated, record: &Record<'_>) -> Stand {
        if record.finer(Tier::Region) {
            return Stand::Silent;
        }
        let dictionaries = self.dictionaries();
        let in_group = || {
            record.chain.regions.iter().any(|chained| {
                u32::try_from(*chained).is_ok_and(|chained| {
                    dictionaries
                        .region_groups(chained)
                        .into_iter()
                        .any(|group| region.holds_id(RowIndex::from(group)))
                })
            })
        };
        let by_address = || {
            record
                .hit
                .record
                .address
                .region
                .as_deref()
                .and_then(search_key)
                .is_some_and(|stated| {
                    let words = stated.split_whitespace().collect::<HashSet<_>>();
                    region
                        .names
                        .iter()
                        .any(|name| name.iter().all(|word| words.contains(word.as_str())))
                })
        };
        if record.is(region)
            || region
                .ids
                .iter()
                .any(|area| record.chain.regions.contains(&area.id))
            || in_group()
            || by_address()
        {
            Stand::Holds
        } else if record.chain.regions.is_empty() {
            Stand::Silent
        } else {
            Stand::Contradicts
        }
    }

    fn town_stand(
        &self,
        town: &Stated,
        postcode: &QueryPostcode,
        record: &Record<'_>,
        session: &Session,
    ) -> Result<Stand> {
        if record.finer(Tier::Town) {
            return Ok(Stand::Silent);
        }
        let named = record.towns.iter().any(|name| town.named(name));
        let holds = if town.ids.is_empty() {
            named || self.is_named(town, record)?
        } else {
            let address = &record.hit.record.address;
            let mailing = address
                .locality
                .as_deref()
                .and_then(|locality| normalized_for_match(Some(locality)))
                .is_some_and(|locality| {
                    town.named(&locality)
                        && !record
                            .chain
                            .town_names
                            .iter()
                            .map(|(_, name)| name)
                            .chain(&record.chain.district_names)
                            .any(|name| *name == locality)
                });
            record.is(town) || town.ids.iter().any(|area| record.in_chain(area, town)) || mailing
        };
        if holds {
            return Ok(Stand::Holds);
        }
        let partly = record.towns.iter().any(|name| town.within(name))
            || (town.postal
                && self
                    .judging
                    .postcodes
                    .postcode_agreement(record.hit, postcode)?
                    == Some(true))
            || self.near(town, record, session)?;
        if partly {
            return Ok(Stand::Partly);
        }
        if town.ids.is_empty() {
            let homes = self.home_areas(town, session)?;
            return Ok(
                if homes.is_empty() || (record.chain.shares(&homes) && !record.chain.polygon_towns)
                {
                    Stand::Silent
                } else {
                    Stand::Contradicts
                },
            );
        }
        Ok(if record.towns.is_empty() {
            Stand::Silent
        } else {
            Stand::Contradicts
        })
    }

    fn near(&self, town: &Stated, record: &Record<'_>, session: &Session) -> Result<bool> {
        if !town.ids.is_empty() && !town.has_points() {
            return Ok(false);
        }
        let settlements = self.judging.near_settlements(record.hit, session)?;
        Ok(settlements.iter().any(|settlement| {
            if town.ids.is_empty() {
                settlement.names.iter().any(|name| town.named(name))
            } else {
                town.ids
                    .iter()
                    .any(|area| area.point && area.id == settlement.id)
            }
        }))
    }

    fn is_named(&self, stated: &Stated, record: &Record<'_>) -> Result<bool> {
        if record.tier.is_none() {
            return Ok(false);
        }
        let hit = record.hit;
        Ok(names_of(self.pack(), hit.record_id, &hit.record.name)?
            .iter()
            .any(|name| stated.named(name)))
    }

    fn detail_stand(
        &self,
        detail: &Stated,
        town: Option<&Stated>,
        record: &Record<'_>,
    ) -> Result<Stand> {
        if record.finer(Tier::Town) || town.is_some_and(|town| record.is(town)) {
            return Ok(Stand::Silent);
        }
        let address = &record.hit.record.address;
        let own = [&address.locality, &address.place]
            .into_iter()
            .flatten()
            .chain(&address.areas)
            .filter_map(|name| normalized_for_match(Some(name)))
            .chain(record.chain.town_names.iter().map(|(_, name)| name.clone()))
            .chain(record.chain.district_names.iter().cloned())
            .collect::<Vec<_>>();
        if record.is(detail)
            || detail
                .ids
                .iter()
                .any(|area| record.chain.towns.contains(&area.id))
            || own.iter().any(|name| detail.named(name))
            || self.is_named(detail, record)?
        {
            return Ok(Stand::Holds);
        }
        if own.iter().any(|name| detail.within(name)) {
            return Ok(Stand::Partly);
        }
        let of_town = |id: RowIndex, name: &str| {
            town.is_some_and(|town| town.holds_id(id) || town.named(name))
        };
        let elsewhere = !address.areas.is_empty()
            || record
                .chain
                .finer
                .iter()
                .any(|(id, name)| !of_town(*id, name));
        Ok(if elsewhere && !detail.adopted {
            Stand::Contradicts
        } else {
            Stand::Silent
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Origin {
    piece: usize,
    run: usize,
}

#[cfg(test)]
mod tests {
    use std::sync::LazyLock;

    use super::*;
    use crate::pack::fixture::PackFixture;
    use crate::record::PlaceLayer::{self, District, Locality, Neighbourhood, Region, SubLocality};
    use crate::search::test_corpus::{
        address_record, chain, corpus, hit_ids, place, reading_plan, street_at, tagged,
        write_located,
    };
    use crate::test_support::TempDir;

    static PLACEMENT: LazyLock<TempDir> =
        LazyLock::new(|| corpus("search-placement", write_placement));

    fn placement_text() -> TextSearcher {
        TextSearcher::open(&*PLACEMENT)
            .expect("searcher")
            .without_structured()
    }

    struct Areas<'w> {
        writer: &'w mut PackFixture,
        names: HashMap<RowIndex, Vec<String>>,
    }

    impl Areas<'_> {
        fn area(
            &mut self,
            layer: PlaceLayer,
            name: &str,
            object_id: i64,
            object_type: ObjectType,
            at: [f64; 2],
            parents: &[(PlaceLayer, RowIndex)],
        ) -> RowIndex {
            let id = place(
                self.writer,
                layer,
                name,
                object_type,
                object_id,
                at,
                (!parents.is_empty()).then(|| chain(parents)).flatten(),
            );
            self.names.insert(id, vec![name.to_string()]);
            id
        }

        fn polygon(
            &mut self,
            layer: PlaceLayer,
            name: &str,
            object_id: i64,
            at: [f64; 2],
            parents: &[(PlaceLayer, RowIndex)],
        ) -> RowIndex {
            self.area(layer, name, object_id, ObjectType::Relation, at, parents)
        }

        fn point(
            &mut self,
            layer: PlaceLayer,
            name: &str,
            object_id: i64,
            at: [f64; 2],
            parents: &[(PlaceLayer, RowIndex)],
        ) -> RowIndex {
            self.area(layer, name, object_id, ObjectType::Node, at, parents)
        }
    }

    struct House<'a> {
        id: i64,
        number: &'a str,
        street: &'a str,
        locality: Option<&'a str>,
        postcode: Option<&'a str>,
        at: [f64; 2],
    }

    fn house(writer: &mut PackFixture, house: &House<'_>, parents: &[(PlaceLayer, RowIndex)]) {
        let record = address_record(
            &format!("osm:node:{}", house.id),
            house.number,
            house.street,
            house.locality,
            house.postcode,
        );
        write_located(writer, record, house.at, chain(parents));
    }

    fn street(
        writer: &mut PackFixture,
        id: i64,
        name: &str,
        at: [f64; 2],
        parents: &[(PlaceLayer, RowIndex)],
    ) {
        writer
            .add(
                &street_at(&format!("osm:way:{id}"), name, at).into(),
                chain(parents),
            )
            .expect("street");
    }

    fn at(id: i64, number: &'static str, street: &'static str, at: [f64; 2]) -> House<'static> {
        House {
            id,
            number,
            street,
            locality: None,
            postcode: None,
            at,
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "the corpus is one table of places and houses"
    )]
    fn write_placement(writer: &mut PackFixture) {
        let mut areas = Areas {
            writer,
            names: HashMap::new(),
        };
        let gelderland = areas.polygon(Region, "Gelderland", 19001, [5.9, 52.0], &[]);
        let brabant = areas.polygon(Region, "Noord-Brabant", 19003, [4.86, 51.64], &[]);
        let oosterhout_gld = areas.polygon(
            Locality,
            "Oosterhout",
            19002,
            [5.8, 51.88],
            &[(Region, gelderland)],
        );
        let oosterhout_nb = areas.polygon(
            Locality,
            "Oosterhout",
            19004,
            [4.86, 51.64],
            &[(Region, brabant)],
        );
        let indiana = areas.polygon(Region, "Indiana", 19020, [-86.1, 39.8], &[]);
        let ohio = areas.polygon(Region, "Ohio", 19022, [-83.0, 40.0], &[]);
        let carolina = areas.polygon(Region, "North Carolina", 19024, [-80.6, 36.5], &[]);
        areas.polygon(Region, "Arizona", 19026, [-111.9, 33.4], &[]);
        let columbus_in = areas.polygon(
            Locality,
            "Columbus",
            19021,
            [-85.92, 39.2],
            &[(Region, indiana)],
        );
        let columbus_oh = areas.polygon(
            Locality,
            "Columbus",
            19023,
            [-83.0, 39.96],
            &[(Region, ohio)],
        );
        let mount_airy = areas.polygon(
            Locality,
            "Mount Airy",
            19025,
            [-80.6, 36.5],
            &[(Region, carolina)],
        );
        let indianapolis = areas.polygon(
            Locality,
            "Indianapolis",
            19027,
            [-86.16, 39.77],
            &[(Region, indiana)],
        );
        let island = areas.polygon(Region, "Prince Edward Island", 19028, [-63.4, 46.4], &[]);
        let springfield = areas.polygon(
            Locality,
            "Springfield",
            19029,
            [-63.4, 46.4],
            &[(Region, island)],
        );
        let illinois = areas.polygon(Region, "Illinois", 19040, [-89.0, 40.0], &[]);
        areas.polygon(
            Locality,
            "Toledo",
            19041,
            [-88.24, 39.27],
            &[(Region, illinois)],
        );
        let hillsboro = areas.polygon(
            Locality,
            "Hillsboro",
            19042,
            [-89.49, 39.16],
            &[(Region, illinois)],
        );
        let merseyside = areas.polygon(Region, "Merseyside", 19052, [-3.0, 53.45], &[]);
        let sefton = areas.polygon(
            District,
            "Sefton",
            19051,
            [-3.0, 53.5],
            &[(Region, merseyside)],
        );
        let liverpool = areas.polygon(
            Locality,
            "Liverpool",
            19055,
            [-2.98, 53.41],
            &[(Region, merseyside)],
        );
        areas.point(
            Locality,
            "Bootle",
            19050,
            [-3.0, 53.46],
            &[(Region, merseyside), (District, sefton)],
        );
        let virginia = areas.polygon(Region, "Virginia", 19062, [-77.4, 37.5], &[]);
        let fairfax = areas.polygon(
            District,
            "Fairfax County",
            19061,
            [-77.3, 38.8],
            &[(Region, virginia)],
        );
        areas.polygon(
            Locality,
            "Alexandria",
            19060,
            [-77.05, 38.8],
            &[(Region, virginia)],
        );
        let auckland_region =
            areas.polygon(Region, "Auckland Region", 19070, [174.76, -36.85], &[]);
        let auckland = areas.polygon(
            Locality,
            "Auckland",
            19071,
            [174.76, -36.85],
            &[(Region, auckland_region)],
        );
        let mount_eden = areas.polygon(
            SubLocality,
            "Mount Eden",
            19074,
            [174.75, -36.88],
            &[(Region, auckland_region), (Locality, auckland)],
        );
        let berlin = areas.polygon(Region, "Berlin", 19090, [13.4, 52.52], &[]);
        let new_england = areas.polygon(Region, "New England", 19092, [-71.5, 42.5], &[]);
        let rhode_island = areas.polygon(Region, "Rhode Island", 19093, [-71.5, 41.7], &[]);
        let exeter = areas.polygon(
            Locality,
            "Exeter",
            19094,
            [-71.6, 41.58],
            &[(Region, rhode_island)],
        );
        let catalunya = areas.polygon(Region, "Catalunya", 19120, [2.17, 41.39], &[]);
        let barcelona = areas.polygon(
            Locality,
            "Barcelona",
            19121,
            [2.17, 41.39],
            &[(Region, catalunya)],
        );
        let artes = areas.polygon(
            Locality,
            "Artés",
            19123,
            [1.95, 41.8],
            &[(Region, catalunya)],
        );
        let toscana = areas.polygon(Region, "Toscana", 19300, [11.0, 43.5], &[]);
        areas.polygon(Region, "Lombardia", 19301, [9.5, 45.6], &[]);
        let camaiore = areas.polygon(
            Locality,
            "Camaiore",
            19302,
            [10.3, 43.94],
            &[(Region, toscana)],
        );
        let provence = areas.polygon(
            Region,
            "Provence-Alpes-Côte d'Azur",
            19400,
            [6.0, 43.9],
            &[],
        );
        areas.polygon(
            Locality,
            "Aubignan",
            19401,
            [5.03, 44.1],
            &[(Region, provence)],
        );
        let cornwall = areas.polygon(Region, "Cornwall", 19402, [-5.0, 50.4], &[]);
        areas.polygon(
            Locality,
            "St Just",
            19403,
            [-5.68, 50.12],
            &[(Region, cornwall)],
        );
        let dublin = areas.polygon(Region, "Dublin", 19404, [-6.26, 53.35], &[]);
        areas.point(
            Neighbourhood,
            "Churchtown",
            19405,
            [-6.25, 53.3],
            &[(Region, dublin)],
        );
        let cork = areas.polygon(Region, "Cork", 19406, [-8.47, 51.9], &[]);
        areas.point(
            PlaceLayer::Place,
            "Churchtown",
            19407,
            [-8.79, 52.27],
            &[(Region, cork)],
        );
        let lancashire = areas.polygon(Region, "Lancashire", 19408, [-2.6, 53.8], &[]);
        areas.point(
            Locality,
            "Ormskirk",
            19409,
            [-2.88, 53.57],
            &[(Region, lancashire)],
        );
        let cheshire = areas.polygon(Region, "Cheshire", 19410, [-2.5, 53.2], &[]);
        areas.polygon(
            Locality,
            "Ormskirk",
            19411,
            [-2.5, 53.2],
            &[(Region, cheshire)],
        );
        let kagoshima = areas.polygon(Region, "鹿児島県", 19800, [130.56, 31.6], &[]);
        areas.polygon(Region, "埼玉県", 19801, [139.65, 35.86], &[]);
        let izumi = areas.polygon(
            Locality,
            "出水市",
            19802,
            [130.35, 32.09],
            &[(Region, kagoshima)],
        );
        let Areas { writer, names } = areas;
        writer.set_context_names(names);
        writer.set_region_groups(HashMap::from([(rhode_island, vec![new_england])]));

        let homes: [(House<'_>, &[(PlaceLayer, RowIndex)]); 21] = [
            (
                at(19010, "3", "Dorpsstraat", [5.8, 51.88]),
                &[(Region, gelderland), (Locality, oosterhout_gld)],
            ),
            (
                at(19013, "3", "Dorpsstraat", [4.86, 51.64]),
                &[(Region, brabant), (Locality, oosterhout_nb)],
            ),
            (
                at(19030, "100", "Main Street", [-83.0, 39.96]),
                &[(Region, ohio), (Locality, columbus_oh)],
            ),
            (
                at(19031, "100", "North Main Street", [-80.6, 36.5]),
                &[(Region, carolina), (Locality, mount_airy)],
            ),
            (
                at(19032, "5", "Washington Street", [-85.92, 39.2]),
                &[(Region, indiana), (Locality, columbus_in)],
            ),
            (
                at(19034, "5", "Washington Street", [-83.0, 39.96]),
                &[(Region, ohio), (Locality, columbus_oh)],
            ),
            (
                at(19033, "2915", "North Chester Avenue", [-86.16, 39.77]),
                &[(Region, indiana), (Locality, indianapolis)],
            ),
            (
                at(19035, "10", "Main Street", [-63.4, 46.4]),
                &[(Region, island), (Locality, springfield)],
            ),
            (
                at(19053, "10", "Stanley Road", [-3.0, 53.478]),
                &[(Region, merseyside), (District, sefton)],
            ),
            (
                at(19054, "10", "Stanley Road", [-3.0, 53.73]),
                &[(Region, merseyside), (Locality, liverpool)],
            ),
            (
                House {
                    locality: Some("Alexandria"),
                    postcode: Some("22310"),
                    ..at(19063, "5", "Franconia Road", [-77.1, 38.78])
                },
                &[(Region, virginia), (District, fairfax)],
            ),
            (
                House {
                    postcode: Some("22310"),
                    ..at(19064, "7", "Beulah Street", [-77.12, 38.77])
                },
                &[(Region, virginia), (District, fairfax)],
            ),
            (
                at(19072, "10", "Eden Road", [174.76, -36.85]),
                &[(Region, auckland_region), (Locality, auckland)],
            ),
            (
                at(19073, "12", "Dominion Road", [174.75, -36.88]),
                &[
                    (Region, auckland_region),
                    (Locality, auckland),
                    (SubLocality, mount_eden),
                ],
            ),
            (
                at(19091, "1", "Pariser Platz", [13.38, 52.52]),
                &[(Region, berlin)],
            ),
            (
                at(19095, "10", "Main Street", [-71.6, 41.58]),
                &[(Region, rhode_island), (Locality, exeter)],
            ),
            (
                at(19122, "1", "Plaça de Catalunya", [2.17, 41.39]),
                &[(Region, catalunya), (Locality, barcelona)],
            ),
            (
                at(19124, "1", "Plaza Catalunya", [1.95, 41.8]),
                &[(Region, catalunya), (Locality, artes)],
            ),
            (
                at(19303, "2", "Via Tintoretto", [10.3, 43.94]),
                &[(Region, toscana), (Locality, camaiore)],
            ),
            (
                at(19412, "4", "Derby Street", [-2.88, 53.588]),
                &[(Region, lancashire)],
            ),
            (
                at(19803, "13-16", "昭和町", [130.35, 32.09]),
                &[(Region, kagoshima), (Locality, izumi)],
            ),
        ];
        for (home, parents) in &homes {
            house(writer, home, parents);
        }
        street(
            writer,
            19036,
            "Washington Street",
            [-85.92, 39.2],
            &[(Region, indiana), (Locality, columbus_in)],
        );
        street(
            writer,
            19043,
            "Courthouse Square",
            [-89.49, 39.16],
            &[(Region, illinois), (Locality, hillsboro)],
        );
        street(
            writer,
            19096,
            "Hope Street",
            [-71.6, 41.61],
            &[(Region, rhode_island)],
        );
    }

    fn ask(searcher: &TextSearcher, query: &str) -> Vec<TextSearchHit> {
        searcher
            .search(&TextSearchOptions::new(query, 5))
            .expect("search")
    }

    fn first(hits: &[TextSearchHit]) -> (&str, bool, Option<PartMatch>, Option<PartMatch>) {
        let hit = hits.first().expect("an answer");
        (
            hit.record.id.as_str(),
            hit.fallback,
            hit.matched.locality,
            hit.matched.region,
        )
    }

    #[test]
    fn a_house_in_the_stated_region_leaves_out_its_namesake() {
        let hits = ask(&placement_text(), "3 Dorpsstraat, Oosterhout, Gelderland");
        assert_eq!(first(&hits).0, "osm:node:19010");
        assert!(!hits[0].fallback);
        assert!(
            !hit_ids(&hits).contains(&"osm:node:19013"),
            "{:?}",
            hit_ids(&hits)
        );
    }

    #[test]
    fn a_namesake_house_outside_the_stated_state_is_marked() {
        let hits = ask(&placement_text(), "100 Main Street, Columbus, Indiana");
        let (id, fallback, _, region) = first(&hits);
        assert_eq!(
            (id, fallback, region),
            ("osm:node:19030", true, Some(PartMatch::Unmatched))
        );
        assert!(
            !hit_ids(&hits).contains(&"osm:node:19031"),
            "{:?}",
            hit_ids(&hits)
        );
    }

    #[test]
    fn a_point_town_holds_the_houses_near_it() {
        let hits = ask(&placement_text(), "10 Stanley Road, Bootle");
        let (id, fallback, locality, _) = first(&hits);
        assert_eq!(
            (id, fallback, locality),
            ("osm:node:19053", false, Some(PartMatch::Partial))
        );
        assert!(
            !hit_ids(&hits).contains(&"osm:node:19054"),
            "{:?}",
            hit_ids(&hits)
        );
    }

    #[test]
    fn a_postal_town_holds_the_houses_of_its_postcode() {
        let hits = ask(
            &placement_text(),
            "7 Beulah Street, Alexandria, Virginia 22310",
        );
        let (id, fallback, locality, _) = first(&hits);
        assert_eq!(
            (id, fallback, locality),
            ("osm:node:19064", false, Some(PartMatch::Partial))
        );
    }

    #[test]
    fn a_mailing_town_holds_an_address_outside_its_polygon() {
        let hits = ask(&placement_text(), "5 Franconia Road, Alexandria, Virginia");
        let (id, fallback, locality, _) = first(&hits);
        assert_eq!(
            (id, fallback, locality),
            ("osm:node:19063", false, Some(PartMatch::Matched))
        );
    }

    #[test]
    fn a_street_outside_town_limits_near_the_town_still_answers() {
        let hits = ask(&placement_text(), "Hope Street, Exeter");
        let (id, fallback, _, _) = first(&hits);
        assert_eq!((id, fallback), ("osm:way:19096", false));
    }

    #[test]
    fn a_lower_reading_that_drops_the_region_still_marks_the_house_elsewhere() {
        let searcher = placement_text();
        let readings = [
            "100/house_number main/street street/street columbus/locality indiana/region",
            "100/house_number main/street street/street columbus/locality indiana/street",
        ]
        .map(|text| Reading {
            plan: reading_plan(&searcher, text),
            pieces: tagged(text),
            text: text.to_string(),
            score: 0.0,
        });
        let judging = searcher.judging();
        let placer = judging.placer();
        let best = placer.resolve(&readings[0].plan, &[]).expect("resolve");
        let lower = placer
            .resolve(&readings[1].plan, &[])
            .expect("resolve")
            .with_best(&readings[1].plan, &best, &readings[0].plan);
        let stated = [best, lower];
        let query_words = QueryWords::new("100 main street columbus indiana");
        let search = Search {
            query_words: &query_words,
            filters: Filters::default(),
            focus: None,
            limit: 5,
        };
        let session = Session::new(SEARCH_BUDGET);
        let mut pool = Pool {
            candidates: Vec::new(),
        };
        searcher
            .gather(
                &readings,
                &stated,
                0..readings.len(),
                &search,
                &session,
                &mut |_, _, _, _| Ok(true),
                &mut pool,
            )
            .expect("gather");
        let outside = pool.take_outside();
        let mut hits = pool
            .chosen(&readings, 5)
            .map(|answer| answer.hits)
            .unwrap_or_default();
        placer
            .keep_outside(
                &mut hits,
                outside,
                &stated,
                Some(&readings[0].plan),
                5,
                &session,
            )
            .expect("keep outside");
        let found = hits
            .iter()
            .filter(|hit| hit.record.id == "osm:node:19030")
            .collect::<Vec<_>>();
        assert!(!found.is_empty());
        assert!(
            found
                .iter()
                .all(|hit| hit.fallback && hit.placement == Placement::Outside)
        );
    }

    #[test]
    fn a_town_known_only_by_name_holds_its_own_record() {
        let hits = ask(&placement_text(), "Churchtown, Cork");
        let (id, fallback, locality, _) = first(&hits);
        assert_eq!(
            (id, fallback, locality),
            ("osm:node:19407", false, Some(PartMatch::Matched))
        );
    }

    #[test]
    fn a_neighbourhood_named_with_its_town_is_a_preference() {
        let hits = ask(&placement_text(), "10 Eden Road, Mount Eden, Auckland");
        let (id, fallback, locality, _) = first(&hits);
        assert_eq!(
            (id, fallback, locality),
            ("osm:node:19072", false, Some(PartMatch::Partial))
        );
    }

    #[test]
    fn a_house_outside_the_stated_state_rates_zero() {
        let mut searcher = placement_text();
        searcher.confidence = Some(confidence::Model::new(
            [0.1; confidence::FEATURES],
            std::collections::BTreeMap::new(),
        ));
        let hits = ask(&searcher, "100 Main Street, Columbus, Indiana");
        let hit = hits.first().expect("an answer");
        assert_eq!(
            (hit.record.id.as_str(), hit.confidence),
            ("osm:node:19030", Some(0.0))
        );
    }
}
