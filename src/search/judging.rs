use super::*;

pub(super) struct Judging<'a> {
    pub(super) postcodes: postcodes::Postcodes<'a>,
    pub(super) named_places: RefCell<HashMap<String, bool>>,
}

impl<'a> Judging<'a> {
    pub(super) fn written_places(&self, context: &[ContextPart]) -> WrittenPlaces {
        let dictionaries = self.postcodes.queries.tagger.dictionaries();
        let covered = |country: &CountryCode| dictionaries.country_weight(*country) > 0.0;
        let mut places = WrittenPlaces::default();
        for part in context {
            let Some(key) = dictionary_key(&part.words.join(" ")) else {
                continue;
            };
            let country_of = |field| {
                dictionaries
                    .get(field, &key)
                    .and_then(|entry| entry.country)
                    .filter(covered)
            };
            match part.label {
                Label::Country => {
                    if let Some(country) = country_of(NameField::Country)
                        && !places.countries.contains(&country)
                    {
                        places.countries.push(country);
                    }
                }
                Label::Region => {
                    let country = country_of(NameField::Region).filter(|country| {
                        dictionaries
                            .get(NameField::Country, &key)
                            .and_then(|entry| entry.country)
                            .is_none_or(|named| named == *country)
                    });
                    places.regions.push(StatedRegion {
                        words: part.words.clone(),
                        country,
                        regions: dictionaries
                            .regions(&key)
                            .into_iter()
                            .map(RowIndex::from)
                            .collect(),
                    });
                }
                _ => {}
            }
        }
        places
    }

    pub(super) fn region_agreement(
        &self,
        hit: &TextSearchHit,
        places: &WrittenPlaces,
        session: &Session,
    ) -> Result<Option<bool>> {
        let (country, region) = self.place_agreement(hit, places, session)?;
        Ok(match (country, region) {
            (Some(false), _) | (_, Some(false)) => Some(false),
            (None, None) => None,
            _ => Some(true),
        })
    }

    pub(super) fn place_agreement(
        &self,
        hit: &TextSearchHit,
        places: &WrittenPlaces,
        session: &Session,
    ) -> Result<(Option<bool>, Option<bool>)> {
        let country = hit.features.country;
        let in_country = country
            .filter(|_| !places.countries.is_empty())
            .map(|country| places.countries.contains(&country));
        if in_country == Some(false) {
            return Ok((in_country, None));
        }
        let mut in_region = None;
        for region in &places.regions {
            if let (Some(stated), Some(country)) = (region.country, country)
                && stated != country
            {
                return Ok((in_country, Some(false)));
            }
            if region.regions.is_empty() {
                continue;
            }
            let chain = self.regions_of(hit.record_id, session)?;
            let stated_by_address = hit
                .record
                .address
                .region
                .as_deref()
                .and_then(search_key)
                .is_some_and(|stated| {
                    let words = stated.split_whitespace().collect::<HashSet<_>>();
                    region
                        .words
                        .iter()
                        .all(|word| words.contains(word.as_str()))
                });
            if stated_by_address || chain.iter().any(|id| region.regions.contains(id)) {
                in_region = Some(true);
            } else if !chain.is_empty() {
                return Ok((in_country, Some(false)));
            }
        }
        Ok((in_country, in_region))
    }

