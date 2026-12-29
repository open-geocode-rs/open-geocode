use super::*;
use crate::pack::places;

pub(super) fn code_role(pack: &pack::Reader, entry: &places::Entry, token: &str) -> Option<Label> {
    let row = entry.row?;
    let (label, code) = match entry.tier? {
        PlaceLayer::Country => (Label::Country, entry.country.as_ref()?.as_str()),
        PlaceLayer::Region | PlaceLayer::SubRegion => (
            Label::Region,
            pack.subdivision_code(row)?.split_once('-')?.1,
        ),
        _ => return None,
    };
    code.eq_ignore_ascii_case(token).then_some(label)
}

pub(super) fn share_atom(groups: &[&[places::Extent<'_>]]) -> bool {
    if let [left, right] = groups {
        return left
            .iter()
            .any(|one| right.iter().any(|other| one.intersects(other)));
    }
    let Some((at, smallest)) = groups
        .iter()
        .enumerate()
        .min_by_key(|(_, group)| group.iter().map(places::Extent::len).sum::<usize>())
    else {
        return false;
    };
    smallest.iter().any(|extent| {
        extent.iter().any(|tuple| {
            groups
                .iter()
                .enumerate()
                .all(|(other, group)| other == at || group.iter().any(|area| area.contains(tuple)))
        })
    })
}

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
enum Tiers {
    All,
    Regions,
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
    pub(super) known_forms: Vec<Vec<String>>,
    pub(super) postal: bool,
    pub(super) unnamed: Vec<String>,
    pub(super) crowded: Vec<RowIndex>,
    pub(super) adopted: bool,
}

impl Stated {
    fn best_stand(&self, judge: impl Fn(&Self) -> Result<Stand>) -> Result<Stand> {
        let stand = judge(self)?;
        if stand == Stand::Holds || self.ids.is_empty() || self.known_forms.is_empty() {
            return Ok(stand);
        }
        let named = Self {
            names: self.known_forms.clone(),
            ids: Vec::new(),
            known_forms: Vec::new(),
            ..self.clone()
        };
        Ok(stand.min(judge(&named)?))
    }

    fn holds_id(&self, id: RowIndex) -> bool {
        self.ids.iter().any(|area| area.id == id)
    }

    fn named(&self, name: &str) -> bool {
        let words = name.split_whitespace().collect::<Vec<_>>();
        self.names.iter().any(|stated| {
            stated.len() == words.len() && stated.iter().all(|word| words.contains(&word.as_str()))
        })
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct StatedPlaces {
    pub(super) countries: Vec<CountryCode>,
    pub(super) country_names: Vec<Vec<String>>,
    pub(super) requested: bool,
    pub(super) region: Option<Stated>,
    pub(super) district: Option<Stated>,
    pub(super) town: Option<Stated>,
    pub(super) detail: Option<Stated>,
    pub(super) region_town: Option<Stated>,
    pub(super) postcode: QueryPostcode,
    pub(super) nesting: PlaceNesting,
    pub(super) asked: Option<Arc<QueryPlan>>,
}

impl StatedPlaces {
    pub(super) fn container_depth(&self, record: RowIndex) -> Option<u8> {
        let slots = [
            &self.detail,
            &self.town,
            &self.district,
            &self.region_town,
            &self.region,
        ]
        .into_iter()
        .flatten()
        .filter(|stated| !stated.ids.is_empty());
        let finest = slots
            .clone()
            .map(|stated| names::fineness(stated.label))
            .min()?;
        slots
            .filter(|stated| stated.ids.iter().any(|area| area.id == record))
            .map(|stated| names::fineness(stated.label) - finest)
            .min()
    }

    pub(super) fn unnamed(&self) -> impl Iterator<Item = &String> {
        [&self.district, &self.town, &self.detail, &self.region_town]
            .into_iter()
            .flatten()
            .flat_map(|stated| &stated.unnamed)
    }

    pub(super) fn keeps_regions_of(&self, earlier: &Self) -> bool {
        let countries = earlier
            .countries
            .iter()
            .all(|country| self.countries.contains(country));
        let regions = earlier.region.as_ref().is_none_or(|region| {
            self.region.as_ref().is_some_and(|kept| {
                if region.ids.is_empty() {
                    region.names.iter().all(|name| kept.names.contains(name))
                } else {
                    region
                        .ids
                        .iter()
                        .filter(|area| area.tier <= Tier::Region)
                        .all(|area| {
                            kept.ids
                                .iter()
                                .any(|held| held.id == area.id && held.tier <= area.tier)
                        })
                }
            })
        });
        countries && regions
    }

    pub(super) fn resolves_every_piece(&self, plan: &QueryPlan) -> bool {
        let resolved = [
            &self.region,
            &self.district,
            &self.town,
            &self.detail,
            &self.region_town,
        ]
        .into_iter()
        .flatten()
        .flat_map(|stated| stated.names.iter().chain(&stated.known_forms).flatten())
        .chain(self.country_names.iter().flatten())
        .collect::<HashSet<_>>();
        plan.context.iter().all(|part| match part.label {
            Label::Postcode => !self.postcode.forms.is_empty(),
            Label::Locality | Label::Region | Label::Country => {
                part.words.iter().all(|word| resolved.contains(word))
            }
            _ => true,
        })
    }

    pub(super) fn with_best(
        mut self,
        plan: &QueryPlan,
        best: &Self,
        best_plan: &QueryPlan,
    ) -> Self {
        let written = plan
            .context
            .iter()
            .flat_map(|part| &part.words)
            .cloned()
            .collect::<HashSet<_>>();
        let resolved = [
            &self.region,
            &self.district,
            &self.town,
            &self.detail,
            &self.region_town,
        ]
        .into_iter()
        .flatten()
        .flat_map(|stated| stated.names.iter().flatten())
        .chain(self.country_names.iter().flatten())
        .cloned()
        .collect::<HashSet<_>>();
        let taken = |words: &[&String]| {
            (!words.iter().any(|word| resolved.contains(*word)))
                .then(|| words.iter().any(|word| written.contains(*word)))
        };
        let take = |own: &Option<Stated>, best: &Option<Stated>| {
            let best = best.as_ref().filter(|_| own.is_none())?;
            let over = taken(&best.names.iter().flatten().collect::<Vec<_>>())?;
            Some((best.clone(), over))
        };
        let mut took_over = false;
        if let Some(region) = &best.region
            && region.label == Label::Region
            && region
                .names
                .iter()
                .any(|name| name.len() > 1 && name.iter().all(|word| written.contains(word)))
            && !self.keeps_regions_of(best)
        {
            self.region.clone_from(&best.region);
            self.region_town.clone_from(&best.region_town);
            took_over = true;
        } else if let Some((mut region, over)) = take(&self.region, &best.region) {
            region.adopted = !over;
            took_over |= over;
            self.region = Some(region);
            self.region_town.clone_from(&best.region_town);
        }
        if let Some((district, over)) = take(&self.district, &best.district) {
            took_over |= over;
            self.district = Some(district);
        }
        if let Some((town, over)) = take(&self.town, &best.town) {
            took_over |= over;
            self.town = Some(town);
        }
        if let Some((mut detail, over)) = take(&self.detail, &best.detail) {
            detail.adopted = true;
            took_over |= over;
            self.detail = Some(detail);
        }
        let best_countries = best_plan
            .context
            .iter()
            .filter(|part| part.label == Label::Country)
            .flat_map(|part| &part.words)
            .collect::<Vec<_>>();
        if self.countries.is_empty()
            && let Some(over) = taken(&best_countries)
        {
            took_over |= over && !best.countries.is_empty();
            self.countries.clone_from(&best.countries);
        }
        if took_over {
            self.nesting = best.nesting;
        }
        self
    }
}

pub(super) fn forms(words: &[String], corrected: Option<&[String]>) -> Vec<String> {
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
    let mut forms = Vec::new();
    for form in std::iter::once(words.join(" "))
        .chain(corrected.map(|corrected| corrected.join(" ")))
        .chain(std::iter::once(expanded))
        .chain(initials)
    {
        if !forms.contains(&form) {
            forms.push(form);
        }
    }
    forms
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Stand {
    Holds,
    Partly,
    Silent,
    Contradicts,
}

impl Stand {
    pub(super) fn holds(self) -> bool {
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
    Beside,
    Postcode,
    Misstated,
    Outside,
    Abroad,
}

impl Placement {
    pub(super) fn is_held(self) -> bool {
        matches!(self, Self::Held | Self::Detail)
    }

    pub(super) fn is_held_or_beside(self) -> bool {
        self.is_held() || self == Self::Beside
    }

    pub(super) fn is_outside(self) -> bool {
        matches!(self, Self::Misstated | Self::Outside | Self::Abroad)
    }
}

pub(super) fn country_stand(
    stated: &[CountryCode],
    requested: bool,
    record: Option<CountryCode>,
) -> Option<Stand> {
    if stated.is_empty() {
        return requested.then_some(Stand::Holds);
    }
    Some(match record {
        Some(country) if stated.contains(&country) => Stand::Holds,
        Some(_) => Stand::Contradicts,
        None => Stand::Silent,
    })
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

pub(super) struct Placer<'j, 'a> {
    pub(super) judging: &'j judging::Judging<'a>,
}

struct Record<'h> {
    hit: &'h TextSearchHit,
    tuple: Option<u32>,
    chain: Rc<Chain>,
    tier: Option<Tier>,
    towns: Vec<String>,
}

impl Record<'_> {
    fn finer(&self, level: Tier) -> bool {
        self.tier.is_some_and(|tier| level > tier)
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
        self.resolve_with(plan, &[], None, PlaceNesting::Unchecked, requested)
            .map(|places| places.expect("a reading with no region code always resolves"))
    }

    pub(super) fn resolve_reading(
        &self,
        reading: &Reading,
        requested: &[String],
    ) -> Result<StatedPlaces> {
        let code = self.region_code(&reading.pieces, &reading.plan);
        if let Some(places) = self.resolve_with(
            &reading.plan,
            &reading.pieces,
            code.as_ref(),
            reading.nesting,
            requested,
        )? {
            return Ok(places);
        }
        self.resolve(&reading.plan, requested)
    }

    pub(super) fn resolve_readings(
        &self,
        readings: &[Reading],
        requested: &[String],
    ) -> Result<Vec<StatedPlaces>> {
        let Some(first) = readings.first() else {
            return Ok(Vec::new());
        };
        let best = self.resolve_reading(first, requested)?;
        let mut stated = Vec::with_capacity(readings.len());
        for reading in &readings[1..] {
            stated.push(self.resolve_after(reading, &best, first, requested)?);
        }
        stated.insert(0, best);
        for at in 1..stated.len() {
            let (before, rest) = stated.split_at_mut(at);
            let postcode = &mut rest[0].postcode;
            if let Some(held) = before
                .iter()
                .find(|held| held.postcode.exact == postcode.exact)
            {
                postcode.areas.clone_from(&held.postcode.areas);
            }
        }
        Ok(stated)
    }

    pub(super) fn resolve_after(
        &self,
        reading: &Reading,
        best: &StatedPlaces,
        first: &Reading,
        requested: &[String],
    ) -> Result<StatedPlaces> {
        Ok(self
            .resolve_reading(reading, requested)?
            .with_best(&reading.plan, best, &first.plan))
    }

    fn region_code(&self, pieces: &[Tagged], plan: &QueryPlan) -> Option<RegionCode> {
        let last = pieces
            .iter()
            .rposition(|piece| piece.label != Label::Postcode)?;
        if pieces[last].label == Label::Country
            && let Some(mut code) = self.code_at(pieces, last)
        {
            let run = pieces[..last]
                .iter()
                .rev()
                .take_while(|piece| piece.label == Label::Locality)
                .map(|piece| piece.token.as_str())
                .collect::<Vec<_>>();
            let subject = plan.subject_texts();
            let names_reading = !plan
                .context
                .iter()
                .any(|part| part.label == Label::Locality)
                && !pieces.iter().any(|piece| piece.label == Label::HouseNumber);
            if names_reading
                && !run.is_empty()
                && run
                    .iter()
                    .rev()
                    .copied()
                    .eq(subject.iter().map(String::as_str))
            {
                code.subject_town = Some(subject);
            }
            return Some(code);
        }
        let last = pieces
            .iter()
            .rposition(|piece| !matches!(piece.label, Label::Postcode | Label::Country))?;
        self.code_at(pieces, last)
            .filter(|code| matches!(code.label, Label::Other | Label::Locality))
    }

    fn code_at(&self, pieces: &[Tagged], last: usize) -> Option<RegionCode> {
        let piece = &pieces[last];
        let letters =
            piece.token.chars().count() == 2 && piece.token.chars().all(char::is_alphabetic);
        if !letters
            || !pieces[..last]
                .iter()
                .any(|piece| piece.label == Label::Locality)
        {
            return None;
        }
        let regions = dictionary_key(&piece.token)
            .map(|key| self.regions_keyed(&key))
            .unwrap_or_default()
            .into_iter()
            .filter_map(|id| {
                let (country, code) = self.pack().subdivision_code(id)?.split_once('-')?;
                (code.eq_ignore_ascii_case(&piece.token))
                    .then(|| CountryCode::parse(country))
                    .flatten()
                    .map(|country| (id, country))
            })
            .collect::<Vec<_>>();
        (!regions.is_empty()).then(|| RegionCode {
            token: piece.token.clone(),
            label: piece.label,
            regions,
            subject_town: None,
        })
    }

    fn town_countries(&self, town: &Stated) -> Result<Vec<CountryCode>> {
        let pack = self.pack();
        let mut countries = Vec::new();
        for area in &town.ids {
            let Some(context) = pack.boundary_context(area.id)? else {
                continue;
            };
            let tuple = &context.admin_context;
            let country = tuple
                .country_record_id()
                .and_then(|country| pack.country_code(country))
                .or_else(|| {
                    tuple.entries().iter().find_map(|entry| {
                        let (country, _) =
                            pack.subdivision_code(entry.record_id)?.split_once('-')?;
                        CountryCode::parse(country)
                    })
                });
            if let Some(country) = country
                && !countries.contains(&country)
            {
                countries.push(country);
            }
        }
        Ok(countries)
    }

    fn stated_code(
        &self,
        code: &RegionCode,
        town: &Stated,
        places: &StatedPlaces,
        requested: &[String],
    ) -> Result<Option<Stated>> {
        let dictionaries = self.dictionaries();
        let towns = self.town_countries(town)?;
        if code.label == Label::Country
            && CountryCode::parse(&code.token)
                .filter(|own| dictionaries.country_weight(*own) > 0.0)
                .is_some_and(|own| town.ids.is_empty() || towns.contains(&own))
        {
            return Ok(None);
        }
        let requested = requested
            .iter()
            .filter_map(|country| CountryCode::parse(country))
            .collect::<Vec<_>>();
        let lies = |country: &CountryCode| {
            if !town.ids.is_empty() {
                towns.contains(country)
            } else if !places.countries.is_empty() {
                places.countries.contains(country)
            } else if !requested.is_empty() {
                requested.contains(country)
            } else {
                dictionaries.country_weight(*country) > 0.0
            }
        };
        let ids = code
            .regions
            .iter()
            .filter(|(_, country)| lies(country))
            .map(|&(id, _)| Area {
                id,
                tier: Tier::Region,
                point: false,
            })
            .collect::<Vec<_>>();
        Ok((!ids.is_empty()).then(|| Stated {
            label: Label::Region,
            names: vec![vec![code.token.clone()]],
            ids,
            known_forms: Vec::new(),
            postal: false,
            unnamed: Vec::new(),
            crowded: Vec::new(),
            adopted: false,
        }))
    }

    fn resolve_with(
        &self,
        plan: &QueryPlan,
        pieces: &[Tagged],
        code: Option<&RegionCode>,
        nesting: PlaceNesting,
        requested: &[String],
    ) -> Result<Option<StatedPlaces>> {
        let dictionaries = self.dictionaries();
        let covered = |country: &CountryCode| dictionaries.country_weight(*country) > 0.0;
        let mut places = StatedPlaces {
            postcode: self.judging.postcodes.query_postcode(plan)?,
            nesting,
            asked: plan.house_number.is_some().then(|| Arc::new(plan.clone())),
            ..StatedPlaces::default()
        };
        let stripped = match code {
            Some(code) if code.label == Label::Locality => {
                let Some(at) = plan
                    .context
                    .iter()
                    .rposition(|part| part.label == Label::Locality)
                else {
                    return Ok(None);
                };
                let part = &plan.context[at];
                if part.words.last() != Some(&code.token) {
                    return Ok(None);
                }
                let kept = part.words.len() - 1;
                Some((
                    at,
                    ContextPart {
                        words: part.words[..kept].to_vec(),
                        corrected: part
                            .corrected
                            .as_ref()
                            .filter(|corrected| corrected.len() == part.words.len())
                            .map(|corrected| corrected[..kept].to_vec()),
                        ..part.clone()
                    },
                ))
            }
            _ => None,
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
                Label::Country
                    if code.is_some_and(|code| {
                        code.label == Label::Country
                            && matches!(part.words.as_slice(), [word] if word.eq_ignore_ascii_case(&code.token))
                    }) => {}
                Label::Country => {
                    countries_written = true;
                    let country = match part.words.as_slice() {
                        [word] => CountryCode::parse(word).filter(covered),
                        _ => None,
                    }
                    .or_else(|| {
                        dictionary_key(&part.words.join(" "))
                            .and_then(|key| dictionaries.get(NameField::Country, &key))
                            .and_then(|entry| entry.country)
                            .filter(covered)
                    });
                    if let Some(country) = country {
                        places.country_names.push(part.words.clone());
                        if !places.countries.contains(&country) {
                            places.countries.push(country);
                        }
                    }
                }
                Label::Region if places.region.is_none() => {
                    let ids = self.areas_named(&part.words, part.corrected.as_deref(), Tiers::Regions)?;
                    if !ids.is_empty() {
                        places.region = Some(Stated {
                            label: Label::Region,
                            names: vec![part.words.clone()],
                            ids,
                            known_forms: Vec::new(),
                            postal: false,
                            unnamed: Vec::new(),
                            crowded: Vec::new(),
                            adopted: false,
                        });
                    }
                }
                Label::Locality => {
                    let part = match &stripped {
                        Some((at, stripped)) if *at == piece => stripped,
                        _ => part,
                    };
                    if !part.words.is_empty() {
                        let next = written_after(pieces, &part.words);
                        for (stated, origin) in self.localities(piece, part, &known)? {
                            candidates.push((self.district_written_whole(stated, next.clone())?, origin));
                        }
                    }
                }
                _ => {}
            }
        }
        places.requested = !countries_written && !requested.is_empty();
        let mut towns = Vec::<(Stated, Origin)>::new();
        let mut districts = Vec::<(Stated, Origin)>::new();
        let written = candidates
            .iter()
            .map(|(stated, _)| stated.ids.clone())
            .chain(places.region.iter().map(|region| region.ids.clone()))
            .collect::<Vec<_>>();
        for (at, (stated, _)) in candidates.iter_mut().enumerate() {
            let others = written
                .iter()
                .enumerate()
                .filter(|(other, ids)| *other != at && !ids.is_empty())
                .map(|(_, ids)| ids.as_slice())
                .collect::<Vec<_>>();
            stated.ids = self.meaning(std::mem::take(&mut stated.ids), &others)?;
        }
        for (stated, origin) in candidates {
            let only = |tier: Tier| {
                !stated.ids.is_empty() && stated.ids.iter().all(|area| area.tier == tier)
            };
            if only(Tier::Region) {
                match &mut places.region {
                    None => places.region = Some(stated),
                    Some(region) if stated.ids.iter().any(|area| region.holds_id(area.id)) => {
                        region.label = Label::Locality;
                    }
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
                    .map(|(town, _)| self.nest(&district.ids, &town.ids))
                    .collect::<Result<Vec<_>>>()?
                    .into_iter()
                    .any(|nests| nests);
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
        if let Some(code) = code {
            let subject_town = match (&places.town, &code.subject_town) {
                (None, Some(words)) => Some(Stated {
                    label: Label::Locality,
                    names: vec![words.clone()],
                    ids: self.areas_named(words, None, Tiers::All)?,
                    known_forms: Vec::new(),
                    postal: false,
                    unnamed: Vec::new(),
                    crowded: Vec::new(),
                    adopted: false,
                }),
                _ => None,
            };
            let region = match places.town.as_ref().or(subject_town.as_ref()) {
                Some(town) if places.region.is_none() => {
                    self.stated_code(code, town, &places, requested)?
                }
                _ => None,
            };
            let Some(region) = region else {
                return Ok(None);
            };
            places.region = Some(region);
        }
        if places.town.is_none()
            && let Some(region) = &places.region
            && region.label == Label::Region
        {
            let ids = region
                .names
                .iter()
                .map(|name| self.areas_named(name, None, Tiers::All))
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
                    known_forms: Vec::new(),
                    postal: false,
                    unnamed: Vec::new(),
                    crowded: Vec::new(),
                    adopted: false,
                });
            }
        }
        self.keep_nesting(&mut places)?;
        if let Some(town) = &mut places.town {
            town.crowded = self.crowded(town)?;
        }
        if let Some(town) = &mut places.town
            && !places.postcode.forms.is_empty()
        {
            town.postal = self
                .judging
                .postcodes
                .queries
                .postal_town(&town.names, &places.postcode.exact)?;
        }
        Ok(Some(places))
    }

    fn localities(
        &self,
        piece: usize,
        part: &ContextPart,
        known: &HashSet<String>,
    ) -> Result<Vec<(Stated, Origin)>> {
        let stated = |names: Vec<Vec<String>>, ids: Vec<Area>| Stated {
            label: Label::Locality,
            names,
            ids,
            known_forms: Vec::new(),
            postal: false,
            unnamed: Vec::new(),
            crowded: Vec::new(),
            adopted: false,
        };
        let whole = self.areas_named(&part.words, part.corrected.as_deref(), Tiers::All)?;
        let mut known_forms = Vec::new();
        for form in forms(&part.words, part.corrected.as_deref()) {
            let words = form
                .split_whitespace()
                .map(str::to_string)
                .collect::<Vec<_>>();
            let finds_ids =
                dictionary_key(&form).is_some_and(|key| !self.table().named(&key).is_empty());
            if !finds_ids
                && !known_forms.contains(&words)
                && (words.iter().all(|word| known.contains(word))
                    || self
                        .judging
                        .postcodes
                        .queries
                        .known_area_words(&words)?
                        .len()
                        == words.iter().collect::<HashSet<_>>().len())
                && (words == part.words || self.names_a_place(&form)?)
            {
                known_forms.push(words);
            }
        }
        if !whole.is_empty() {
            let mut stated = stated(vec![part.words.clone()], whole);
            stated.known_forms = known_forms;
            return Ok(vec![(stated, Origin { piece, run: 0 })]);
        }
        let runs = self
            .judging
            .postcodes
            .queries
            .place_runs(&part.words, known);
        if runs.is_empty() {
            return Ok(if known_forms.is_empty() {
                Vec::new()
            } else {
                vec![(stated(known_forms, Vec::new()), Origin { piece, run: 0 })]
            });
        }
        let ids = runs
            .iter()
            .map(|run| self.areas_named(run, None, Tiers::All))
            .collect::<Result<Vec<_>>>()?;
        let mut apart = true;
        for (index, left) in ids.iter().enumerate() {
            for right in &ids[index + 1..] {
                apart &= !self.nest(left, right)?;
            }
        }
        let any = runs.len() > 1
            && ids
                .iter()
                .all(|ids| ids.iter().any(|area| area.tier != Tier::Region))
            && apart;
        let unnamed = part
            .words
            .iter()
            .filter(|word| {
                !known.contains(*word) && !runs.iter().flatten().any(|named| named == *word)
            })
            .cloned()
            .collect::<Vec<_>>();
        let with_unnamed = |mut stated: Stated| {
            stated.unnamed.clone_from(&unnamed);
            stated
        };
        let regional = (runs.len() > 1 && apart)
            .then(|| {
                ids.iter()
                    .rposition(|ids| ids.iter().any(|area| area.tier == Tier::Region))
            })
            .flatten();
        if let Some(at) = regional {
            return Ok(runs
                .into_iter()
                .zip(ids)
                .enumerate()
                .map(|(run, (name, mut ids))| {
                    if run == at {
                        ids.retain(|area| area.tier == Tier::Region);
                    }
                    (with_unnamed(stated(vec![name], ids)), Origin { piece, run })
                })
                .collect());
        }
        if any {
            return Ok(vec![(
                with_unnamed(stated(runs, ids.into_iter().flatten().collect())),
                Origin { piece, run: 0 },
            )]);
        }
        Ok(runs
            .into_iter()
            .zip(ids)
            .enumerate()
            .map(|(run, (name, ids))| {
                (with_unnamed(stated(vec![name], ids)), Origin { piece, run })
            })
            .collect())
    }

    fn meaning(&self, ids: Vec<Area>, others: &[&[Area]]) -> Result<Vec<Area>> {
        if !ids.iter().any(|area| area.tier == Tier::Town) {
            return Ok(ids);
        }
        let (towns, wider): (Vec<Area>, Vec<Area>) = ids
            .into_iter()
            .partition(|area| area.tier >= Tier::District);
        if wider.is_empty() {
            return Ok(towns);
        }
        for other in others {
            if self.encloses(&wider, other)? && !self.nest(&towns, other)? {
                return Ok(wider);
            }
        }
        if self.encloses(&wider, &towns)? {
            return Ok(towns);
        }
        Ok(towns.into_iter().chain(wider).collect())
    }

    fn names_a_place(&self, form: &str) -> Result<bool> {
        let Some(key) = search_key(form) else {
            return Ok(false);
        };
        if let Some(&named) = self.judging.named_places.borrow().get(&key) {
            return Ok(named);
        }
        let named = !self
            .judging
            .postcodes
            .queries
            .places_named(&key)?
            .is_empty();
        self.judging.named_places.borrow_mut().insert(key, named);
        Ok(named)
    }

    fn table(&self) -> &places::Reader {
        self.judging.postcodes.queries.place_table
    }

    fn regions_keyed(&self, key: &str) -> Vec<RowIndex> {
        let table = self.table();
        table
            .named(key)
            .into_iter()
            .filter_map(|id| table.entry(id).ok())
            .filter(|entry| {
                matches!(entry.tier, Some(PlaceLayer::Region | PlaceLayer::SubRegion))
                    && entry.kind != places::Kind::Postal
            })
            .filter_map(|entry| entry.row)
            .collect()
    }

    fn areas_named(
        &self,
        words: &[String],
        corrected: Option<&[String]>,
        tiers: Tiers,
    ) -> Result<Vec<Area>> {
        let table = self.table();
        let mut ids = Vec::new();
        let mut seen = HashSet::new();
        for key in forms(words, corrected)
            .iter()
            .filter_map(|form| dictionary_key(form))
        {
            for id in table.named(&key) {
                let entry = table.entry(id)?;
                let fits = match tiers {
                    Tiers::All => !matches!(entry.kind, places::Kind::Postal | places::Kind::Named),
                    Tiers::Regions => {
                        matches!(entry.tier, Some(PlaceLayer::Region | PlaceLayer::SubRegion))
                    }
                };
                if let (true, Some(row)) = (fits, entry.row)
                    && seen.insert(row)
                {
                    ids.push(row);
                }
            }
        }
        let records = self.pack().records();
        let mut areas = Vec::with_capacity(ids.len());
        for id in ids {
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

    fn district_written_whole(&self, mut stated: Stated, next: Option<String>) -> Result<Stated> {
        let (Some(next), [words]) = (next, stated.names.as_slice()) else {
            return Ok(stated);
        };
        let written = words.iter().cloned().chain([next]).collect::<Vec<_>>();
        let Some(whole) = search_key(&written.join(" ")) else {
            return Ok(stated);
        };
        let mut named = Vec::new();
        for area in stated.ids.iter().filter(|area| area.tier == Tier::District) {
            let names = self.pack().records().names(area.id)?;
            if names
                .iter()
                .any(|name| search_key(name).as_deref() == Some(whole.as_str()))
            {
                named.push(*area);
            }
        }
        if !named.is_empty() {
            stated.ids = named;
            stated.names = vec![written];
        }
        Ok(stated)
    }

    fn crowded(&self, town: &Stated) -> Result<Vec<RowIndex>> {
        let ids = &town.ids;
        let towns = ids
            .iter()
            .filter(|area| area.tier == Tier::Town)
            .copied()
            .collect::<Vec<_>>();
        let mut crowded = Vec::new();
        for district in ids.iter().filter(|area| area.tier == Tier::District) {
            let name = self.pack().records().summary(district.id)?.name;
            if search_key(&name).is_none_or(|name| !town.named(&name))
                && self.encloses(std::slice::from_ref(district), &towns)?
            {
                crowded.push(district.id);
            }
        }
        Ok(crowded)
    }

    pub(super) fn home_areas(&self, town: &Stated, session: &Request) -> Result<Rc<[RowIndex]>> {
        let key = format!("{:?}{:?}", town.names, town.ids);
        if let Some(homes) = session.known.homes.borrow().get(&key) {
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
        session
            .known
            .homes
            .borrow_mut()
            .insert(key, Rc::clone(&homes));
        Ok(homes)
    }

    fn extent_of(&self, area: &Area) -> Result<Option<places::Extent<'_>>> {
        let table = self.table();
        table
            .by_row(area.id)?
            .map(|id| table.extent(id))
            .transpose()
    }

    fn nest(&self, left: &[Area], right: &[Area]) -> Result<bool> {
        for area in left {
            let Some(extent) = self.extent_of(area)? else {
                continue;
            };
            for other in right {
                if other.id == area.id {
                    return Ok(true);
                }
                if let Some(with) = self.extent_of(other)?
                    && with.intersects(&extent)
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn encloses(&self, outer: &[Area], inner: &[Area]) -> Result<bool> {
        let records = self.pack().records();
        for area in inner {
            let Some(own) = records.header(area.id)?.context else {
                continue;
            };
            for outer in outer {
                if outer.id != area.id
                    && let Some(extent) = self.extent_of(outer)?
                    && extent.contains(own.tuple_id)
                {
                    return Ok(true);
                }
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
            (false, false) if self.nest(&first.ids, &second.ids)? => {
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

    fn keep_nesting(&self, places: &mut StatedPlaces) -> Result<()> {
        if places.nesting == PlaceNesting::Apart {
            return Ok(());
        }
        let mut slots = [
            &mut places.region,
            &mut places.district,
            &mut places.town,
            &mut places.detail,
        ]
        .into_iter()
        .flatten()
        .filter(|slot| !slot.ids.is_empty())
        .collect::<Vec<_>>();
        if slots.len() < 2 {
            return Ok(());
        }
        let mut extents = Vec::with_capacity(slots.len());
        let mut incomplete = false;
        for slot in &slots {
            let mut group = Vec::with_capacity(slot.ids.len());
            for area in &slot.ids {
                if let Some(extent) = self.extent_of(area)?.filter(|extent| !extent.is_empty()) {
                    group.push(extent);
                } else {
                    incomplete = true;
                }
            }
            extents.push(group);
        }
        if incomplete {
            places.nesting = PlaceNesting::Unchecked;
            return Ok(());
        }
        let groups = extents.iter().map(Vec::as_slice).collect::<Vec<_>>();
        let sits = |index: usize, at: usize, jointly: bool| {
            let one = &extents[index][at..=at];
            if jointly {
                let mut parts = groups.clone();
                parts[index] = one;
                share_atom(&parts)
            } else {
                groups
                    .iter()
                    .enumerate()
                    .all(|(other, group)| other == index || share_atom(&[one, group]))
            }
        };
        let keep = |jointly: bool| {
            (0..groups.len())
                .map(|index| {
                    (0..groups[index].len())
                        .filter(|&at| sits(index, at, jointly))
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>()
        };
        let mut kept = keep(true);
        if kept.iter().any(Vec::is_empty) {
            places.nesting = PlaceNesting::Apart;
            kept = keep(false);
        }
        for (slot, kept) in slots.iter_mut().zip(kept) {
            if !kept.is_empty() {
                slot.ids = kept.into_iter().map(|at| slot.ids[at]).collect();
            }
        }
        Ok(())
    }

    pub(super) fn judge(
        &self,
        stated: &StatedPlaces,
        hit: &TextSearchHit,
        session: &Request,
    ) -> Result<Verdict> {
        #[cfg(test)]
        if let Some(delay) = session.judge_delay.take() {
            std::thread::sleep(delay);
        }
        let record = self.record(hit, session)?;
        let country_of = record.hit.features.country.or(record.chain.country);
        let country = country_stand(&stated.countries, stated.requested, country_of);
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
        let town_stand = |town: &Stated| {
            town.best_stand(|form| self.town_stand(form, postcode, &record, session))
        };
        let region = match stated.region.as_ref() {
            Some(region) => {
                let stand = self.region_stand(region, &record)?;
                let as_town = match &stated.region_town {
                    Some(town) if stand != Stand::Holds => town_stand(town)? == Stand::Holds,
                    _ => false,
                };
                Some(if as_town { Stand::Holds } else { stand })
            }
            None => None,
        };
        let district = match stated.district.as_ref() {
            Some(_) if record.finer(Tier::District) => Some(Stand::Silent),
            Some(district) if self.holds_any(&district.ids, &record, None)? => Some(Stand::Holds),
            Some(_) if record.chain.districts.is_empty() => Some(Stand::Silent),
            Some(_) => Some(Stand::Contradicts),
            None => None,
        };
        let town = stated.town.as_ref().map(town_stand).transpose()?;
        let detail = stated
            .detail
            .as_ref()
            .map(|detail| {
                detail.best_stand(|form| {
                    self.detail_stand(form, stated.town.as_ref(), &record, session)
                })
            })
            .transpose()?;
        let contradicts = |stand: Option<Stand>| stand == Some(Stand::Contradicts);
        let finest = detail.or(town).or(region).or(country);
        let ordering = town.or(region);
        let areas = [region, district, town, detail];
        let outside = areas.into_iter().any(contradicts);
        let beside = town == Some(Stand::Contradicts)
            && [region, district, detail, postcode]
                .into_iter()
                .all(|stand| !contradicts(stand))
            && stated
                .asked
                .as_deref()
                .is_some_and(|plan| carries_asked_house(plan, None, &hit.record));
        let placement = if contradicts(country) {
            Placement::Abroad
        } else if beside
            && let Some(stated_town) = &stated.town
            && self.in_home_area(stated_town, &record, session)?
        {
            Placement::Beside
        } else if outside
            && stated.nesting == PlaceNesting::Apart
            && ordering.is_some_and(Stand::holds)
        {
            Placement::Misstated
        } else if outside {
            Placement::Outside
        } else if contradicts(postcode) && !areas.into_iter().flatten().any(Stand::holds) {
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
        session: &Request,
    ) -> Result<bool> {
        let record = self.record(hit, session)?;
        let names = |stated: &Stated| {
            record.is(stated) || record.towns.iter().any(|town| stated.named(town))
        };
        Ok(stated.town.as_ref().is_some_and(names) && stated.detail.as_ref().is_none_or(names))
    }

    pub(super) fn keeps_outside(
        &self,
        stated: &StatedPlaces,
        hit: &TextSearchHit,
        numbered: Option<&QueryPlan>,
        found_inside: bool,
        session: &Request,
    ) -> Result<bool> {
        Ok(match (numbered, &stated.town) {
            _ if hit.placement == Placement::Misstated => true,
            (None, _) => true,
            (Some(_), Some(_)) if !found_inside => self.names_stated_towns(stated, hit, session)?,
            (Some(_), _) => false,
        })
    }

    fn record<'h>(&self, hit: &'h TextSearchHit, session: &Request) -> Result<Record<'h>> {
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
            tuple: self
                .pack()
                .records()
                .header(hit.record_id)?
                .context
                .map(|context| context.tuple_id),
            chain,
            tier: Layer::parse(&hit.record.layer).and_then(Tier::of),
            towns,
        })
    }

    fn chain(&self, hit: &TextSearchHit, session: &Request) -> Result<Rc<Chain>> {
        let pack = self.pack();
        let Some(reference) = pack.records().header(hit.record_id)?.context else {
            return Ok(Rc::default());
        };
        if let Some(chain) = session.known.chains.borrow().get(&reference.tuple_id) {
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
            .known
            .chains
            .borrow_mut()
            .insert(reference.tuple_id, Rc::clone(&chain));
        Ok(chain)
    }

    fn region_stand(&self, region: &Stated, record: &Record<'_>) -> Result<Stand> {
        if record.finer(Tier::Region) {
            return Ok(Stand::Silent);
        }
        let held = self.holds_any(&region.ids, record, None)?;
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
        Ok(if record.is(region) || held || in_group() || by_address() {
            Stand::Holds
        } else if record.chain.regions.is_empty() && record.tier != Some(Tier::Region) {
            Stand::Silent
        } else {
            Stand::Contradicts
        })
    }

    fn town_stand(
        &self,
        town: &Stated,
        postcode: Option<Stand>,
        record: &Record<'_>,
        session: &Request,
    ) -> Result<Stand> {
        if record.finer(Tier::Town) {
            return Ok(Stand::Silent);
        }
        let named = record.towns.iter().any(|name| town.named(name));
        let holds = if town.ids.is_empty() {
            named || self.is_named(town, record)?
        } else {
            record.is(town)
                || self.writes_town(town, record)?
                || self.holds_any(&town.ids, record, Some(town))?
                || self.written_on_its_tuple(town, record)?
        };
        if holds {
            return Ok(Stand::Holds);
        }
        if town.postal
            && postcode.is_some_and(Stand::holds)
            && (record.hit.record.layer != Layer::Street.as_str()
                || record.chain.districts.is_empty()
                || self.home_areas(town, session)?.is_empty()
                || self.in_home_area(town, record, session)?
                || postcode == Some(Stand::Holds))
        {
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

    fn holds_any(&self, ids: &[Area], record: &Record<'_>, town: Option<&Stated>) -> Result<bool> {
        if ids.iter().any(|area| area.id == record.hit.record_id) {
            return Ok(true);
        }
        let Some(tuple) = record.tuple else {
            return Ok(false);
        };
        for area in ids {
            let crowded = area.tier == Tier::District
                && !record.chain.towns.is_empty()
                && town.is_some_and(|town| town.crowded.contains(&area.id));
            if !crowded && Self::holds_tuple(self.table(), std::slice::from_ref(area), tuple)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(super) fn holds_tuple(table: &places::Reader, areas: &[Area], tuple: u32) -> Result<bool> {
        for area in areas {
            #[cfg(test)]
            tests::EXTENTS_CHECKED.with(|count| count.set(count.get() + 1));
            if let Some(id) = table.by_row(area.id)?
                && table.extent(id)?.contains(tuple)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn writes_town(&self, town: &Stated, record: &Record<'_>) -> Result<bool> {
        let Some(locality) = normalized_for_match(record.hit.record.address.locality.as_deref())
        else {
            return Ok(false);
        };
        let words = locality.split_whitespace().collect::<Vec<_>>();
        for end in (1..=words.len()).rev() {
            if town.named(&words[..end].join(" ")) {
                let mut mailing = true;
                for word in &words[end..] {
                    mailing &= self.names_its_region_or_postcode(word, record)?;
                }
                if mailing {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn names_its_region_or_postcode(&self, word: &str, record: &Record<'_>) -> Result<bool> {
        let table = self.table();
        for id in table.exact(word) {
            let entry = table.entry(id)?;
            if entry.kind == places::Kind::Postal
                || (entry.tier == Some(PlaceLayer::Region)
                    && entry
                        .row
                        .is_some_and(|row| record.chain.regions.contains(&row)))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn written_on_its_tuple(&self, town: &Stated, record: &Record<'_>) -> Result<bool> {
        let Some(tuple) = record.tuple else {
            return Ok(false);
        };
        let table = self.table();
        for name in &town.names {
            for form in forms(name, None) {
                for id in table.exact(&form) {
                    if table.entry(id)?.kind == places::Kind::Named && table.holds(id, tuple)? {
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    }

    fn in_home_area(&self, town: &Stated, record: &Record<'_>, session: &Request) -> Result<bool> {
        let Some(tuple) = record.tuple else {
            return Ok(false);
        };
        let table = self.table();
        for &home in self.home_areas(town, session)?.iter() {
            if let Some(id) = table.by_row(home)?
                && table.extent(id)?.contains(tuple)
            {
                return Ok(true);
            }
        }
        Ok(false)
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
        session: &Request,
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
        if own.iter().any(|name| detail.named(name))
            || self.holds_any(&detail.ids, record, None)?
            || self.is_named(detail, record)?
        {
            return Ok(Stand::Holds);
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
        Ok(
            if elsewhere && !detail.adopted && self.placed_in_town(detail, town, session)? {
                Stand::Contradicts
            } else {
                Stand::Silent
            },
        )
    }

    fn placed_in_town(
        &self,
        detail: &Stated,
        town: Option<&Stated>,
        session: &Request,
    ) -> Result<bool> {
        let Some(town) = town else {
            return Ok(false);
        };
        let key = detail
            .ids
            .iter()
            .chain(&town.ids)
            .map(|area| area.id)
            .chain([RowIndex::try_from(detail.ids.len()).unwrap_or(RowIndex::MAX)])
            .collect::<Vec<_>>();
        if let Some(placed) = session.known.details.borrow().get(&key) {
            return Ok(*placed);
        }
        let table = self.table();
        let mut placed = false;
        for area in &detail.ids {
            if let Some(id) = table.by_row(area.id)?
                && table.entry(id)?.kind == places::Kind::Outline
                && self.nest(std::slice::from_ref(area), &town.ids)?
            {
                placed = true;
                break;
            }
        }
        session.known.details.borrow_mut().insert(key, placed);
        Ok(placed)
    }

    pub(super) fn in_own_town(
        &self,
        stated: &StatedPlaces,
        hit: &TextSearchHit,
        session: &Request,
    ) -> Result<bool> {
        let Some(town) = &stated.town else {
            return Ok(false);
        };
        let record = self.record(hit, session)?;
        let address = &hit.record.address;
        let written = [&address.locality, &address.place]
            .into_iter()
            .flatten()
            .filter_map(|name| normalized_for_match(Some(name)))
            .collect::<Vec<_>>();
        let own = if written.is_empty() {
            record
                .chain
                .town_names
                .iter()
                .map(|(_, name)| name.clone())
                .collect()
        } else {
            written
        };
        if record.is(town) {
            return Ok(true);
        }
        let named = own.iter().any(|name| {
            town.named(name)
                || stated
                    .detail
                    .as_ref()
                    .is_some_and(|detail| detail.named(name))
        });
        Ok(named && (town.ids.is_empty() || self.holds_any(&town.ids, &record, Some(town))?))
    }
}

#[derive(Debug, Clone)]
struct RegionCode {
    token: String,
    label: Label,
    regions: Vec<(RowIndex, CountryCode)>,
    subject_town: Option<Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Origin {
    piece: usize,
    run: usize,
}

fn written_after(pieces: &[Tagged], words: &[String]) -> Option<String> {
    let keys = pieces
        .iter()
        .map(|piece| search_key(&piece.token))
        .collect::<Vec<_>>();
    (0..pieces.len().saturating_sub(words.len()))
        .find(|&start| {
            words
                .iter()
                .zip(&keys[start..])
                .all(|(word, key)| key.as_deref() == Some(word.as_str()))
        })
        .and_then(|start| keys.get(start + words.len()).cloned().flatten())
}

#[cfg(test)]
pub(super) mod tests {
    use std::sync::LazyLock;

    use super::*;
    use crate::pack::fixture::PackFixture;
    use crate::record::PlaceLayer::{self, District, Locality, Neighbourhood, Region, SubLocality};
    use crate::record::{InterpolationRecord, StreetRecord};
    use crate::search::test_corpus::{
        address_record, boundary, chain, corpus, countries, geocode, hit_ids, interpolation, line,
        located, place, postcode_record, reading_plan, street_at, tagged, write_located,
    };
    use crate::test_support::TempDir;

    #[test]
    fn positive_evidence_and_contradiction_are_distinct() {
        use Placement::*;
        for (placement, inside, allowed_nearby, outside) in [
            (Held, true, true, false),
            (Detail, true, true, false),
            (Silent, false, false, false),
            (Beside, false, true, false),
            (Postcode, false, false, false),
            (Misstated, false, false, true),
            (Outside, false, false, true),
            (Abroad, false, false, true),
        ] {
            assert_eq!(placement.is_held(), inside, "{placement:?}");
            assert_eq!(
                placement.is_held_or_beside(),
                allowed_nearby,
                "{placement:?}"
            );
            assert_eq!(placement.is_outside(), outside, "{placement:?}");
        }
    }

    pub(in crate::search) static PLACEMENT: LazyLock<TempDir> =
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
        region: Option<&'a str>,
        postcode: Option<&'a str>,
        at: [f64; 2],
    }

    fn house(writer: &mut PackFixture, house: &House<'_>, parents: &[(PlaceLayer, RowIndex)]) {
        let mut record = address_record(
            &format!("osm:node:{}", house.id),
            house.number,
            house.street,
            house.locality,
            house.postcode,
        );
        record.address.region = house.region.map(str::to_string);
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
            region: None,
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
        let arizona = areas.polygon(Region, "Arizona", 19026, [-111.9, 33.4], &[]);
        let phoenix = areas.polygon(
            Locality,
            "Phoenix",
            19037,
            [-112.07, 33.45],
            &[(Region, arizona)],
        );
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
        let iowa = areas.polygon(Region, "Iowa", 19067, [-93.5, 42.0], &[]);
        areas.polygon(
            Locality,
            "Des Moines",
            19068,
            [-93.6, 41.59],
            &[(Region, iowa)],
        );
        let louisiana = areas.polygon(Region, "Louisiana", 19065, [-92.0, 31.0], &[]);
        let iowa_la = areas.polygon(
            Locality,
            "Iowa",
            19066,
            [-93.01, 30.24],
            &[(Region, louisiana)],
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
        let lombardia = areas.polygon(Region, "Lombardia", 19301, [9.5, 45.6], &[]);
        let bergamo = areas.polygon(
            Locality,
            "Bergamo",
            19304,
            [9.67, 45.7],
            &[(Region, lombardia)],
        );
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
        let brunswick = areas.polygon(Region, "New Brunswick", 19500, [-66.0, 46.5], &[]);
        let saint_john = areas.polygon(
            Locality,
            "Saint John",
            19501,
            [-66.06, 45.27],
            &[(Region, brunswick)],
        );
        let newfoundland = areas.polygon(Region, "Newfoundland", 19502, [-53.0, 48.5], &[]);
        let st_john = areas.polygon(
            Locality,
            "St John",
            19503,
            [-52.71, 47.56],
            &[(Region, newfoundland)],
        );
        areas.point(
            PlaceLayer::Place,
            "Saint John",
            19504,
            [-64.0, 45.0],
            &[(Region, brunswick)],
        );
        let canada = areas.polygon(PlaceLayer::Country, "Canada", 19600, [-79.4, 43.7], &[]);
        areas.writer.set_country_codes(HashMap::from([(
            canada,
            CountryCode::parse("CA").expect("country code"),
        )]));
        areas.polygon(
            Locality,
            "Toronto",
            19601,
            [-79.38, 43.65],
            &[(PlaceLayer::Country, canada)],
        );
        let california = areas.polygon(Region, "California", 19602, [-119.4, 36.8], &[]);
        let Areas { writer, names } = areas;
        writer.set_context_names(names);
        writer.set_region_groups(HashMap::from([(rhode_island, vec![new_england])]));
        writer.set_subdivision_codes(HashMap::from([
            (indiana, "US-IN".to_string()),
            (ohio, "US-OH".to_string()),
            (iowa, "US-IA".to_string()),
            (louisiana, "US-LA".to_string()),
            (carolina, "US-NC".to_string()),
            (arizona, "US-AZ".to_string()),
            (island, "CA-PE".to_string()),
            (rhode_island, "US-RI".to_string()),
            (california, "US-CA".to_string()),
        ]));

        let homes: [(House<'_>, &[(PlaceLayer, RowIndex)]); 26] = [
            (
                at(19069, "7", "Thomson Street", [-93.01, 30.24]),
                &[(Region, louisiana), (Locality, iowa_la)],
            ),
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
                House {
                    region: Some("IN"),
                    ..at(19033, "2915", "North Chester Avenue", [-86.16, 39.77])
                },
                &[(Region, indiana), (Locality, indianapolis)],
            ),
            (
                House {
                    region: Some("PE"),
                    ..at(19035, "10", "Main Street", [-63.4, 46.4])
                },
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
                at(19305, "4", "Via Pignolo", [9.67, 45.7]),
                &[(Region, lombardia), (Locality, bergamo)],
            ),
            (
                at(19038, "8", "Van Buren Street", [-112.07, 33.45]),
                &[(Region, arizona), (Locality, phoenix)],
            ),
            (
                at(19412, "4", "Derby Street", [-2.88, 53.588]),
                &[(Region, lancashire)],
            ),
            (
                at(19505, "47", "Douglas Avenue", [-66.05, 45.28]),
                &[(Region, brunswick), (Locality, saint_john)],
            ),
            (
                at(19506, "47", "Douglas Avenue", [-52.72, 47.55]),
                &[(Region, newfoundland), (Locality, st_john)],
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
    fn a_region_record_confirms_its_own_region_and_contradicts_other_regions_without_a_parent() {
        let searcher = placement_text();
        let judging = searcher.judging();
        let placer = judging.placer();
        let request = Request::new(Budget::DEFAULT);
        let regions = ["ohio", "arizona", "indiana"];
        for name in regions {
            let hits = ask(&searcher, name);
            let hit = hits
                .iter()
                .find(|hit| hit.record.layer == Layer::Region.as_str())
                .expect("region");
            for expected in regions {
                let plan = reading_plan(&searcher, &format!("main/street {expected}/region"));
                let stated = placer.resolve(&plan, &[]).expect("resolve");
                let verdict = placer.judge(&stated, hit, &request).expect("judge");
                let expected_stand = if name == expected {
                    Stand::Holds
                } else {
                    Stand::Contradicts
                };
                assert_eq!(verdict.region, Some(expected_stand), "{name} in {expected}");
            }
        }
    }

    #[test]
    fn splitting_a_resolved_region_across_context_parts_preserves_its_identity() {
        let regions = [("north", "carolina"), ("new", "york"), ("west", "virginia")];
        let dir = corpus("search-region-split", |writer| {
            for (i, (left, right)) in regions.iter().enumerate() {
                let id = i64::try_from(i).expect("index") * 2 + 1;
                boundary(
                    writer,
                    Region,
                    &format!("{left} {right}"),
                    id,
                    [-83.0, 40.0],
                    None,
                );
                boundary(writer, Region, right, id + 1, [-73.0, 45.0], None);
            }
        });
        let searcher = TextSearcher::open(&dir).expect("searcher");
        let judging = searcher.judging();
        let placer = judging.placer();
        for (left, right) in regions {
            let original = reading_plan(
                &searcher,
                &format!("main/street columbus/locality {left}/region {right}/region"),
            );
            let best = placer.resolve(&original, &[]).expect("resolve");
            assert!(best.region.is_some(), "{left} {right}");
            for label in ["region", "country", "locality"] {
                let split = reading_plan(
                    &searcher,
                    &format!("main/street columbus/locality {left}/locality {right}/{label}"),
                );
                let lower = placer
                    .resolve(&split, &[])
                    .expect("resolve")
                    .with_best(&split, &best, &original);
                assert!(lower.keeps_regions_of(&best), "{left} {right} {label}");
            }
        }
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

    thread_local! {
        pub(super) static EXTENTS_CHECKED: Cell<usize> = const { Cell::new(0) };
    }

    #[test]
    fn a_place_holds_itself_without_probing_its_namesakes() {
        let searcher = placement_text();
        let judging = searcher.judging();
        let placer = judging.placer();
        let request = Request::new(Budget::DEFAULT);
        let hit = ask(&searcher, "Columbus, Indiana").remove(0);
        let record = placer.record(&hit, &request).expect("record");
        assert!(record.tuple.is_some());
        let mut ids = (0..128)
            .map(|id| Area {
                id,
                tier: Tier::Town,
                point: false,
            })
            .collect::<Vec<_>>();
        ids.retain(|area| area.id != hit.record_id);
        let own = Area {
            id: hit.record_id,
            tier: Tier::Town,
            point: false,
        };
        for at in [0, 4, 32, 64] {
            ids.insert(at, own);
            EXTENTS_CHECKED.with(|count| count.set(0));
            assert!(placer.holds_any(&ids, &record, None).expect("holds"));
            assert_eq!(EXTENTS_CHECKED.with(Cell::get), 0);
            ids.remove(at);
        }
    }

    #[test]
    fn a_point_town_holds_the_houses_near_it() {
        let hits = ask(&placement_text(), "10 Stanley Road, Bootle");
        let (id, fallback, locality, _) = first(&hits);
        assert_eq!(
            (id, fallback, locality),
            ("osm:node:19053", false, Some(PartMatch::Matched))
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
            ("osm:node:19064", false, Some(PartMatch::Matched))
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
            nesting: PlaceNesting::Unchecked,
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
        let session = Request::new(Budget::DEFAULT);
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
                &mut |_| Ok(true),
                &mut pool,
            )
            .expect("gather");
        let mut hits = searcher
            .rank_pool(
                pool,
                &readings,
                &stated,
                Some(&readings[0].plan),
                None,
                &session,
                5,
            )
            .expect("rank")
            .into_iter()
            .map(|ranked| ranked.hit)
            .collect::<Vec<_>>();
        let plans = readings
            .iter()
            .map(|reading| reading.plan.clone())
            .collect::<Vec<_>>();
        searcher
            .present(&mut hits, &plans, Numbered::Yes)
            .expect("present");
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

    fn ask_placement(query: &str) -> Vec<TextSearchHit> {
        ask(&TextSearcher::open(&*PLACEMENT).expect("searcher"), query)
    }

    #[test]
    fn the_house_in_the_stated_town_leads_when_town_and_region_do_not_nest() {
        let hits = ask_placement("2915 North Chester Avenue, Indianapolis, Arizona");
        assert_eq!(
            first(&hits),
            (
                "osm:node:19033",
                true,
                Some(PartMatch::Matched),
                Some(PartMatch::Unmatched)
            )
        );
        assert_eq!(hits[0].placement, Placement::Misstated);
    }

    #[test]
    fn a_region_written_wrong_marks_the_house_in_the_stated_town() {
        let hits = ask_placement("Via Tintoretto 2, Camaiore, Lombardia");
        let (id, fallback, _, region) = first(&hits);
        assert_eq!(
            (id, fallback, region),
            ("osm:node:19303", true, Some(PartMatch::Unmatched))
        );
    }

    #[test]
    fn a_city_state_holds_its_own_houses() {
        let hits = ask_placement("1 Pariser Platz, Berlin, Berlin");
        assert_eq!(
            first(&hits),
            (
                "osm:node:19091",
                false,
                Some(PartMatch::Matched),
                Some(PartMatch::Matched)
            )
        );
    }

    #[test]
    fn a_region_group_holds_the_houses_of_its_regions() {
        let hits = ask_placement("10 Main Street, Exeter, New England");
        let (id, fallback, _, _) = first(&hits);
        assert_eq!((id, fallback), ("osm:node:19095", false));
    }

    #[test]
    fn a_short_form_names_the_town_known_only_by_its_long_name() {
        let hits = ask_placement("47 Douglas Avenue, St John, New Brunswick");
        assert_eq!(
            first(&hits),
            (
                "osm:node:19505",
                false,
                Some(PartMatch::Matched),
                Some(PartMatch::Matched)
            )
        );
    }

    #[test]
    fn a_two_letter_region_code_after_a_town_is_a_stated_region() {
        let hits = ask_placement("10 Main Street, Springfield, PE");
        let (id, _, _, region) = first(&hits);
        assert_eq!((id, region), ("osm:node:19035", Some(PartMatch::Matched)));
        let hits = ask_placement("100 Main Street, Columbus, IN");
        assert!(
            hits.iter()
                .all(|hit| hit.fallback || hit.record.id == "osm:node:19032"),
            "{:?}",
            hits.iter()
                .map(|hit| (hit.record.id.as_str(), hit.fallback))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn every_structured_answer_is_judged() {
        let hits = ask_placement("5 Washington Street, Columbus, Indiana");
        let (id, fallback, _, _) = first(&hits);
        assert_eq!((id, fallback), ("osm:node:19032", false));
        assert!(
            !hit_ids(&hits).contains(&"osm:node:19034"),
            "{:?}",
            hit_ids(&hits)
        );
    }

    #[test]
    fn a_settled_structured_answer_ends_the_query_at_any_limit() {
        let searcher = TextSearcher::open(&*PLACEMENT).expect("searcher");
        for limit in [1, 3, 10] {
            LAST_STRUCTURED.with(|last| last.set(false));
            TEXT_SEARCHES.with(|searches| searches.set(0));
            let hits = searcher
                .search(&TextSearchOptions::new(
                    "5 Washington Street, Columbus, Indiana",
                    limit,
                ))
                .expect("search");
            assert_eq!(
                (
                    hits.first().map(|hit| hit.record.id.as_str()),
                    TEXT_SEARCHES.with(Cell::get),
                    LAST_STRUCTURED.with(Cell::get)
                ),
                (Some("osm:node:19032"), 0, true),
                "limit {limit}"
            );
        }
    }

    static NAMESAKE_TOWN: LazyLock<TempDir> =
        LazyLock::new(|| corpus("search-namesake-town", write_namesake_town));

    fn write_namesake_town(writer: &mut PackFixture) {
        let mut areas = Areas {
            writer,
            names: HashMap::new(),
        };
        let eastmark = areas.polygon(Region, "Eastmark", 19101, [-97.5, 31.0], &[]);
        let prairieland = areas.polygon(Region, "Prairieland", 19102, [-99.5, 41.5], &[]);
        let harrowgate = areas.polygon(
            Locality,
            "Harrowgate",
            19103,
            [-95.37, 29.76],
            &[(Region, eastmark)],
        );
        let namesake = areas.point(
            Neighbourhood,
            "Harrowgate",
            19104,
            [-96.7, 40.8],
            &[(Region, prairieland)],
        );
        let Areas { writer, names } = areas;
        writer.set_context_names(names);
        house(
            writer,
            &at(19105, "6726", "Copper Fern Lane", [-95.37, 29.76]),
            &[(Region, eastmark), (Locality, harrowgate)],
        );
        house(
            writer,
            &at(19106, "6726", "Copper Fern Lane", [-96.7, 40.8]),
            &[(Region, prairieland), (Neighbourhood, namesake)],
        );
    }

    static HOME_AREA: LazyLock<TempDir> =
        LazyLock::new(|| corpus("search-home-area", write_home_area));

    fn write_home_area(writer: &mut PackFixture) {
        let mut areas = Areas {
            writer,
            names: HashMap::new(),
        };
        let highland = areas.polygon(Region, "Utah", 19201, [-111.9, 40.6], &[]);
        let basin_county = areas.polygon(
            District,
            "Basin County",
            19202,
            [-111.92, 40.67],
            &[(Region, highland)],
        );
        let valley_county = areas.polygon(
            District,
            "Valley County",
            19203,
            [-111.66, 40.23],
            &[(Region, highland)],
        );
        let stone_lake_city = areas.polygon(
            Locality,
            "Stone Lake City",
            19204,
            [-111.89, 40.76],
            &[(Region, highland), (District, basin_county)],
        );
        let tellerton = areas.polygon(
            Locality,
            "Tellerton",
            19205,
            [-111.94, 40.66],
            &[(Region, highland), (District, basin_county)],
        );
        let pellham = areas.polygon(
            Locality,
            "Pellham",
            19206,
            [-111.66, 40.23],
            &[(Region, highland), (District, valley_county)],
        );
        let norland = areas.polygon(Region, "Norland", 19220, [-72.6, 42.2], &[]);
        let ashcombe = areas.polygon(
            District,
            "Ashcombe County",
            19221,
            [-72.6, 42.1],
            &[(Region, norland)],
        );
        let in_ashcombe = [(Region, norland), (District, ashcombe)];
        let larkmoor = areas.polygon(Locality, "Larkmoor", 19222, [-72.59, 42.1], &in_ashcombe);
        let west_larkmoor = areas.polygon(
            Locality,
            "West Larkmoor",
            19223,
            [-72.64, 42.11],
            &in_ashcombe,
        );
        let quenby = areas.polygon(Locality, "Quenby", 19224, [-72.62, 42.07], &in_ashcombe);
        let southmark = areas.polygon(Region, "Southmark", 19225, [-83.0, 40.0], &[]);
        let fenwick = areas.polygon(
            District,
            "Fenwick County",
            19226,
            [-83.8, 39.92],
            &[(Region, southmark)],
        );
        let larkmoor_south = areas.polygon(
            Locality,
            "Larkmoor",
            19227,
            [-83.81, 39.92],
            &[(Region, southmark), (District, fenwick)],
        );
        let thornby = areas.polygon(
            District,
            "Thornby County",
            19260,
            [-72.3, 42.4],
            &[(Region, norland)],
        );
        let in_thornby = [(Region, norland), (District, thornby)];
        let brindle = areas.polygon(Locality, "Brindle", 19261, [-72.3, 42.4], &in_thornby);
        let in_fenwick = [(Region, southmark), (District, fenwick)];
        let dunmere = areas.polygon(Locality, "Dunmere", 19262, [-83.7, 39.95], &in_fenwick);
        let harbourton = areas.polygon(
            District,
            "Harbourton",
            19240,
            [-111.5, 41.2],
            &[(Region, highland)],
        );
        let harbourton_core = areas.polygon(
            Locality,
            "Harbourton",
            19241,
            [-111.5, 41.2],
            &[(Region, highland), (District, harbourton)],
        );
        let millbrook = areas.polygon(
            Locality,
            "Millbrook",
            19242,
            [-111.45, 41.25],
            &[(Region, highland), (District, harbourton)],
        );
        let felsland = areas.polygon(Region, "Felsland", 19260, [14.0, 47.0], &[]);
        let ostmark = areas.polygon(Region, "Ostmark", 19261, [16.4, 48.2], &[]);
        let ostmark_town = areas.polygon(
            Locality,
            "Ostmark",
            19262,
            [16.4, 48.2],
            &[(Region, ostmark)],
        );
        let kogelbach = areas.polygon(
            Locality,
            "Kogelbach",
            19263,
            [14.0, 47.0],
            &[(Region, felsland)],
        );
        let Areas { writer, names } = areas;
        writer.set_context_names(names);
        house(
            writer,
            &at(19243, "12", "Quarry Lane", [-111.45, 41.25]),
            &[
                (Region, highland),
                (District, harbourton),
                (Locality, millbrook),
            ],
        );
        for (id, street_name) in [(19244, "Rue du Lac"), (19245, "Rue Duchamp")] {
            house(
                writer,
                &at(id, "1", street_name, [-111.5, 41.2]),
                &[
                    (Region, highland),
                    (District, harbourton),
                    (Locality, harbourton_core),
                ],
            );
        }
        house(
            writer,
            &House {
                locality: Some("LARKMOOR MA 01105"),
                ..at(19263, "30", "Calmwater Lane", [-72.3, 42.4])
            },
            &[(Region, norland), (District, thornby), (Locality, brindle)],
        );
        writer
            .add(&postcode_record("01105", None, [-72.31, 42.41]), None)
            .expect("postcode of the mailing town");
        house(
            writer,
            &at(19264, "30", "Calmwater Lane", [-83.7, 39.95]),
            &[
                (Region, southmark),
                (District, fenwick),
                (Locality, dunmere),
            ],
        );
        writer.set_subdivision_codes(HashMap::from([
            (highland, "US-UT".to_string()),
            (norland, "US-MA".to_string()),
            (southmark, "US-OH".to_string()),
        ]));
        house(
            writer,
            &House {
                locality: Some("TELLERTON CITY"),
                postcode: Some("84123"),
                ..at(19207, "6101", "South Elsie Court", [-111.94, 40.66])
            },
            &[
                (Region, highland),
                (District, basin_county),
                (Locality, tellerton),
            ],
        );
        let in_stone_lake = [
            (Region, highland),
            (District, basin_county),
            (Locality, stone_lake_city),
        ];
        writer
            .add(
                &StreetRecord {
                    geometry: line(-111.89, [40.759, 40.767]),
                    representative_point: [-111.89, 40.763],
                    ..street_at("osm:way:19250", "Fernbrook Road", [-111.89, 40.763])
                }
                .into(),
                chain(&in_stone_lake),
            )
            .expect("fernbrook road");
        for (id, number, at_house) in [
            (19251, "38", [-111.8902, 40.76]),
            (19252, "42", [-111.8902, 40.7604]),
        ] {
            house(
                writer,
                &at(id, number, "Fernbrook Road", at_house),
                &in_stone_lake,
            );
        }
        writer
            .add(
                &InterpolationRecord {
                    geometry: line(-111.88, [40.75, 40.751]),
                    representative_point: [-111.88, 40.7505],
                    ..interpolation("Wren Lane", "odd", [101, 199], 19254)
                }
                .into(),
                chain(&in_stone_lake),
            )
            .expect("wren lane range in the stated town");
        house(
            writer,
            &at(19255, "123", "Wren Brook Drive", [-111.94, 40.661]),
            &[
                (Region, highland),
                (District, basin_county),
                (Locality, tellerton),
            ],
        );
        house(
            writer,
            &at(19264, "11", "Hammerweg", [14.0, 47.0]),
            &[(Region, felsland), (Locality, kogelbach)],
        );
        house(
            writer,
            &at(19265, "5", "Ringweg", [16.4, 48.2]),
            &[(Region, ostmark), (Locality, ostmark_town)],
        );
        house(
            writer,
            &at(19253, "40", "Fernbrook Road", [-111.8902, 40.7652]),
            &[
                (Region, highland),
                (District, basin_county),
                (Locality, tellerton),
            ],
        );
        street(
            writer,
            19228,
            "Main Street",
            [-72.59, 42.1],
            &[
                (Region, norland),
                (District, ashcombe),
                (Locality, larkmoor),
            ],
        );
        writer
            .add(
                &InterpolationRecord {
                    geometry: line(-72.59, [42.1, 42.101]),
                    representative_point: [-72.59, 42.1005],
                    ..interpolation("Main Street", "odd", [101, 199], 19232)
                }
                .into(),
                chain(&[
                    (Region, norland),
                    (District, ashcombe),
                    (Locality, larkmoor),
                ]),
            )
            .expect("main street range in the stated town");
        for (id, town, at_town) in [
            (19229, quenby, [-72.62, 42.07]),
            (19230, west_larkmoor, [-72.64, 42.11]),
        ] {
            house(
                writer,
                &at(id, "123", "Main Street", at_town),
                &[(Region, norland), (District, ashcombe), (Locality, town)],
            );
        }
        house(
            writer,
            &at(19231, "123", "Main Street", [-83.81, 39.92]),
            &[
                (Region, southmark),
                (District, fenwick),
                (Locality, larkmoor_south),
            ],
        );
        house(
            writer,
            &House {
                locality: Some("TELLERTON CITY"),
                postcode: Some("84123"),
                ..at(19211, "6101", "South Elsie Court", [-111.94, 40.66042])
            },
            &[
                (Region, highland),
                (District, basin_county),
                (Locality, tellerton),
            ],
        );
        house(
            writer,
            &at(19208, "6101", "South Elsie Court", [-111.66, 40.23]),
            &[
                (Region, highland),
                (District, valley_county),
                (Locality, pellham),
            ],
        );
        house(
            writer,
            &at(19209, "17", "South Elsie Court", [-111.94, 40.66]),
            &[
                (Region, highland),
                (District, basin_county),
                (Locality, tellerton),
            ],
        );
        street(
            writer,
            19210,
            "South Elsie Avenue",
            [-111.89, 40.76],
            &[
                (Region, highland),
                (District, basin_county),
                (Locality, stone_lake_city),
            ],
        );
    }

    #[test]
    fn a_city_at_district_tier_holds_the_houses_of_its_communities() {
        let searcher = TextSearcher::open(&*HOME_AREA).expect("searcher");
        let hits = ask(&searcher, "12 Quarry Lane, Harbourton");
        assert_eq!(
            hits.first()
                .map(|hit| (hit.record.id.as_str(), hit.fallback, hit.placement)),
            Some(("osm:node:19243", false, Placement::Held)),
        );
    }

    #[test]
    fn a_region_named_inside_a_town_piece_is_the_stated_region() {
        let stated = stated_on(
            &HOME_AREA,
            "11/house_number hammerweg/street kogelbach/locality ostmark/locality",
        );
        let region = stated.region.expect("the region name states the region");
        assert!(
            region.ids.iter().all(|area| area.tier == Tier::Region),
            "{region:?}"
        );
        assert_eq!(region.names, [["ostmark"]]);
        assert_eq!(stated.town.expect("town").names, [["kogelbach"]]);

        let stated = stated_on(
            &HOME_AREA,
            "5/house_number ringweg/street ostmark/locality ostmark/locality",
        );
        assert!(
            stated
                .town
                .is_some_and(|town| town.ids.iter().any(|area| area.tier == Tier::Town)),
            "a town inside its namesake region stays a town"
        );

        let searcher = TextSearcher::open(&*HOME_AREA).expect("searcher");
        let hits = ask(&searcher, "Hammerweg 11, Kogelbach Ostmark");
        assert!(
            hits.iter()
                .all(|hit| hit.record.id != "osm:node:19264" || hit.fallback),
            "{:?}",
            hits.iter()
                .map(|hit| (hit.record.id.as_str(), hit.fallback))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn only_a_reading_that_keeps_the_stated_region_lifts_an_outside_mark() {
        let region = |ids: &[RowIndex]| Stated {
            label: Label::Region,
            names: vec![vec!["northmark".to_string()]],
            ids: ids
                .iter()
                .map(|&id| Area {
                    id,
                    tier: Tier::Region,
                    point: false,
                })
                .collect(),
            known_forms: Vec::new(),
            postal: false,
            unnamed: Vec::new(),
            crowded: Vec::new(),
            adopted: false,
        };
        let stated = [
            StatedPlaces {
                region: Some(region(&[7])),
                ..StatedPlaces::default()
            },
            StatedPlaces {
                region: Some(region(&[7])),
                ..StatedPlaces::default()
            },
            StatedPlaces::default(),
        ];
        let placed = |placement: Placement| TextSearchHit {
            placement,
            ..TextSearchHit::of_record(
                42,
                Summary {
                    id: "osm:node:42".to_string(),
                    ..crate::search::test_corpus::street_summary()
                },
            )
        };
        let mut placed_outside = PlacedOutside::default();
        placed_outside.note(&placed(Placement::Outside), 0);
        assert!(!placed_outside.by_earlier(&placed(Placement::Held), 1, &stated));
        let mut unexplained = placed(Placement::Held);
        unexplained.features.dropped_words = 1;
        assert!(placed_outside.by_earlier(&unexplained, 1, &stated));
        assert!(placed_outside.by_earlier(&placed(Placement::Held), 2, &stated));
        assert!(placed_outside.by_earlier(&placed(Placement::Beside), 2, &stated));
        assert!(!placed_outside.by_earlier(&placed(Placement::Outside), 2, &stated));
    }

    #[test]
    fn a_guess_between_neighbours_never_comes_before_the_house_it_guesses_at() {
        let searcher = TextSearcher::open(&*HOME_AREA).expect("searcher");
        let hits = ask(&searcher, "40 Fernbrook Road, Stone Lake City");
        let placed = hits
            .iter()
            .map(|hit| (hit.record.id.as_str(), hit.fallback))
            .collect::<Vec<_>>();
        assert_eq!(
            placed.first(),
            Some(&("osm:node:19253", false)),
            "{placed:?}"
        );
        assert!(
            !placed
                .iter()
                .any(|(id, _)| id.starts_with("derived:estimate:40:")),
            "{placed:?}"
        );
    }

    #[test]
    fn a_house_whose_written_town_is_the_stated_town_with_its_mailing_line_is_inside() {
        let searcher = TextSearcher::open(&*HOME_AREA).expect("searcher");
        let hits = ask(&searcher, "30 Calmwater Lane, Larkmoor");
        let placed = hits
            .iter()
            .map(|hit| (hit.record.id.as_str(), hit.fallback))
            .collect::<Vec<_>>();
        assert_eq!(
            placed.first(),
            Some(&("osm:node:19263", false)),
            "{placed:?}"
        );
        assert_eq!(
            geocode(&searcher, "30 Calmwater Lane", Some("Larkmoor"), None).as_deref(),
            Some("osm:node:19263")
        );
    }

    #[test]
    fn a_house_on_the_written_street_comes_before_an_estimate_on_another_street_in_the_town() {
        let searcher = TextSearcher::open(&*HOME_AREA).expect("searcher");
        let hits = ask(&searcher, "123 Wren Brook Drive, Stone Lake City");
        let placed = hits
            .iter()
            .map(|hit| (hit.record.id.as_str(), hit.fallback))
            .collect::<Vec<_>>();
        assert_eq!(
            placed.first(),
            Some(&("osm:node:19255", false)),
            "{placed:?}"
        );
    }

    #[tokio::test]
    async fn a_found_house_in_the_county_of_the_stated_town_is_beside_it_and_unmarked() {
        let searcher = TextSearcher::open(&*HOME_AREA).expect("searcher");
        let query = "6101 South Elsie Court, Stone Lake City, UT";
        let hits = ask(&searcher, query);
        let placed = hits
            .iter()
            .map(|hit| (hit.record.id.as_str(), hit.fallback, hit.placement))
            .collect::<Vec<_>>();
        assert_eq!(
            placed.first().copied(),
            Some(("osm:node:19207", false, Placement::Beside)),
            "{placed:?}"
        );
        assert!(
            !placed.iter().any(|(id, _, _)| *id == "osm:node:19211"),
            "one address label is one answer: {placed:?}"
        );
        let options = TextAutocompleteOptions::new(query, 5);
        let request = searcher.request();
        let typed = searcher.typed_places(query, &[], &request).expect("typed");
        let mut suggestions =
            suggest(&searcher, &searcher.places(), &options, &typed).expect("suggest");
        typed.place(&mut suggestions, [0, 0]).expect("place");
        assert_eq!(
            suggestions
                .first()
                .map(|hit| (hit.record.id.as_str(), hit.fallback)),
            Some(("osm:node:19207", false))
        );
        for (id, fallback, _) in &placed[1..] {
            assert!(
                *id != "osm:node:19208" || *fallback,
                "a house in another county is marked: {placed:?}"
            );
            assert!(
                *id != "osm:node:19209" || *fallback,
                "another number in the county is outside: {placed:?}"
            );
        }

        let row = searcher
            .geocode_address(&AddressGeocodeOptions {
                countries: Vec::new(),
                address: "6101 South Elsie Court".to_string(),
                locality: Some("Stone Lake City".to_string()),
                region: Some("UT".to_string()),
                postcode: None,
                limit: 10,
                layer: None,
            })
            .expect("row")
            .expect("answer");
        assert_eq!(
            (row.hit.record.id.as_str(), row.hit.fallback),
            ("osm:node:19207", false)
        );

        let hits = searcher
            .search(&TextSearchOptions::new("123 Main Street, Larkmoor, MA", 10))
            .expect("search");
        let placed = hits
            .iter()
            .map(|hit| (hit.record.id.as_str(), hit.fallback, hit.placement))
            .collect::<Vec<_>>();
        assert_eq!(
            placed.first().map(|(id, fallback, _)| (*id, *fallback)),
            Some(("osm:way:19232:interp:101-199", false)),
            "an estimate inside the stated town comes before a house beside it: {placed:?}"
        );
        assert!(
            matches!(
                placed.get(1),
                Some(&(
                    "osm:node:19229" | "osm:node:19230",
                    false,
                    Placement::Beside
                ))
            ),
            "the house beside the stated town follows, unmarked: {placed:?}"
        );
        assert!(
            !placed.iter().any(|(id, _, _)| *id == "osm:node:19231"),
            "{placed:?}"
        );
    }

    fn stated_on(corpus: &TempDir, text: &str) -> StatedPlaces {
        let searcher = TextSearcher::open(corpus).expect("searcher");
        let reading = Reading {
            plan: reading_plan(&searcher, text),
            pieces: tagged(text),
            text: text.to_string(),
            score: 0.0,
            nesting: PlaceNesting::Unchecked,
        };
        searcher
            .judging()
            .placer()
            .resolve_reading(&reading, &[])
            .expect("resolve")
    }

    #[test]
    fn a_town_keeps_its_id_when_a_neighbourhood_elsewhere_shares_its_name() {
        let pack = pack::Reader::open(&*NAMESAKE_TOWN).expect("pack");
        let town = pack
            .find_by_source_id("osm:relation:19103")
            .unwrap()
            .expect("town");
        let stated = stated_on(
            &NAMESAKE_TOWN,
            "6726/house_number copper/street fern/street lane/street harrowgate/locality",
        );
        let ids = stated.town.expect("town").ids;
        assert!(ids.iter().any(|area| area.id == town), "{ids:?}");
        let stated = stated_on(
            &NAMESAKE_TOWN,
            "6726/house_number copper/street fern/street lane/street harrowgate/locality eastmark/region",
        );
        let ids = stated.town.expect("town").ids;
        assert_eq!(ids.iter().map(|area| area.id).collect::<Vec<_>>(), [town]);

        let searcher = TextSearcher::open(&*NAMESAKE_TOWN).expect("searcher");
        let hits = ask(&searcher, "6726 Copper Fern Lane, Harrowgate, Eastmark");
        let (id, fallback, _, _) = first(&hits);
        assert_eq!((id, fallback), ("osm:node:19105", false));
        let row = searcher
            .geocode_address(&AddressGeocodeOptions {
                countries: Vec::new(),
                address: "6726 Copper Fern Lane".to_string(),
                locality: Some("Harrowgate".to_string()),
                region: Some("Eastmark".to_string()),
                postcode: None,
                limit: 10,
                layer: None,
            })
            .expect("row")
            .expect("answer");
        assert_eq!(row.hit.record.id, "osm:node:19105");
    }

    static TWO_NAMED_COUNTRY: LazyLock<TempDir> = LazyLock::new(|| {
        corpus("search-two-named-country", |writer| {
            let at = [12.5, 41.9];
            let mut country = crate::search::test_corpus::place_record(
                "Velmora",
                "boundary",
                at,
                crate::record::SourceProvenance::osm(ObjectType::Relation, 19901),
            );
            country.alt_names = vec!["瀬波".to_owned()];
            let velmora = writer
                .add(
                    &crate::record::Record::Place(PlaceLayer::Country, country),
                    None,
                )
                .expect("country");
            writer.set_country_codes(
                [(velmora, CountryCode::parse("QV").expect("country code"))].into(),
            );
            writer.set_context_names(
                [(velmora, vec!["Velmora".to_owned(), "瀬波".to_owned()])].into(),
            );
            write_located(
                writer,
                address_record("osm:node:19902", "7", "Amber Lane", None, None),
                at,
                chain(&[(PlaceLayer::Country, velmora)]),
            );
        })
    });

    #[test]
    fn every_name_form_of_a_written_country_states_it() {
        for written in ["velmora", "瀬波", "qv"] {
            let stated = stated_on(
                &TWO_NAMED_COUNTRY,
                &format!("7/house_number amber/street lane/street {written}/country"),
            );
            assert_eq!(
                stated.countries,
                CountryCode::parse("QV").into_iter().collect::<Vec<_>>(),
                "{written}"
            );
        }
    }

    fn stated_by(text: &str) -> StatedPlaces {
        let searcher = placement_text();
        let reading = Reading {
            plan: reading_plan(&searcher, text),
            pieces: tagged(text),
            text: text.to_string(),
            score: 0.0,
            nesting: PlaceNesting::Unchecked,
        };
        searcher
            .judging()
            .placer()
            .resolve_reading(&reading, &[])
            .expect("resolve")
    }

    #[test]
    fn a_code_labelled_country_after_a_town_is_the_region_when_the_country_lacks_the_town() {
        for text in [
            "10/house_number main/street street/street springfield/locality pe/country",
            "springfield/locality pe/country",
        ] {
            let stated = stated_by(text);
            let region = stated.region.expect("region");
            assert_eq!(region.names, [["pe"]], "{text}");
            assert!(!region.ids.is_empty(), "{text}");
            assert!(stated.countries.is_empty(), "{text}");
        }
    }

    #[test]
    fn a_house_an_earlier_reading_places_outside_does_not_settle_through_a_later_one() {
        let hits = ask_placement("100 Main Street, Columbus Iowa");
        assert!(!LAST_STRUCTURED.with(Cell::get));
        assert!(
            hits.iter()
                .all(|hit| hit.record.id != "osm:node:19030" || hit.fallback),
            "{:?}",
            hits.iter()
                .map(|hit| (hit.record.id.as_str(), hit.fallback))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_namesake_house_in_another_state_is_never_unmarked() {
        let hits = ask_placement("100 Main Street, Columbus, Indiana");
        assert!(
            hits.iter()
                .all(|hit| hit.record.id != "osm:node:19030" || hit.fallback),
            "{:?}",
            hits.iter()
                .map(|hit| (hit.record.id.as_str(), hit.fallback))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_shared_code_follows_the_town_and_keeps_both_interpretations_for_namesakes() -> Result<()> {
        use crate::record::PlaceLayer::Country;
        let dir = corpus("code-and-town", |writer| {
            let (here, there) = ([-86.16, 39.77], [72.88, 19.08]);
            let [us, india] = countries(
                writer,
                [
                    ("US", "United States", 8301, here),
                    ("IN", "India", 8302, there),
                ],
            );
            let state = boundary(
                writer,
                Region,
                "Indiana",
                8303,
                here,
                chain(&[(Country, us)]),
            );
            writer.set_subdivision_codes(HashMap::from([(state, "US-IN".to_owned())]));
            for (id, name) in [(8304, "Indianapolis"), (8305, "Riverton")] {
                boundary(
                    writer,
                    Locality,
                    name,
                    id,
                    here,
                    chain(&[(Country, us), (Region, state)]),
                );
            }
            for (id, name) in [(8306, "Mumbai"), (8307, "Riverton")] {
                boundary(
                    writer,
                    Locality,
                    name,
                    id,
                    there,
                    chain(&[(Country, india)]),
                );
            }
        });
        let searcher = TextSearcher::open(&dir)?;
        for (query, expected) in [
            ("Indianapolis IN", Label::Region),
            ("Mumbai IN", Label::Country),
        ] {
            let read = readings(
                &searcher.queries(),
                query,
                &[],
                Parses::All,
                &searcher.request(),
            )?;
            assert_eq!(read.pieces[0][1].label, expected, "{query}");
            assert_eq!(read.nestings[0], PlaceNesting::Nested, "{query}");
        }
        let read = readings(
            &searcher.queries(),
            "Riverton IN",
            &[],
            Parses::All,
            &searcher.request(),
        )?;
        for role in [Label::Country, Label::Region] {
            assert!(
                read.pieces[..read.text_count]
                    .iter()
                    .zip(&read.nestings)
                    .any(|(parts, nesting)| {
                        parts[0].label == Label::Locality
                            && parts[1].label == role
                            && *nesting == PlaceNesting::Nested
                    }),
                "{role:?} {:?}",
                read.pieces
            );
        }
        for typing in [true, false] {
            let read = readings(
                &searcher.queries(),
                "Riverton IN",
                &[],
                Parses::All,
                &searcher.request(),
            )?;
            let (hits, _, _) = searcher
                .place_search(&Request::new(Budget::DEFAULT))
                .coarse_read("Riverton IN", read, &Filters::default(), None, 5, typing)?
                .expect("both namesakes");
            for (id, country, region) in [
                ("osm:relation:8305", None, Some(PartMatch::Matched)),
                ("osm:relation:8307", Some(PartMatch::Matched), None),
            ] {
                let hit = hits.iter().find(|hit| hit.record.id == id).expect("town");
                assert_eq!(
                    (hit.matched.country, hit.matched.region),
                    (country, region),
                    "{id}, typing={typing}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn a_missing_place_extent_does_not_prove_two_places_apart() -> Result<()> {
        let searcher = placement_text();
        let mut places =
            stated_by("10/house_number main/street street/street springfield/locality pe/region");
        let town = places.town.as_mut().expect("town");
        town.ids.truncate(1);
        town.ids[0].id = ask_placement("10 Main Street, Springfield, PE")[0].record_id;
        searcher.judging().placer().keep_nesting(&mut places)?;
        assert_eq!(places.nesting, PlaceNesting::Unchecked);
        Ok(())
    }

    #[test]
    fn places_stated_apart_still_drop_the_namesakes_that_hold_none_of_the_others() -> Result<()> {
        use crate::record::PlaceLayer::{Country, SubRegion};
        let mut wexmoor = Vec::new();
        let dir = corpus("apart-namesake", |writer| {
            let (here, there) = ([-86.16, 39.77], [72.88, 19.08]);
            let [home, abroad] = countries(
                writer,
                [
                    ("US", "United States", 8401, here),
                    ("IN", "India", 8402, there),
                ],
            );
            let region = boundary(
                writer,
                Region,
                "Wexmoor",
                8403,
                here,
                chain(&[(Country, home)]),
            );
            let namesake = boundary(
                writer,
                Region,
                "Wexmoor",
                8404,
                there,
                chain(&[(Country, abroad)]),
            );
            let county = boundary(
                writer,
                SubRegion,
                "Dale County",
                8405,
                here,
                chain(&[(Country, home), (Region, region)]),
            );
            boundary(
                writer,
                Locality,
                "Tarn",
                8406,
                here,
                chain(&[(Country, home), (Region, region)]),
            );
            boundary(
                writer,
                Locality,
                "Holt",
                8407,
                here,
                chain(&[(Country, home), (Region, region), (SubRegion, county)]),
            );
            wexmoor.extend([region, namesake]);
        });
        let searcher = TextSearcher::open(&dir)?.without_structured();
        let placer = searcher.judging();
        let placer = placer.placer();
        let resolve = |text: &str| {
            placer.resolve_reading(
                &Reading {
                    plan: reading_plan(&searcher, text),
                    pieces: tagged(text),
                    text: text.to_string(),
                    score: 0.0,
                    nesting: PlaceNesting::Unchecked,
                },
                &[],
            )
        };
        let mut places =
            resolve("10/house_number main/street street/street holt/locality wexmoor/region")?;
        assert_eq!(places.nesting, PlaceNesting::Unchecked);
        places.detail =
            resolve("10/house_number main/street street/street tarn/locality wexmoor/region")?.town;
        let region = places.region.as_mut().expect("region");
        region.ids.truncate(1);
        region.ids.push(Area {
            id: wexmoor[1],
            ..region.ids[0]
        });
        assert!(places.town.is_some() && places.detail.is_some());
        placer.keep_nesting(&mut places)?;
        assert_eq!(places.nesting, PlaceNesting::Apart);
        let region = places.region.expect("region");
        assert_eq!(
            region.ids.iter().map(|area| area.id).collect::<Vec<_>>(),
            wexmoor[..1]
        );
        Ok(())
    }

    static SHARED_CODE: LazyLock<TempDir> =
        LazyLock::new(|| corpus("search-shared-code", write_shared_code));

    fn write_shared_code(writer: &mut PackFixture) {
        use crate::record::PlaceLayer::{Country, Locality, Region};

        let (here, there) = ([-122.08, 37.42], [-113.6, 49.13]);
        let [us, canada] = countries(
            writer,
            [
                ("US", "United States", 8101, here),
                ("CA", "Canada", 8102, there),
            ],
        );
        let california = boundary(
            writer,
            Region,
            "California",
            8103,
            here,
            chain(&[(Country, us)]),
        );
        let alberta = boundary(
            writer,
            Region,
            "Alberta",
            8104,
            there,
            chain(&[(Country, canada)]),
        );
        let mountain_view_us = boundary(
            writer,
            Locality,
            "Mountain View",
            8105,
            here,
            chain(&[(Country, us), (Region, california)]),
        );
        let mountain_view_ca = place(
            writer,
            Locality,
            "Mountain View",
            ObjectType::Node,
            8106,
            there,
            chain(&[(Country, canada), (Region, alberta)]),
        );
        writer.set_context_names(
            [
                (us, "United States"),
                (canada, "Canada"),
                (california, "California"),
                (alberta, "Alberta"),
                (mountain_view_us, "Mountain View"),
                (mountain_view_ca, "Mountain View"),
            ]
            .into_iter()
            .map(|(id, name)| (id, vec![name.to_string()]))
            .collect(),
        );
        writer.set_subdivision_codes(HashMap::from([
            (california, "US-CA".to_string()),
            (alberta, "CA-AB".to_string()),
        ]));
        let mut address = located(
            address_record("osm:node:8110", "1600", "Amphitheatre Parkway", None, None),
            here,
        );
        address.address.region = Some("CA".to_string());
        writer
            .add(
                &address.into(),
                chain(&[
                    (Country, us),
                    (Region, california),
                    (Locality, mountain_view_us),
                ]),
            )
            .expect("address");
        let mut elsewhere = located(
            address_record("osm:node:8111", "1600", "Amphitheatre Parkway", None, None),
            [-114.07, 51.05],
        );
        elsewhere.address.region = Some("AB".to_string());
        writer
            .add(
                &elsewhere.into(),
                chain(&[(Country, canada), (Region, alberta)]),
            )
            .expect("address elsewhere");
    }

    #[test]
    fn adjacent_region_labels_keep_the_place_after_the_comma() {
        let searcher = TextSearcher::open(&*SHARED_CODE).expect("searcher");
        let plan = QueryPlan::from_tagged(&tagged("1600/house_number amphitheatre/street parkway/street mountain/region view/region alberta/region"), &[], &[false,false,false,false,false,true], &[], |word| searcher.describes_street(word)).expect("plan");
        let places = searcher
            .judging()
            .placer()
            .resolve(&plan, &[])
            .expect("resolve");
        assert!(places.region.is_some_and(|r| r.named("alberta")));
        assert!(places.town.is_some_and(|r| r.named("mountain view")));
    }

    #[test]
    fn a_town_read_with_a_region_code_keeps_the_namesake_in_that_region() {
        let searcher = TextSearcher::open(&*SHARED_CODE).expect("searcher");
        let text = "mountain/locality view/locality ca/region";
        for typing in [false, true] {
            let read = Readings {
                plans: vec![reading_plan(&searcher, text)],
                scores: vec![0.0],
                pieces: vec![tagged(text)],
                nestings: vec![PlaceNesting::Nested],
                explanation: None,
                text_count: 1,
            };
            let (hits, _, _) = searcher
                .place_search(&Request::new(Budget::DEFAULT))
                .coarse_read(
                    "mountain view ca",
                    read,
                    &Filters::default(),
                    None,
                    5,
                    typing,
                )
                .expect("search")
                .expect("town");
            assert_eq!(hits[0].record.id, "osm:relation:8105");
            assert!(!hits[0].fallback);
        }
    }

    #[test]
    fn an_answer_in_the_stated_region_leads_and_a_namesake_elsewhere_is_marked() {
        let searcher = TextSearcher::open(&*SHARED_CODE).expect("searcher");
        let hits = searcher
            .search(&TextSearchOptions::new(
                "1600 Amphitheatre Parkway, Mountain View, CA",
                5,
            ))
            .expect("search");
        let first = hits.first().expect("an answer");
        assert_eq!(
            (
                first.record.id.as_str(),
                first.fallback,
                first.matched.region,
                first.matched.country
            ),
            ("osm:node:8110", false, Some(PartMatch::Matched), None)
        );
        assert!(
            hits.iter()
                .all(|hit| hit.record.id != "osm:node:8111" || hit.fallback),
            "{:?}",
            hit_ids(&hits)
        );
    }

    fn ask_row(address: &str, locality: &str, region: &str) -> Option<TextSearchHit> {
        TextSearcher::open(&*PLACEMENT)
            .expect("searcher")
            .geocode_address(&AddressGeocodeOptions {
                countries: Vec::new(),
                address: address.to_string(),
                locality: Some(locality.to_string()),
                region: Some(region.to_string()),
                postcode: None,
                limit: 10,
                layer: None,
            })
            .expect("geocode")
            .map(|found| found.hit)
    }

    #[test]
    fn a_row_with_a_stated_region_refuses_a_house_elsewhere() {
        let hit = ask_row("100 Main Street", "Columbus", "IN").expect("an answer");
        assert_eq!(
            (hit.record.id.as_str(), hit.fallback),
            ("osm:relation:19021", true)
        );
    }

    #[test]
    fn a_code_labelled_country_after_a_town_stays_the_country_when_the_country_holds_the_town() {
        let stated =
            stated_by("1/house_number king/street street/street toronto/locality ca/country");
        assert!(stated.region.is_none());
        assert_eq!(
            stated.countries,
            CountryCode::parse("CA").into_iter().collect::<Vec<_>>()
        );
    }

    async fn suggested(query: &str) -> Vec<(String, bool)> {
        suggested_on(&PLACEMENT, query).await
    }

    async fn suggested_on(corpus: &TempDir, query: &str) -> Vec<(String, bool)> {
        let router = crate::runtime::build_router(
            crate::http::server::router_tests::state_for(corpus, true),
            None,
            None,
        );
        let uri = format!(
            "/autocomplete?q={}",
            query.replace(' ', "%20").replace(',', "%2C")
        );
        let request = axum::http::Request::get(uri)
            .body(axum::body::Body::empty())
            .expect("request");
        let found = crate::http::test_reply::send(&router, request).await.json();
        found["features"]
            .as_array()
            .expect("features")
            .iter()
            .map(|feature| {
                let properties = &feature["properties"];
                (
                    properties["id"].as_str().expect("id").to_string(),
                    properties["fallback"].as_bool().unwrap_or(false),
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn autocomplete_places_a_complete_address_like_geocode() {
        let found = suggested("100 Main Street, Columbus, Indiana").await;
        assert!(
            !found.iter().any(|(id, _)| id == "osm:node:19031"),
            "{found:?}"
        );
        let outside_indiana = [
            "osm:node:19030",
            "osm:node:19034",
            "osm:node:19035",
            "osm:node:19095",
        ];
        for (id, fallback) in &found {
            assert!(
                *fallback || !outside_indiana.contains(&id.as_str()),
                "{id} lies outside Indiana: {found:?}"
            );
        }
        assert!(
            found.windows(2).all(|pair| pair[0].1 <= pair[1].1),
            "an outside suggestion comes first: {found:?}"
        );
    }

    #[tokio::test]
    async fn a_complete_address_in_another_state_completes_as_a_marked_fallback() {
        let found = suggested("100 Main Street, Columbus, Indiana").await;
        assert!(
            found.contains(&("osm:node:19030".to_string(), true)),
            "{found:?}"
        );
    }

    #[test]
    fn a_row_and_a_query_judge_a_town_alike() {
        let row = ask_row("5 Washington Street", "Columbus", "Indiana").expect("an answer");
        let query = ask_placement("5 Washington Street, Columbus, Indiana");
        let query = query.first().expect("an answer");
        assert_eq!(
            (row.record.id.as_str(), row.fallback, row.matched),
            (query.record.id.as_str(), query.fallback, query.matched)
        );
        assert_eq!(
            (row.record.id.as_str(), row.fallback),
            ("osm:node:19032", false)
        );
    }

    #[test]
    fn a_town_still_being_typed_never_picks_a_single_address() {
        let searcher = placement_text();
        let typed = TextSearchOptions::new("100 Main Street, Colu", 5);
        let request = searcher.request();
        let places = searcher
            .typed_places(&typed.query, &typed.countries, &request)
            .expect("typed places");
        let completed = searcher
            .complete_address(&typed, &places)
            .expect("complete");
        assert_eq!(
            completed,
            searcher
                .autocomplete_address(&typed, false, &places)
                .expect("autocomplete address")
        );
    }

    #[tokio::test]
    async fn a_town_still_being_typed_holds_by_prefix() {
        let found = suggested("100 Main Street, Colu").await;
        let in_columbus = ["osm:node:19030", "osm:node:19032", "osm:node:19034"];
        assert!(
            found
                .first()
                .is_some_and(|(id, _)| in_columbus.contains(&id.as_str())),
            "{found:?}"
        );
        assert!(
            found
                .iter()
                .skip_while(|(id, _)| in_columbus.contains(&id.as_str()))
                .all(|(id, _)| !in_columbus.contains(&id.as_str())),
            "a suggestion in Columbus comes after another: {found:?}"
        );
        assert!(found.iter().all(|(_, fallback)| !fallback), "{found:?}");
    }

    #[test]
    fn an_answer_matching_every_word_comes_first() {
        let hits = ask(&placement_text(), "3 Dorpsstraat, Oosterhout, Gelderland");
        let hit = hits.first().expect("an answer");
        assert_eq!(hit.record.id, "osm:node:19010");
    }

    #[test]
    fn a_spelling_of_the_street_in_the_stated_town_wins() {
        let hits = ask(&placement_text(), "Plaza Cataluña 1, Barcelona");
        assert_eq!(first(&hits).0, "osm:node:19122");
    }

    #[test]
    fn the_ranker_orders_only_what_comes_before_it_leaves_equal() {
        let query = "5 Washington Street, Columbus, Indiana";
        let mut searcher = placement_text();
        let (_, pool) = searcher
            .search_pool(&TextSearchOptions::new(query, 5))
            .expect("pool");
        let rows = pool
            .iter()
            .filter(|hit| ["osm:node:19032", "osm:way:19036"].contains(&hit.record.id.as_str()))
            .map(|hit| (rank::inputs(hit), hit.record.id == "osm:way:19036"))
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), 2, "{:?}", hit_ids(&pool));
        let ranker = Ranker::fit(&vec![rank::Query { hits: rows.clone() }; 50]);
        let score = |street: bool| {
            rows.iter()
                .find(|(_, is_street)| *is_street == street)
                .map(|(inputs, _)| ranker.score_inputs(inputs))
                .expect("a row")
        };
        assert!(score(true) > score(false));
        searcher.set_ranker(Some(ranker));
        assert_eq!(first(&ask(&searcher, query)).0, "osm:node:19032");
    }

    static PLANET_RULES: LazyLock<TempDir> =
        LazyLock::new(|| corpus("search-planet-rules", write_planet_rules));

    fn write_planet_rules(writer: &mut PackFixture) {
        use crate::search::test_corpus::postcode_record;

        let mut areas = Areas {
            writer,
            names: HashMap::new(),
        };
        let region = areas.polygon(Region, "Wexmoor", 19501, [40.0, -30.0], &[]);
        let harlby_area = areas.polygon(
            District,
            "Harlby",
            19502,
            [40.2, -30.2],
            &[(Region, region)],
        );
        let harlby = areas.polygon(
            Locality,
            "Harlby",
            19503,
            [40.1, -30.1],
            &[(Region, region), (District, harlby_area)],
        );
        let lunden = areas.polygon(
            Neighbourhood,
            "Lunden",
            19504,
            [40.3, -30.3],
            &[
                (Region, region),
                (District, harlby_area),
                (Locality, harlby),
            ],
        );
        let velmora = areas.polygon(
            Locality,
            "Velmora",
            19510,
            [41.0, -30.0],
            &[(Region, region)],
        );
        let brisk = areas.polygon(
            Neighbourhood,
            "Brisk Hollow",
            19511,
            [41.01, -30.01],
            &[(Region, region), (Locality, velmora)],
        );
        areas.point(
            Neighbourhood,
            "Tarnby",
            19512,
            [41.05, -30.05],
            &[(Region, region), (Locality, velmora)],
        );
        let mossgate = areas.polygon(
            Neighbourhood,
            "Mossgate",
            19513,
            [41.08, -30.08],
            &[(Region, region), (Locality, velmora)],
        );
        let brennick = areas.polygon(
            Locality,
            "Brennick",
            19520,
            [42.0, -30.0],
            &[(Region, region)],
        );
        let far = areas.polygon(Region, "Dunmark", 19523, [43.0, -30.0], &[]);
        let namesake = areas.polygon(Locality, "Brennick", 19521, [43.0, -30.0], &[(Region, far)]);
        let calderby = areas.polygon(
            Locality,
            "Calderby",
            19530,
            [44.0, -30.0],
            &[(Region, region)],
        );
        let pellham = areas.polygon(
            Locality,
            "Pellham",
            19531,
            [45.0, -30.0],
            &[(Region, region)],
        );
        areas.polygon(
            Neighbourhood,
            "Kunthof",
            19524,
            [43.0, -30.0],
            &[(Region, far), (Locality, namesake)],
        );
        let merle = areas.polygon(Locality, "Merle", 19540, [46.0, -30.0], &[(Region, region)]);
        let ostervik = areas.polygon(
            Locality,
            "Ostervik",
            19553,
            [50.1, -30.1],
            &[(Region, region)],
        );
        areas.writer.set_extents(vec![(
            ostervik,
            crate::geo::Extent::from_sides([500_000_000, -302_000_000, 502_000_000, -300_000_000]),
        )]);
        let Areas { writer, names } = areas;
        writer.set_context_names(names);
        house(
            writer,
            &House {
                locality: Some("Lunden"),
                ..at(19505, "15", "Norvale Road", [40.3, -30.3])
            },
            &[
                (Region, region),
                (District, harlby_area),
                (Locality, harlby),
                (Neighbourhood, lunden),
            ],
        );
        let mut own = address_record("osm:node:19506", "15", "Norvale Road", Some("Harlby"), None);
        own.address.unit = Some("B".to_string());
        write_located(
            writer,
            own,
            [40.1, -30.1],
            chain(&[
                (Region, region),
                (District, harlby_area),
                (Locality, harlby),
            ]),
        );
        house(
            writer,
            &at(19514, "12", "Quill Lane", [41.01, -30.01]),
            &[
                (Region, region),
                (Locality, velmora),
                (Neighbourhood, brisk),
            ],
        );
        house(
            writer,
            &at(19515, "3", "Ember Row", [41.08, -30.08]),
            &[
                (Region, region),
                (Locality, velmora),
                (Neighbourhood, mossgate),
            ],
        );
        writer
            .add(
                &postcode_record("4471", None, [42.0, -30.0]),
                chain(&[(Region, region), (Locality, brennick)]),
            )
            .expect("postcode");
        street(
            writer,
            19522,
            "Brennick Road",
            [43.0, -30.0],
            &[(Region, far), (Locality, namesake)],
        );
        for (postcode, at) in [
            ("6120", [44.0, -30.0]),
            ("7390", [44.5, -30.5]),
            ("8455", [44.52, -30.52]),
        ] {
            writer
                .add(&postcode_record(postcode, None, at), None)
                .expect("postcode");
        }
        for (id, street, postcode, point) in [
            (19533, "Tarrow Close", "7390", [44.5, -30.5]),
            (19534, "Tarrow Lane", "6120", [44.0, -30.0]),
        ] {
            house(
                writer,
                &House {
                    locality: Some("Calderby"),
                    postcode: Some(postcode),
                    ..at(id, "8", street, point)
                },
                &[(Region, region), (Locality, calderby)],
            );
        }
        for (id, street, postcode, point) in [
            (19680, "Route de Fontaines", Some("7390"), [44.5, -30.5]),
            (19681, "Ruelle de Fontaines", None, [44.39, -30.5]),
        ] {
            house(
                writer,
                &House {
                    locality: Some("Calderby"),
                    postcode,
                    ..at(id, "5", street, point)
                },
                &[(Region, region), (Locality, calderby)],
            );
        }
        for (id, street, point) in [
            (19557, "Tollan Squar", [50.05, -30.05]),
            (19558, "Ostervik", [50.06, -30.06]),
        ] {
            house(
                writer,
                &House {
                    locality: Some("Ostervik"),
                    ..at(id, "9", street, point)
                },
                &[(Region, region), (Locality, ostervik)],
            );
        }
        for (id, street, town, parents, point) in [
            (19541, "Rue du Gue", "Merle", merle, [46.0, -30.0]),
            (19542, "Rue du Merle", "Calderby", calderby, [44.1, -30.1]),
            (19543, "Rue du Merle", "Pellham", pellham, [45.1, -30.1]),
        ] {
            house(
                writer,
                &House {
                    locality: Some(town),
                    ..at(id, "4", street, point)
                },
                &[(Region, region), (Locality, parents)],
            );
        }
        house(
            writer,
            &House {
                locality: Some("Calderby"),
                ..at(19544, "7", "Oberer Kalmweg", [44.2, -30.2])
            },
            &[(Region, region), (Locality, calderby)],
        );
        house(
            writer,
            &House {
                locality: Some("Calderby"),
                ..at(19545, "9", "Kalmweg", [44.21, -30.21])
            },
            &[(Region, region), (Locality, calderby)],
        );
        house(
            writer,
            &at(19525, "7", "Brennick Road", [43.0, -30.0]),
            &[(Region, far), (Locality, namesake)],
        );
        street(
            writer,
            19532,
            "Gallery Lane",
            [45.0, -30.0],
            &[(Region, region), (Locality, pellham)],
        );
    }

    fn ask_rules(query: &str) -> Vec<TextSearchHit> {
        ask(
            &TextSearcher::open(&*PLANET_RULES)
                .expect("searcher")
                .without_structured(),
            query,
        )
    }

    fn row_on_rules(address: &str, locality: &str) -> Option<TextSearchHit> {
        TextSearcher::open(&*PLANET_RULES)
            .expect("searcher")
            .geocode_address(&AddressGeocodeOptions {
                countries: Vec::new(),
                address: address.to_string(),
                locality: Some(locality.to_string()),
                region: None,
                postcode: None,
                limit: 10,
                layer: None,
            })
            .expect("geocode")
            .map(|found| found.hit)
    }

    #[test]
    fn a_house_in_the_written_town_comes_before_one_in_a_wider_area_of_that_name() {
        let hits = ask_rules("15 Norvale Road, Harlby");
        assert_eq!(first(&hits).0, "osm:node:19506", "{:?}", hit_ids(&hits));
        let row = row_on_rules("15 Norvale Road", "Harlby").expect("an answer");
        assert_eq!(row.record.id, "osm:node:19506");
    }

    #[test]
    fn a_detail_the_pack_cannot_place_in_the_town_keeps_the_house() {
        let row = row_on_rules("12 Quill Lane, Tarnby", "Velmora").expect("an answer");
        assert_eq!(
            (row.record.id.as_str(), row.fallback),
            ("osm:node:19514", false)
        );
    }

    fn rank_readings(texts: &[&str]) -> Vec<TextSearchHit> {
        let searcher = TextSearcher::open(&*PLANET_RULES)
            .expect("searcher")
            .without_structured();
        let readings = texts
            .iter()
            .map(|text| Reading {
                plan: reading_plan(&searcher, text),
                pieces: tagged(text),
                text: (*text).to_string(),
                score: 0.0,
                nesting: PlaceNesting::Unchecked,
            })
            .collect::<Vec<_>>();
        let stated = searcher
            .judging()
            .placer()
            .resolve_readings(&readings, &[])
            .expect("resolve");
        let query_words = QueryWords::new(&readings[0].plan.text());
        let search = Search {
            query_words: &query_words,
            filters: Filters::default(),
            focus: None,
            limit: 5,
        };
        let session = Request::new(Budget::DEFAULT);
        let mut pool = Pool {
            candidates: Vec::new(),
        };
        for index in (0..readings.len()).rev() {
            searcher
                .gather(
                    &readings,
                    &stated,
                    index..index + 1,
                    &search,
                    &session,
                    &mut |_| Ok(true),
                    &mut pool,
                )
                .expect("gather");
        }
        let numbered = readings
            .iter()
            .find(|reading| reading.plan.house_number.is_some())
            .map(|reading| &reading.plan);
        searcher
            .rank_pool(pool, &readings, &stated, numbered, None, &session, 5)
            .expect("rank")
            .into_iter()
            .map(|ranked| ranked.hit)
            .collect()
    }

    #[test]
    fn a_postcode_the_top_reading_matches_comes_before_a_weaker_reading_street_guess() {
        let hits = rank_readings(&[
            "4471/postcode brennick/locality",
            "4471/house_number brennick/street road/street",
        ]);
        let first = hits.first().expect("an answer");
        assert_eq!(first.record.layer, "postcode", "{:?}", hit_ids(&hits));
    }

    #[test]
    fn a_house_a_lower_reading_confirms_comes_before_the_top_reading_places() {
        let hits = rank_readings(&[
            "velmora/locality",
            "12/house_number quill/street lane/street velmora/locality",
        ]);
        assert_eq!(first(&hits).0, "osm:node:19514", "{:?}", hit_ids(&hits));
    }

    #[test]
    fn every_reading_whose_places_nest_judges_a_name_and_none_other() {
        let searcher = TextSearcher::open(&*PLANET_RULES)
            .expect("searcher")
            .without_structured();
        let read = |text: &str, nesting: PlaceNesting| Reading {
            plan: reading_plan(&searcher, text),
            pieces: tagged(text),
            text: text.to_string(),
            score: 0.0,
            nesting,
        };
        let mut readings = vec![
            read("brennick/other", PlaceNesting::Unchecked),
            read("brennick/locality wexmoor/region", PlaceNesting::Nested),
            read("brennick/locality dunmark/region", PlaceNesting::Nested),
        ];
        let stated = searcher
            .judging()
            .placer()
            .resolve_readings(&readings, &[])
            .expect("resolve");
        let judged = |readings: &[Reading]| {
            crate::search::text_search::judging_readings(readings, &stated)
                .into_iter()
                .filter_map(|judging| stated.iter().position(|each| std::ptr::eq(judging, each)))
                .collect::<Vec<_>>()
        };
        assert_eq!(judged(&readings), [1, 2]);
        for reading in &mut readings {
            reading.nesting = PlaceNesting::Unchecked;
        }
        assert_eq!(judged(&readings), [0]);
    }

    #[test]
    fn a_named_street_in_a_namesake_town_elsewhere_is_marked_and_follows_the_stated_town() {
        let hits = ask_rules("Brennick Road, Brennick, Wexmoor");
        let at = |id: &str| hits.iter().position(|hit| hit.record.id == id);
        let street = at("osm:way:19522");
        assert!(
            street.is_none_or(|street| hits[street].fallback
                && at("osm:relation:19520").is_some_and(|town| town < street)),
            "{:?}",
            hits.iter()
                .map(|hit| (hit.record.id.as_str(), hit.fallback))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_numbered_street_in_a_namesake_town_elsewhere_follows_the_stated_town_and_a_found_house_leads()
     {
        let trail = |hits: &[TextSearchHit]| {
            hits.iter()
                .map(|hit| (hit.record.id.clone(), hit.fallback))
                .collect::<Vec<_>>()
        };
        let hits = ask_rules("40 Brennick Road, Brennick, Wexmoor");
        let at = |id: &str| hits.iter().position(|hit| hit.record.id == id);
        assert_eq!(at("osm:relation:19520"), Some(0), "{:?}", trail(&hits));
        assert!(
            hits[1..].iter().all(|hit| hit.fallback),
            "{:?}",
            trail(&hits)
        );
        let hits = ask_rules("7 Brennick Road, Brennick, Wexmoor");
        let at = |id: &str| hits.iter().position(|hit| hit.record.id == id);
        assert_eq!(at("osm:node:19525"), Some(0), "{:?}", trail(&hits));
        assert!(hits[0].fallback, "{:?}", trail(&hits));
        assert!(at("osm:relation:19520").is_some(), "{:?}", trail(&hits));
    }

    #[test]
    fn the_written_town_comes_before_places_elsewhere_when_nothing_lies_inside() {
        let hits = ask_rules("Kunsthof Calderby");
        assert_eq!(first(&hits).0, "osm:relation:19530", "{:?}", hit_ids(&hits));
    }

    #[test]
    fn a_house_the_written_town_holds_comes_before_another_street_that_only_agrees_on_the_postcode()
    {
        let with_town = rank_readings(&[
            "8/house_number tarrow/street lane/street 7390/postcode calderby/locality",
        ]);
        assert_eq!(
            first(&with_town).0,
            "osm:node:19534",
            "{:?}",
            hit_ids(&with_town)
        );
        let hits = ask_rules("8 Tarrow Lane, 7390 Calderby");
        assert_eq!(first(&hits).0, "osm:node:19534", "{:?}", hit_ids(&hits));
        let row = TextSearcher::open(&*PLANET_RULES)
            .expect("searcher")
            .geocode_address(&AddressGeocodeOptions {
                countries: Vec::new(),
                address: "8 Tarrow Lane".to_string(),
                locality: Some("Calderby".to_string()),
                region: None,
                postcode: Some("7390".to_string()),
                limit: 10,
                layer: None,
            })
            .expect("geocode")
            .expect("an answer");
        assert_eq!(row.hit.record.id, "osm:node:19534");
    }

    #[test]
    fn a_missing_postcode_does_not_contradict_the_written_street() {
        let hits = rank_readings(&[
            "5/house_number ruelle/street de/street fontaines/street 7390/postcode",
        ]);
        assert_eq!(first(&hits).0, "osm:node:19681", "{:?}", hit_ids(&hits));
    }

    #[test]
    fn a_house_outside_the_only_written_place_stays_behind_one_inside_it() {
        let hits = rank_readings(&["8/house_number tarrow/street lane/street 7390/postcode"]);
        assert_eq!(first(&hits).0, "osm:node:19533", "{:?}", hit_ids(&hits));
    }

    #[test]
    fn a_misspelt_street_type_keeps_the_house_before_another_street_with_its_number() {
        let hits = rank_readings(&[
            "9/house_number tollan/street sq/street ostervik/locality",
            "9/house_number ostervik/street",
        ]);
        assert_eq!(first(&hits).0, "osm:node:19557", "{:?}", hit_ids(&hits));
    }

    fn settles_in_structured_stage(texts: &[&str]) -> bool {
        let searcher = TextSearcher::open(&*PLANET_RULES).expect("searcher");
        let readings = texts
            .iter()
            .map(|text| Reading {
                plan: reading_plan(&searcher, text),
                pieces: tagged(text),
                text: (*text).to_string(),
                score: 0.0,
                nesting: PlaceNesting::Unchecked,
            })
            .collect::<Vec<_>>();
        let stated = searcher
            .judging()
            .placer()
            .resolve_readings(&readings, &[])
            .expect("resolve");
        let query_words = QueryWords::new(&readings[0].plan.text());
        let search = Search {
            query_words: &query_words,
            filters: Filters::default(),
            focus: None,
            limit: 5,
        };
        let request = Request::new(Budget::DEFAULT);
        let structured = searcher.structured.as_ref().expect("structured index");
        let mut pool = Pool {
            candidates: Vec::new(),
        };
        searcher
            .structured_search()
            .structured_stage(
                &StructuredContext {
                    structured: Some(structured),
                    readings: &readings,
                    stated: &stated,
                    search: &search,
                    request: &request,
                    from: 0,
                },
                &mut pool,
                &mut Vec::new(),
            )
            .expect("structured stage")
    }

    #[test]
    fn a_lower_reading_never_settles_before_the_top_reading_is_searched() {
        assert!(!settles_in_structured_stage(&[
            "4/house_number rue/street du/street gue/street merle/street",
            "4/house_number rue/street du/street gue/street merle/locality",
        ]));
        assert!(settles_in_structured_stage(&[
            "4/house_number rue/street du/street gue/street merle/locality",
        ]));
    }

    #[test]
    fn a_street_with_an_unwritten_qualifier_does_not_settle() {
        assert!(!settles_in_structured_stage(&[
            "7/house_number kalmweg/street calderby/locality",
        ]));
        assert!(settles_in_structured_stage(&[
            "7/house_number oberer/street kalmweg/street calderby/locality",
        ]));
    }

    static TOWN_IN_ITS_REGION: LazyLock<TempDir> =
        LazyLock::new(|| corpus("search-town-in-its-region", write_town_in_its_region));

    fn write_town_in_its_region(writer: &mut PackFixture) {
        let mut areas = Areas {
            writer,
            names: HashMap::new(),
        };
        let region = areas.polygon(Region, "Marrowdale", 19601, [50.0, -20.0], &[]);
        let county = areas.polygon(
            District,
            "Wendle Vale",
            19605,
            [50.1, -20.1],
            &[(Region, region)],
        );
        let city = areas.polygon(
            Locality,
            "Marrowdale",
            19602,
            [50.1, -20.1],
            &[(Region, region), (District, county)],
        );
        let far = areas.polygon(Region, "Tessmark", 19603, [60.0, -20.0], &[]);
        areas.point(
            Locality,
            "Marrowdale",
            19604,
            [60.1, -20.1],
            &[(Region, far)],
        );
        let names = [
            "Orlin", "Pask", "Quenby", "Rothe", "Sallow", "Tamber", "Ulden", "Varrow", "Wenlock",
            "Yarden", "Zell", "Abbering", "Brede", "Corvin", "Dunholt", "Elsby", "Fennick",
            "Garrow", "Holm", "Ivers",
        ];
        let towns = (0_i32..)
            .zip(names)
            .map(|(at, name)| {
                let point = [50.5 + f64::from(at) * 0.01, -20.5];
                let town = areas.polygon(
                    Locality,
                    name,
                    19610 + i64::from(at),
                    point,
                    &[(Region, region)],
                );
                (at, name, town, point)
            })
            .collect::<Vec<_>>();
        let Areas { writer, names } = areas;
        writer.set_context_names(names);
        writer.set_extents(vec![(
            city,
            crate::geo::Extent::from_sides([500_500_000, -201_500_000, 501_500_000, -200_500_000]),
        )]);
        for (at, name, town, point) in towns {
            house(
                writer,
                &House {
                    locality: Some(name),
                    ..at_house(19640 + i64::from(at), point)
                },
                &[(Region, region), (Locality, town)],
            );
        }
        house(
            writer,
            &House {
                locality: Some("Marrowdale"),
                ..at_house(19699, [50.1, -20.1])
            },
            &[(Region, region), (District, county), (Locality, city)],
        );
    }

    fn at_house(id: i64, point: [f64; 2]) -> House<'static> {
        at(id, "1", "Larkspur Square", point)
    }

    #[test]
    fn a_house_in_another_town_of_the_region_named_like_the_town_never_matches_the_town() {
        let searcher = TextSearcher::open(&*TOWN_IN_ITS_REGION)
            .expect("searcher")
            .without_structured();
        let hits = ask(&searcher, "1 Larkspur Square, Marrowdale");
        let matched = hits
            .iter()
            .filter(|hit| hit.record.id != "osm:node:19699")
            .filter(|hit| hit.matched.locality == Some(PartMatch::Matched))
            .map(|hit| hit.record.id.as_str())
            .collect::<Vec<_>>();
        assert!(matched.is_empty(), "{matched:?}");
    }

    static WRITTEN_CONTAINER: LazyLock<TempDir> =
        LazyLock::new(|| corpus("search-written-container", write_written_container));

    fn write_written_container(writer: &mut PackFixture) {
        use crate::record::PlaceLayer::Country;

        let (inside, far) = ([30.0, 10.0], [35.0, 15.0]);
        let [zembla, quandar] = countries(
            writer,
            [
                ("ZB", "Zembla", 19701, far),
                ("QQ", "Quandar", 19702, inside),
            ],
        );
        let mut areas = Areas {
            writer,
            names: HashMap::new(),
        };
        let quell = areas.polygon(Region, "Quell", 19703, inside, &[(Country, quandar)]);
        let zorbia = areas.polygon(Region, "Zorbia", 19704, [30.5, 10.5], &[(Country, quandar)]);
        let harrowby = areas.polygon(
            Locality,
            "Harrowby",
            19705,
            [30.1, 10.1],
            &[(Country, quandar), (Region, quell)],
        );
        let pellow = areas.polygon(
            Locality,
            "Pellow",
            19708,
            [30.3, 10.3],
            &[(Country, quandar), (Region, quell)],
        );
        let dunmere = areas.polygon(
            Locality,
            "Dunmere",
            19706,
            [30.6, 10.6],
            &[(Country, quandar), (Region, zorbia)],
        );
        areas.point(Locality, "Quell", 19707, far, &[(Country, zembla)]);
        let Areas { writer, mut names } = areas;
        names.insert(zembla, vec!["Zembla".to_string()]);
        names.insert(quandar, vec!["Quandar".to_string()]);
        writer.set_context_names(names);
        writer.set_subdivision_codes(HashMap::from([
            (quell, "QQ-QL".to_string()),
            (zorbia, "QQ-ZB".to_string()),
        ]));
        house(
            writer,
            &House {
                locality: Some("Harrowby"),
                ..at(19710, "5", "Fenn Road", [30.1, 10.1])
            },
            &[(Country, quandar), (Region, quell), (Locality, harrowby)],
        );
        house(
            writer,
            &House {
                locality: Some("Dunmere"),
                ..at(19711, "9", "Moss Lane", [30.6, 10.6])
            },
            &[(Country, quandar), (Region, zorbia), (Locality, dunmere)],
        );
        street(
            writer,
            19712,
            "Skyline Drive",
            [30.3, 10.3],
            &[(Country, quandar), (Region, quell), (Locality, pellow)],
        );
    }

    #[test]
    fn a_name_written_after_a_town_it_encloses_is_the_container_and_not_its_namesake_towns() {
        for text in [
            "5/house_number fenn/street road/street harrowby/locality quell/locality",
            "9/house_number moss/street lane/street dunmere/locality zb/locality",
        ] {
            let stated = stated_on(&WRITTEN_CONTAINER, text);
            let region = [&stated.region, &stated.town, &stated.detail]
                .into_iter()
                .flatten()
                .any(|place| place.ids.iter().any(|area| area.tier == Tier::Region));
            assert!(region, "{text} {stated:?}");
        }
        let searcher = TextSearcher::open(&*WRITTEN_CONTAINER)
            .expect("searcher")
            .without_structured();
        for (query, house) in [
            ("5 Fenn Road, Harrowby, Quell", "osm:node:19710"),
            ("9 Moss Lane, Dunmere, ZB", "osm:node:19711"),
        ] {
            let hits = ask(&searcher, query);
            assert_eq!(
                hits.first()
                    .map(|hit| (hit.record.id.as_str(), hit.fallback)),
                Some((house, false)),
                "{query} {:?}",
                hit_ids(&hits)
            );
        }
    }

    #[test]
    fn a_town_named_by_both_an_outline_and_a_point_is_searched_inside_the_outline() {
        let searcher = TextSearcher::open(&*TOWN_IN_ITS_REGION)
            .expect("searcher")
            .without_structured();
        let hits = ask(&searcher, "1 Larkspur Square, Marrowdale");
        assert_eq!(
            hits.first()
                .map(|hit| (hit.record.id.as_str(), hit.fallback)),
            Some(("osm:node:19699", false)),
            "{:?}",
            hit_ids(&hits)
        );
        let row = searcher
            .geocode_address(&AddressGeocodeOptions {
                countries: Vec::new(),
                address: "1 Larkspur Square".to_string(),
                locality: Some("Marrowdale".to_string()),
                region: None,
                postcode: None,
                limit: 5,
                layer: None,
            })
            .expect("geocode")
            .map(|found| found.hit.record.id);
        assert_eq!(row.as_deref(), Some("osm:node:19699"));
    }

    #[test]
    fn a_reading_that_reads_the_stated_town_as_street_words_cannot_place_a_street_elsewhere_inside()
    {
        let searcher = TextSearcher::open(&*WRITTEN_CONTAINER)
            .expect("searcher")
            .without_structured();
        let mut street = ask(&searcher, "Skyline Drive, Pellow")
            .into_iter()
            .find(|hit| hit.record.id == "osm:way:19712")
            .expect("the street");
        street.placement = Placement::Held;
        let texts = [
            "1/house_number skyline/street drive/street harrowby/locality quell/region",
            "1/house_number skyline/street drive/street harrowby/street quell/locality",
        ];
        let readings = texts
            .iter()
            .map(|text| Reading {
                plan: reading_plan(&searcher, text),
                pieces: tagged(text),
                text: (*text).to_string(),
                score: 0.0,
                nesting: PlaceNesting::Unchecked,
            })
            .collect::<Vec<_>>();
        let stated = searcher
            .judging()
            .placer()
            .resolve_readings(&readings, &[])
            .expect("resolve");
        let pool = Pool {
            candidates: vec![Candidate {
                hit: street,
                reading: 1,
            }],
        };
        let hits = searcher
            .rank_pool(
                pool,
                &readings,
                &stated,
                Some(&readings[0].plan),
                None,
                &Request::new(Budget::DEFAULT),
                5,
            )
            .expect("rank")
            .into_iter()
            .map(|ranked| ranked.hit)
            .collect::<Vec<_>>();
        assert!(
            hits.iter().all(|hit| hit.placement.is_outside()),
            "{:?}",
            hits.iter()
                .map(|hit| (hit.record.id.as_str(), hit.placement))
                .collect::<Vec<_>>()
        );
        let hits = ask(&searcher, "1 Skyline Drive, Harrowby, Quell");
        assert_eq!(
            hits.first()
                .map(|hit| (hit.record.id.as_str(), hit.fallback)),
            Some(("osm:relation:19705", true)),
            "{:?}",
            hit_ids(&hits)
        );
    }
}