    pub(super) fn placer(&self) -> Placer<'_, 'a> {
        Placer { judging: self }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the arguments are separate parts of one query"
    )]
    pub(super) fn judged(
        &self,
        plan: &QueryPlan,
        attempt: Attempt,
        ranking: &Ranking,
        stated: &StatedPlaces,
        candidates: Vec<TextSearchHit>,
        session: &Session,
        limit: usize,
    ) -> Result<Judged> {
        let sought = plan
            .subject
            .iter()
            .map(|word| (&word.text, &word.corrected))
            .chain(
                plan.unplaced
                    .iter()
                    .map(|word| (&word.text, &word.corrected)),
            )
            .collect::<Vec<_>>();
        let descriptors = self.descriptors(plan.subject.iter().map(|word| word.text.as_str()));
        let placer = self.placer();
        let town_stated = plan
            .context
            .iter()
            .any(|part| part.label == Label::Locality)
            && stated
                .region
                .as_ref()
                .is_none_or(|region| region.label != Label::Locality || stated.town.is_some());
        let (mut hits, mut contradicted, mut outside) = (Vec::new(), Vec::new(), Vec::new());
        let mut settling = Vec::new();
        for mut hit in candidates {
            let verdict = placer.judge(stated, &hit, session)?;
            hit.placement = verdict.placement;
            if !self.postcodes.queries.places {
                hit.matched = self.matched(plan, ranking, stated, verdict, &hit);
            }
            let label = label_words(&hit.record);
            let forms = label
                .iter()
                .map(|label| lattice::other_forms(label))
                .collect::<Vec<_>>();
            let written = |text: &String, corrected: &Option<String>| {
                label.iter().zip(&forms).any(|(label, forms)| {
                    label == text || corrected.as_ref() == Some(label) || forms.contains(text)
                })
            };
            let edits = sought
                .iter()
                .filter_map(|(text, corrected)| {
                    if written(text, corrected) {
                        Some(0)
                    } else {
                        label
                            .iter()
                            .filter_map(|label| typo_distance(text, label))
                            .min()
                    }
                })
                .max()
                .unwrap_or(0);
            let features = &mut hit.features;
            features.pass = if plan.house_number.is_some() && !hit.signals.house_level {
                attempt.pass()
            } else {
                attempt.best_pass()
            };
            features.edits = edits;
            features.postcode = if ranking.postcode.forms.is_empty() {
                Agreement::Unstated
            } else {
                agreement(verdict.postcode.and_then(|stand| match stand {
                    Stand::Holds | Stand::Partly => Some(true),
                    Stand::Contradicts => Some(false),
                    Stand::Silent => None,
                }))
            };
            features.area = match verdict.town {
                Some(Stand::Holds | Stand::Partly) => Agreement::Agrees,
                Some(Stand::Contradicts) => Agreement::Contradicts,
                Some(Stand::Silent) => Agreement::Unknown,
                None if town_stated => Agreement::Unknown,
                None => Agreement::Unstated,
            };
            features.number = plan
                .house_number
                .as_ref()
                .map(|_| states_number(&hit.record, ranking));
            features.unit = plan
                .unit
                .as_ref()
                .map(|_| unit_rank(&hit.record, ranking) == 0);
            features.dropped_words = count(sought.iter().filter(|(text, corrected)| {
                !written(text, corrected)
                    && !label
                        .iter()
                        .any(|label| typo_distance(text, label).is_some())
            }));
            if verdict.placement.is_outside() {
                outside.push(hit);
            } else if verdict.postcode == Some(Stand::Contradicts)
                || self.street_contradicts(&descriptors, &hit)
            {
                contradicted.push(hit);
            } else {
                if settles(plan, stated, verdict, &hit) {
                    settling.push(hits.len());
                }
                hits.push(hit);
            }
        }
        hits.truncate(limit);
        contradicted.truncate(limit);
        outside.truncate(limit);
        Ok(Judged {
            hits,
            contradicted,
            outside,
            settling,
        })
    }

    fn matched(
        &self,
        plan: &QueryPlan,
        ranking: &Ranking,
        stated: &StatedPlaces,
        verdict: Verdict,
        hit: &TextSearchHit,
    ) -> QueryMatch {
        let states = |label: Label| plan.context.iter().any(|part| part.label == label);
        let part = |label: Label, stand: Option<Stand>| {
            let respelt = plan
                .context
                .iter()
                .any(|part| part.label == label && (part.respelt || part.split));
            match Stand::part(stand) {
                PartMatch::Matched if respelt => PartMatch::Partial,
                part => part,
            }
        };
        let locality = match (&stated.town, &stated.region) {
            (Some(_), _) => verdict.town,
            (None, Some(region)) if region.label == Label::Locality => verdict.region,
            (None, _) => None,
        };
        let locality = match part(Label::Locality, locality) {
            PartMatch::Matched
                if stated.detail.is_some() && verdict.detail != Some(Stand::Holds) =>
            {
                PartMatch::Partial
            }
            locality => locality,
        };
        let mut matched = QueryMatch {
            housenumber: plan
                .house_number
                .as_ref()
                .map(|number| number_match(&hit.record, number, ranking)),
            street: None,
            unit: plan
                .unit
                .as_ref()
                .and_then(|_| unit_match(&hit.record, ranking)),
            locality: states(Label::Locality).then_some(locality),
            region: (states(Label::Region)
                || stated
                    .region
                    .as_ref()
                    .is_some_and(|region| region.label == Label::Region && !region.adopted))
            .then(|| part(Label::Region, verdict.region)),
            postcode: (!ranking.postcode.forms.is_empty()).then(|| Stand::part(verdict.postcode)),
            country: (states(Label::Country) || stated.requested)
                .then(|| part(Label::Country, verdict.country)),
        };
        if let Some(subject) = plan.subject_part.0
            && let Some(slot) = part_of(&mut matched, subject)
            && let Some(how) = subject_match(
                subject,
                plan,
                &hit.record,
                self.postcodes.queries.tagger.dictionaries(),
            )
        {
            *slot = Some(slot.map_or(how, |held| held.max(how)));
        }
        matched
    }

    pub(super) fn descriptors<'w>(&self, words: impl Iterator<Item = &'w str>) -> Descriptors {
        let dictionaries = self.postcodes.queries.tagger.dictionaries();
        let mut descriptors = Descriptors::default();
        for word in words {
            let kind = if dictionaries.is_direction(word) {
                &mut descriptors.directions
            } else if dictionaries.is_street_type(word) {
                &mut descriptors.types
            } else if let Some((stem, glued)) = lattice::glued_parts(word)
                .filter(|(stem, _)| stem.chars().filter(|c| c.is_alphabetic()).count() >= 3)
            {
                descriptors.names.push(stem.to_string());
                descriptors.types.insert(glued.to_string());
                descriptors.types.extend(lattice::other_forms(glued));
                continue;
            } else {
                descriptors.names.push(word.to_string());
                continue;
            };
            kind.insert(word.to_string());
            kind.extend(lattice::other_forms(word));
        }
        descriptors
    }

    pub(super) fn street_contradicts(&self, stated: &Descriptors, hit: &TextSearchHit) -> bool {
        if stated.names.is_empty() || (stated.directions.is_empty() && stated.types.is_empty()) {
            return false;
        }
        let street = street_or_place(&hit.record);
        let Some(street) = street.and_then(street_search_text) else {
            return false;
        };
        let own = self.descriptors(street.split_whitespace());
        let named = stated.names.iter().all(|word| {
            own.names.contains(word)
                || lattice::other_forms(word)
                    .iter()
                    .any(|form| own.names.contains(form))
        });
        if !named {
            return false;
        }
        let differs = |stated: &HashSet<String>, own: &HashSet<String>| {
            !stated.is_empty() && !own.is_empty() && stated.is_disjoint(own)
        };
        differs(&stated.directions, &own.directions) || differs(&stated.types, &own.types)
    }

    pub(super) fn area_agreement(
        &self,
        hit: &TextSearchHit,
        stated: &[StatedArea],
        postcode: &QueryPostcode,
        session: &Session,
    ) -> Result<Option<bool>> {
        Ok(self
            .area_standing(hit, stated, postcode, session)?
            .map(Standing::agrees))
    }

    pub(super) fn area_standing(
        &self,
        hit: &TextSearchHit,
        stated: &[StatedArea],
        postcode: &QueryPostcode,
        session: &Session,
    ) -> Result<Option<Standing>> {
        if stated.is_empty() {
            return Ok(None);
        }
        let areas = self.areas_of(hit.record_id, session)?;
        let mut settlements = None;
        let mut standing = None;
        for area in stated {
            let mut names = if area.label == Label::Region {
                areas.regions.clone()
            } else {
                areas.localities.clone()
            };
            if area.label == Label::Locality && !area.names.whole {
                names.extend(areas.regions.iter().cloned());
            }
            if names.is_empty() {
                continue;
            }
            let names_one = |words: &Vec<String>, names: &[String]| {
                names.iter().any(|name| {
                    let name = name.split_whitespace().collect::<HashSet<_>>();
                    words.iter().all(|word| name.contains(word.as_str()))
                })
            };
            let agrees_with = |names: &[String]| {
                if area.names.any {
                    area.names.names.iter().any(|words| names_one(words, names))
                } else {
                    area.names.names.iter().all(|words| names_one(words, names))
                }
            };
            let whole = area.names.names.iter().any(|words| {
                let words = words.iter().map(String::as_str).collect::<HashSet<_>>();
                names
                    .iter()
                    .any(|name| name.split_whitespace().collect::<HashSet<_>>() == words)
            });
            let named = agrees_with(&names);
            let mut agrees = named;
            if !agrees && area.label == Label::Locality {
                agrees =
                    area.postal && self.postcodes.postcode_agreement(hit, postcode)? == Some(true);
                if !agrees {
                    if settlements.is_none() {
                        settlements = Some(
                            self.near_settlements(hit, session)?
                                .iter()
                                .flat_map(|settlement| settlement.names.iter().cloned())
                                .collect::<Vec<_>>(),
                        );
                    }
                    agrees = settlements.as_deref().is_some_and(agrees_with);
                }
            }
            if !agrees {
                return Ok(Some(Standing::Contradicts));
            }
            standing = Some(match (named && whole, standing) {
                (true, None | Some(Standing::Own)) => Standing::Own,
                _ => Standing::Taken,
            });
        }
        Ok(standing)
    }

    pub(super) fn near_settlements(
        &self,
        hit: &TextSearchHit,
        session: &Session,
    ) -> Result<Rc<[Settlement]>> {
        let Some(point) = hit.record.point else {
            return Ok(Rc::default());
        };
        memo(&session.settlements, hit.record_id, || {
            self.read_near_settlements(point, session)
        })
    }

    pub(super) fn read_near_settlements(
        &self,
        point: Point,
        session: &Session,
    ) -> Result<Rc<[Settlement]>> {
        let records = self.postcodes.queries.pack.records();
        let near = self.postcodes.spatial.nearest_context_points(
            point.lon,
            point.lat,
            NEAR_SETTLEMENT_RADIUS_M,
            NEAR_SETTLEMENTS,
            |layer, record_id| {
                Ok(matches!(layer, Layer::Locality | Layer::Neighbourhood)
                    && records.header(record_id)?.object()?.0 == ObjectType::Node)
            },
        )?;
        let mut settlements = Vec::new();
        for candidate in near {
            let names = records
                .names(candidate.record_id)?
                .iter()
                .filter_map(|name| normalized_for_match(Some(name)))
                .collect::<Vec<_>>();
            let bounded = self
                .areas_of(candidate.record_id, session)?
                .localities
                .iter()
                .any(|area| names.contains(area));
            if !bounded {
                settlements.push(Settlement {
                    id: candidate.record_id,
                    names,
                });
            }
        }
        Ok(Rc::from(settlements))
    }

    pub(super) fn areas_of(
        &self,
        record_id: RowIndex,
        session: &Session,
    ) -> Result<Rc<RecordAreas>> {
        memo(&session.areas, record_id, || {
            Ok(Rc::new(self.read_areas(record_id)?))
        })
    }

    pub(super) fn parts(&self, hit: &TextSearchHit, session: &Session) -> Result<Parts> {
        let words = |text: Option<&str>| -> HashSet<String> {
            text.and_then(search_key)
                .iter()
                .flat_map(|key| key.split_whitespace())
                .map(str::to_string)
                .collect()
        };
        let record = &hit.record;
        let address = &record.address;
        let areas = self.areas_of(hit.record_id, session)?;
        let area_words = |names: &[String]| -> HashSet<String> {
            names
                .iter()
                .flat_map(|name| name.split_whitespace().map(str::to_string))
                .collect()
        };
        let mut parts = Parts {
            house_number: words(address.housenumber.as_deref()),
            unit: words(address.unit.as_deref()),
            street: words(address.street.as_deref().or(address.place.as_deref())),
            locality: area_words(&areas.localities),
            region: area_words(&areas.regions),
            regions: self.regions_of(hit.record_id, session)?,
            postcode: words(address.postcode.as_deref()),
        };
        let own = words(Some(&record.name));
        match Layer::parse(&record.layer) {
            Some(Layer::Street | Layer::Poi) => parts.street.extend(own),
            Some(Layer::Region) => parts.region.extend(own),
            Some(Layer::Postcode) => parts.postcode.extend(own),
            Some(Layer::Locality | Layer::Neighbourhood | Layer::District | Layer::Place) => {
                parts.locality.extend(own);
            }
            _ => {}
        }
        Ok(parts)
    }

    pub(super) fn regions_of(
        &self,
        record_id: RowIndex,
        session: &Session,
    ) -> Result<Rc<[RowIndex]>> {
        memo(&session.regions, record_id, || {
            Ok(Rc::from(
                self.postcodes
                    .queries
                    .pack
                    .boundary_context(record_id)?
                    .map(|context| {
                        context
                            .admin_context
                            .entries()
                            .iter()
                            .filter(|entry| {
                                entry.tiers.iter().any(|tier| {
                                    matches!(tier, PlaceLayer::Region | PlaceLayer::SubRegion)
                                })
                            })
                            .map(|entry| entry.record_id)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default(),
            ))
        })
    }

    pub(super) fn read_areas(&self, record_id: RowIndex) -> Result<RecordAreas> {
        let record = self.postcodes.queries.pack.records().record(record_id)?;
        self.record_areas(record_id, &record)
    }

    pub(super) fn record_areas(&self, record_id: RowIndex, record: &Record) -> Result<RecordAreas> {
        let mut areas = RecordAreas::default();
        match record {
            Record::Address(AddressRecord { address, .. })
            | Record::Poi(PoiRecord {
                address: Some(address),
                ..
            }) => {
                areas.add_region(address.region.as_deref());
                for name in [&address.locality, &address.place]
                    .into_iter()
                    .flatten()
                    .chain(&address.areas)
                {
                    areas.add_locality(name);
                }
            }
            Record::Interpolation(record) => {
                areas.add_region(record.address.region.as_deref());
                for name in [&record.address.locality, &record.address.place]
                    .into_iter()
                    .flatten()
                {
                    areas.add_locality(name);
                }
            }
            _ => {}
        }
        let Some(context) = self.postcodes.queries.pack.boundary_context(record_id)? else {
            return Ok(areas);
        };
        let mut districts = Vec::new();
        for entry in context.admin_context.entries() {
            let region = entry
                .tiers
                .iter()
                .any(|tier| matches!(tier, PlaceLayer::Region | PlaceLayer::SubRegion));
            let town = entry
                .tiers
                .iter()
                .any(|tier| tier > PlaceLayer::SubDistrict);
            let district = entry
                .tiers
                .iter()
                .any(|tier| matches!(tier, PlaceLayer::District | PlaceLayer::SubDistrict));
            if !(region || town || district) {
                continue;
            }
            areas.chain.push(entry.record_id);
            let Some(record) = self
                .postcodes
                .queries
                .pack
                .context_record(entry.record_id)?
            else {
                continue;
            };
            for name in [&record.label, &record.name] {
                if region {
                    areas.add_region(Some(name));
                }
                if town {
                    areas.add_locality(name);
                } else if district {
                    districts.push(name.clone());
                }
            }
        }
        if areas.localities.is_empty() {
            for name in &districts {
                areas.add_locality(name);
            }
        }
        Ok(areas)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Standing {
    Own,
    Taken,
    Contradicts,
}

impl Standing {
    pub(super) fn agrees(self) -> bool {
        self != Self::Contradicts
    }

    pub(super) fn part(standing: Option<Self>) -> PartMatch {
        match standing {
            Some(Self::Own) => PartMatch::Matched,
            Some(Self::Taken) => PartMatch::Partial,
            Some(Self::Contradicts) | None => PartMatch::Unmatched,
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct RecordAreas {
    pub(super) regions: Vec<String>,
    pub(super) localities: Vec<String>,
    pub(super) chain: Vec<RowIndex>,
}

impl RecordAreas {
    pub(super) fn add_region(&mut self, name: Option<&str>) {
        if let Some(name) = normalized_for_match(name) {
            self.regions.push(name);
        }
    }

    pub(super) fn add_locality(&mut self, name: &str) {
        if let Some(name) = normalized_for_match(Some(name)) {
            self.localities.push(name);
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct Parts {
    pub(super) house_number: HashSet<String>,
    pub(super) unit: HashSet<String>,
    pub(super) street: HashSet<String>,
    pub(super) locality: HashSet<String>,
    pub(super) region: HashSet<String>,
    pub(super) regions: Rc<[RowIndex]>,
    pub(super) postcode: HashSet<String>,
}

impl Parts {
    pub(super) fn labels(&self, word: &str, regions: impl Fn(&str) -> Vec<RowIndex>) -> LabelSet {
        let names = |part: &HashSet<String>| {
            part.is_empty()
                || part.contains(word)
                || lattice::other_forms(word)
                    .iter()
                    .any(|form| part.contains(form))
                || part.iter().any(|name| typo_distance(word, name).is_some())
        };
        let mut labels = LabelSet::default().with(Label::Other).with(Label::Country);
        for (label, part) in [
            (Label::HouseNumber, &self.house_number),
            (Label::Unit, &self.unit),
            (Label::Street, &self.street),
            (Label::Locality, &self.locality),
            (Label::Postcode, &self.postcode),
        ] {
            if names(part) {
                labels = labels.with(label);
            }
        }
        if names(&self.region)
            || regions(word)
                .iter()
                .any(|region| self.regions.contains(region))
        {
            labels = labels.with(Label::Region);
        }
        labels
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct StatedArea {
    pub(super) label: Label,
    pub(super) names: StatedNames,
    pub(super) postal: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct StatedNames {
    pub(super) names: Vec<Vec<String>>,
    pub(super) any: bool,
    pub(super) whole: bool,
}

impl StatedNames {
    pub(super) fn whole(words: Vec<String>) -> Self {
        Self {
            names: vec![words],
            any: false,
            whole: true,
        }
    }

    pub(super) fn known_words(part: &ContextPart, known: &HashSet<String>) -> Option<Self> {
        let words = part
            .words
            .iter()
            .filter(|word| known.contains(*word))
            .cloned()
            .collect::<Vec<_>>();
        (!words.is_empty()).then(|| Self::whole(words))
    }
}

#[derive(Debug, Default)]
pub(super) struct WrittenPlaces {
    pub(super) countries: Vec<CountryCode>,
    pub(super) regions: Vec<StatedRegion>,
}

#[derive(Debug)]
pub(super) struct StatedRegion {
    pub(super) words: Vec<String>,
    pub(super) country: Option<CountryCode>,
    pub(super) regions: Vec<RowIndex>,
}

#[derive(Debug, Default)]
pub(super) struct Descriptors {
    pub(super) directions: HashSet<String>,
    pub(super) types: HashSet<String>,
    pub(super) names: Vec<String>,
}

pub(super) struct Judged {
    pub(super) hits: Vec<TextSearchHit>,
    pub(super) contradicted: Vec<TextSearchHit>,
    pub(super) outside: Vec<TextSearchHit>,
    pub(super) settling: Vec<usize>,
}

fn settles(plan: &QueryPlan, stated: &StatedPlaces, verdict: Verdict, hit: &TextSearchHit) -> bool {
    let holds = |stand: Option<Stand>| stand.is_none_or(|stand| stand == Stand::Holds);
    plan.house_number.is_some()
        && plan.optional.is_empty()
        && hit.placement == Placement::Held
        && hit.record.layer == Layer::Address.as_str()
        && [
            verdict.country,
            verdict.region,
            verdict.district,
            verdict.town,
            verdict.detail,
        ]
        .into_iter()
        .all(holds)
        && verdict.postcode != Some(Stand::Contradicts)
        && stated.resolves_every_piece(plan)
        && hit.matched.housenumber == Some(PartMatch::Matched)
        && hit.matched.street == Some(PartMatch::Matched)
        && hit.features.edits == 0
        && hit.features.dropped_words == 0
        && match plan.unit {
            Some(_) => hit.features.unit == Some(true),
            None => hit.record.address.unit.is_none(),
        }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::test_corpus::*;
    use crate::test_support::TempDir;
    use std::sync::LazyLock;

    #[test]
    fn an_unjudged_country_only_rejects_a_verified_conflict() {
        let expected = CountryCode::parse("LU").expect("country code");
        let other = CountryCode::parse("BE").expect("country code");
        let unmatched = Some(PartMatch::Unmatched);

        assert!(!contradicts_country(unmatched, &[expected], Some(expected)));
        assert!(!contradicts_country(unmatched, &[expected], None));
        assert!(!contradicts_country(unmatched, &[], Some(other)));
        assert!(contradicts_country(unmatched, &[expected], Some(other)));
    }

    static STATED: LazyLock<TempDir> = LazyLock::new(|| {
        corpus("search-stated", |writer| {
            let kochi = boundary(writer, PlaceLayer::Region, "高知県", 1, [133.3, 33.6], None);
            let sakawa = boundary(
                writer,
                PlaceLayer::Locality,
                "佐川町",
                2,
                [133.29, 33.5],
                chain(&[(PlaceLayer::Region, kochi)]),
            );
            let ibaraki = boundary(writer, PlaceLayer::Region, "茨城県", 3, [140.3, 36.3], None);
            let chikusei = boundary(
                writer,
                PlaceLayer::Locality,
                "筑西市",
                4,
                [139.98, 36.3],
                chain(&[(PlaceLayer::Region, ibaraki)]),
            );
            place(
                writer,
                PlaceLayer::Locality,
                "町",
                ObjectType::Node,
                5,
                [136.0, 35.0],
                None,
            );
            writer.set_context_names(
                [
                    (kochi, vec!["高知県".to_string()]),
                    (sakawa, vec!["佐川町".to_string()]),
                    (ibaraki, vec!["茨城県".to_string()]),
                    (chikusei, vec!["筑西市".to_string()]),
                ]
                .into_iter()
                .collect(),
            );
            let elsewhere = address_record("osm:node:10", "1", "乙", Some("筑西市"), None);
            write_located(
                writer,
                elsewhere,
                [139.98, 36.31],
                chain(&[
                    (PlaceLayer::Region, ibaraki),
                    (PlaceLayer::Locality, chikusei),
                ]),
            );
        })
    });

    #[test]
    fn an_answer_stays_inside_the_stated_town() {
        let searcher = TextSearcher::open(&*STATED).expect("searcher");
        let first = |query: &str| {
            searcher
                .search(&TextSearchOptions::new(query, 1))
                .expect("search")
                .first()
                .map(|hit| hit.record.name.clone())
        };
        assert_eq!(first("高知県佐川町乙2166").as_deref(), Some("佐川町"));
        assert_eq!(first("高知県佐川町乙").as_deref(), Some("佐川町"));
        assert_eq!(first("高知県佐川町").as_deref(), Some("佐川町"));
        assert_eq!(first("茨城県筑西市乙1").as_deref(), Some("1 乙"));
    }

    #[test]
    fn named_localities_are_required_before_they_only_rank() {
        let searcher = TextSearcher::open(&*AREAS).expect("searcher");

        assert_eq!(
            top_ids(&searcher, "182 Baldwin St, Toronto, M5T 1L8"),
            vec!["osm:way:3020:interp:100-200"]
        );
        assert_eq!(
            top_ids(&searcher, "182 Baldwin St, M5T 1L8")[0],
            "osm:node:3001"
        );
        assert_eq!(
            top_ids(&searcher, "182 Baldwin St, Atlantis")[0],
            "osm:node:3001"
        );
        assert_eq!(
            top_ids(&searcher, "2228 Kingston Rd, Toronto"),
            vec!["osm:way:3040"]
        );
        assert_eq!(
            top_ids(&searcher, "2228 Gibraltar Rd, Kingston"),
            vec!["osm:node:3003"]
        );
        assert_eq!(
            top_ids(&searcher, "99 Queen St, Toronto"),
            vec!["osm:way:3050"]
        );
        assert_eq!(
            geocode(&searcher, "99 Queen Street", Some("Toronto"), None).as_deref(),
            Some("osm:way:3050")
        );
        assert_eq!(
            top_ids(&searcher, "5 Geneva St, St. Catharines"),
            vec!["osm:node:3006"]
        );
    }

    #[test]
    fn geocode_accepts_a_community_the_record_states_inside_a_larger_municipality() {
        let searcher = TextSearcher::open(&*AREAS).expect("searcher");

        for locality in ["Seaforth", "Huron East"] {
            assert_eq!(
                geocode(&searcher, "18 Main Street South", Some(locality), None).as_deref(),
                Some("osm:node:4002"),
                "{locality}"
            );
        }
        assert_eq!(
            geocode(&searcher, "18 Main Street South", Some("Goderich"), None),
            None
        );
    }

    #[test]
    fn a_word_of_a_town_name_is_a_partial_match_and_the_whole_name_its_own() {
        let searcher = TextSearcher::open(&*AREAS).expect("searcher");
        let locality = |query: &str| {
            searcher
                .search(&TextSearchOptions::new(query, 1))
                .expect("search")
                .first()
                .and_then(|hit| hit.matched.locality)
        };
        assert_eq!(
            locality("60 Crompton Avenue, West Warwick"),
            Some(PartMatch::Matched)
        );
        assert_eq!(
            locality("60 Crompton Avenue, Warwick"),
            Some(PartMatch::Partial)
        );
    }

    #[test]
    fn a_county_names_the_town_only_of_a_record_no_town_holds() {
        let searcher = TextSearcher::open(&*AREAS).expect("searcher");

        assert_eq!(
            geocode(&searcher, "1 Social Street", Some("Woonsocket"), None).as_deref(),
            Some("osm:node:6003")
        );
        assert_eq!(
            geocode(&searcher, "1 Social Street", Some("Providence"), None).as_deref(),
            Some("osm:relation:6001"),
            "Woonsocket is in Providence County, not in Providence"
        );
        assert_eq!(
            geocode(&searcher, "7 Farm Lane", Some("Providence"), None).as_deref(),
            Some("osm:node:6004")
        );
    }

    #[test]
    fn geocode_accepts_any_area_the_record_lies_in() {
        let searcher = TextSearcher::open(&*AREAS).expect("searcher");

        for locality in ["Te Rapa", "Hamilton"] {
            assert_eq!(
                geocode(&searcher, "123 Crummer Road", Some(locality), None).as_deref(),
                Some("osm:node:7003"),
                "{locality}"
            );
        }
        assert_eq!(
            geocode(&searcher, "38 Archer Street", Some("Dickson"), None).as_deref(),
            Some("osm:node:7004")
        );
        assert_eq!(
            geocode(&searcher, "123 Crummer Road", Some("Frankton"), None),
            None
        );
    }

    #[test]
    fn a_stated_country_or_region_the_pack_knows_removes_a_record_elsewhere() {
        let searcher = TextSearcher::open(&*AREAS).expect("searcher");
        let street = "134/house_number north/street 5th/street street/street highlands/locality";

        let geocode_in = |address: &str, region: &str| {
            searcher
                .geocode_address(&AddressGeocodeOptions {
                    locality: Some("Highlands".to_string()),
                    region: Some(region.to_string()),
                    ..address_options(address, 5)
                })
                .expect("geocode")
                .map(|found| found.hit.record.id)
        };
        assert_eq!(
            geocode_in("134 North 5th Street", "NC").as_deref(),
            Some("osm:node:8010")
        );
        assert_eq!(
            geocode_in("134 North 5th Street", "North Carolina").as_deref(),
            Some("osm:node:8010")
        );
        assert_eq!(
            geocode_in("Main Street", "TX").as_deref(),
            Some("osm:way:8020")
        );
        assert_eq!(
            geocode_in("Main Street", "Texas").as_deref(),
            Some("osm:way:8020")
        );

        assert_eq!(
            answer(&searcher, &format!("{street} nc/region")),
            ["osm:node:8010"]
        );
        let mut american = answer(
            &searcher,
            &format!("{street} united/country states/country"),
        );
        american.sort();
        assert_eq!(american, ["osm:node:8010", "osm:node:8011"]);
        assert_eq!(
            answer(&searcher, &format!("{street} ca/country")),
            ["osm:node:8012"]
        );
        assert_eq!(
            answer(&searcher, &format!("{street} atlantis/country")).len(),
            3
        );
        assert_eq!(answer(&searcher, &format!("{street} zz/region")).len(), 3);

        let matched = |context: &str| {
            let plan = reading_plan(&searcher, &format!("{street} {context}"));
            let hit = answer_plan(&searcher, &plan).into_iter().next();
            let matched = hit.expect("a hit").matched;
            (matched.region, matched.country)
        };
        let (agrees, unknown) = (PartMatch::Matched, PartMatch::Unmatched);
        assert_eq!(matched("nc/region"), (Some(agrees), None));
        assert_eq!(
            matched("united/country states/country"),
            (None, Some(agrees))
        );
        assert_eq!(matched("ca/country"), (None, Some(agrees)));
        assert_eq!(
            matched("nc/region us/country"),
            (Some(agrees), Some(agrees))
        );
        assert_eq!(matched("atlantis/country"), (None, Some(unknown)));
        assert_eq!(matched("zz/region"), (Some(unknown), None));

        let context = [
            ContextPart::of(Label::Locality, Some("Highlands")).expect("part"),
            ContextPart::of(Label::Region, Some("NC")).expect("part"),
        ];
        let fallback = searcher
            .fallback("999 Nowhere Lane", &context, &Filters::default(), None, 5)
            .expect("fallback");
        assert_eq!(hit_ids(&fallback), ["osm:relation:8006"]);
        assert!(fallback.iter().all(|hit| hit.fallback));
        assert_eq!(
            fallback[0].matched,
            QueryMatch {
                housenumber: Some(unknown),
                street: Some(unknown),
                locality: Some(agrees),
                region: Some(agrees),
                ..QueryMatch::default()
            }
        );
        let nowhere = [ContextPart::of(Label::Locality, Some("Atlantis")).expect("part")];
        assert!(
            searcher
                .fallback("999 Nowhere Lane", &nowhere, &Filters::default(), None, 5)
                .expect("fallback")
                .is_empty(),
            "a town the Pack does not know is no answer"
        );
    }

    #[test]
    fn a_street_whose_direction_or_type_contradicts_the_query_ranks_after() {
        let searcher = TextSearcher::open(&*NUMBERS).expect("searcher");

        let north = answer(
            &searcher,
            "5525/house_number north/street us/street highway/street 281/street",
        );
        assert_eq!(north[0], "osm:way:1520", "{north:?}");
        assert!(
            north.contains(&"osm:node:1510".to_string()),
            "ranked after, never out"
        );
        assert_eq!(
            answer(
                &searcher,
                "5525/house_number south/street us/street highway/street 281/street"
            )[0],
            "osm:node:1510"
        );
        assert_eq!(
            answer(
                &searcher,
                "3935/house_number 16th/street st/street n/street"
            )[0],
            "osm:way:1522"
        );
    }

    #[test]
    fn a_street_whose_glued_type_contradicts_the_query_ranks_after() {
        let searcher = TextSearcher::open(&*NUMBERS).expect("searcher");
        for (street, id) in [
            ("Wilderinksplein", "osm:node:1602"),
            ("Wilderinksstraat", "osm:node:1601"),
        ] {
            let found = top_ids_limited(&searcher, &format!("{street} 2, Hengelo"), 1);
            assert_eq!(found, [id], "{street}");
            let tagged = answer(
                &searcher,
                &format!(
                    "2/house_number {}/street hengelo/locality",
                    street.to_lowercase()
                ),
            );
            assert_eq!(tagged[0], id, "{street}: {tagged:?}");
        }
    }

    #[test]
    fn a_known_town_the_record_is_not_in_rejects_it_under_any_reading() {
        let searcher = TextSearcher::open(&*AREAS).expect("searcher");

        for reading in [
            "ponsonby/street road/street christchurch/locality",
            "lambton/street quay/street auckland/locality",
            "lambton/street quay/street auckland/region",
            "ponsonby/street road/street canterbury/region",
        ] {
            assert!(answer(&searcher, reading).is_empty(), "{reading}");
        }
        assert_eq!(
            answer(&searcher, "ponsonby/street road/street auckland/locality"),
            ["osm:way:11020"]
        );
        assert_eq!(
            answer(&searcher, "lambton/street quay/street wellington/region"),
            ["osm:way:11021"]
        );
        let fallback = searcher
            .fallback(
                "Ponsonby Road",
                &[ContextPart::of(Label::Locality, Some("Christchurch")).expect("part")],
                &Filters::default(),
                None,
                5,
            )
            .expect("fallback");
        assert_eq!(hit_ids(&fallback), ["osm:relation:11006"]);
        assert!(fallback[0].fallback);
    }

    #[test]
    fn each_part_a_query_states_says_how_it_matched_the_answer() {
        use PartMatch::{Matched, Partial, Unmatched};

        let searcher = TextSearcher::open(&*AREAS).expect("searcher");
        let read = |reading: &str| {
            let hit = answer_plan(&searcher, &reading_plan(&searcher, reading))
                .into_iter()
                .next()
                .expect("a hit");
            (hit.record.id, hit.matched)
        };
        let searched = |query: &str| {
            let hit = searcher
                .search(&TextSearchOptions::new(query, 5))
                .expect("search")
                .into_iter()
                .next()
                .expect("a hit");
            (hit.record.id, hit.fallback, hit.matched)
        };
        let stated = |parts: &[(Label, PartMatch)]| {
            let mut matched = QueryMatch::default();
            for (label, part) in parts {
                *part_of(&mut matched, *label).expect("an address part") = Some(*part);
            }
            matched
        };
        let (number, street, unit) = (Label::HouseNumber, Label::Street, Label::Unit);
        let (locality, postcode) = (Label::Locality, Label::Postcode);
        let house = [(number, Matched), (street, Matched)];
        let with = |more: &[(Label, PartMatch)]| stated(&[&house[..], more].concat());

        for (reading, id, expected) in [
            (
                "10/house_number bayview/street avenue/street franconia/locality 22310/postcode",
                "osm:node:12010",
                with(&[(locality, Matched), (postcode, Matched)]),
            ),
            (
                "10/house_number bayview/street ave/street",
                "osm:node:12010",
                with(&[]),
            ),
            (
                "10/house_number bayview/street avenue/street 99999/postcode",
                "osm:node:12010",
                with(&[(postcode, Unmatched)]),
            ),
            (
                "10/house_number bayview/street avenue/street 223/postcode",
                "osm:node:12010",
                with(&[(postcode, Partial)]),
            ),
            (
                "1/house_number maple/street street/street alexandria/locality 22310/postcode",
                "osm:node:12013",
                with(&[(locality, Matched), (postcode, Matched)]),
            ),
            (
                "applemint/street lane/street alexandria/locality 22310/postcode",
                "osm:way:12002",
                stated(&[(street, Matched), (locality, Partial), (postcode, Partial)]),
            ),
            (
                "4/unit 30/house_number bayview/street avenue/street",
                "osm:node:12012",
                with(&[(unit, Matched)]),
            ),
            (
                "9/unit 30/house_number bayview/street avenue/street",
                "osm:node:12012",
                with(&[(unit, Unmatched)]),
            ),
            (
                "franconia/locality",
                "osm:relation:12001",
                stated(&[(locality, Matched)]),
            ),
            (
                "22310/postcode",
                "derived:osm:postcode:22310",
                stated(&[(postcode, Matched)]),
            ),
        ] {
            assert_eq!(read(reading), (id.to_string(), expected), "{reading}");
        }

        let estimate = "derived:estimate:14:osm:node:12010:osm:node:12011";
        let missed = [(number, Unmatched), (street, Unmatched)];
        for (query, id, fallback, expected) in [
            (
                "10 Bayview Avenue, Franconia 22310",
                "osm:node:12010",
                false,
                with(&[(locality, Matched), (postcode, Matched)]),
            ),
            (
                "10 Bayvew Avenue",
                "osm:node:12010",
                false,
                stated(&[(number, Matched), (street, Partial)]),
            ),
            (
                "14 Bayview Avenue",
                estimate,
                false,
                stated(&[(number, Partial), (street, Matched)]),
            ),
            (
                "40 Bayview Avenue",
                "osm:way:12001",
                false,
                stated(&[(number, Unmatched), (street, Matched)]),
            ),
            (
                "10a Bayview Avenue",
                "osm:node:12010",
                false,
                stated(&[(number, Partial), (street, Matched)]),
            ),
            (
                "10 Bayview Avenue, Springfield",
                "osm:node:12010",
                false,
                with(&[(locality, Unmatched)]),
            ),
            (
                "5 Nowhere Road, Franconia",
                "osm:relation:12001",
                true,
                stated(&[&missed[..], &[(locality, Matched)]].concat()),
            ),
            (
                "5 Nowhere Road, 22310",
                "derived:osm:postcode:22310",
                true,
                stated(&[&missed[..], &[(postcode, Matched)]].concat()),
            ),
            (
                "Franconia",
                "osm:relation:12001",
                false,
                stated(&[(locality, Matched)]),
            ),
        ] {
            assert_eq!(
                searched(query),
                (id.to_string(), fallback, expected),
                "{query}"
            );
        }

        let towns = answer_plan(&searcher, &reading_plan(&searcher, "franconia/locality"))
            .into_iter()
            .map(|hit| (hit.record.id, hit.matched.locality))
            .collect::<Vec<_>>();
        assert!(
            towns.contains(&("osm:relation:12001".to_string(), Some(Matched))),
            "{towns:?}"
        );
        assert!(
            towns.contains(&("osm:relation:12002".to_string(), Some(Partial))),
            "{towns:?}"
        );
        let split = searcher
            .search(&TextSearchOptions::new("West, Franconia", 5))
            .expect("search")
            .into_iter()
            .map(|hit| (hit.record.id, hit.matched.locality))
            .collect::<Vec<_>>();
        assert!(
            !split.contains(&("osm:relation:12002".to_string(), Some(Matched))),
            "{split:?}"
        );

        let fields = searcher
            .geocode_address(&AddressGeocodeOptions {
                locality: Some("Franconia".to_string()),
                postcode: Some("22310".to_string()),
                ..address_options("10 Bayview Avenue", 1)
            })
            .expect("geocode")
            .expect("a hit")
            .hit;
        assert_eq!(
            (fields.record.id.as_str(), fields.matched),
            (
                "osm:node:12010",
                with(&[(locality, Matched), (postcode, Matched)])
            )
        );
    }
}
