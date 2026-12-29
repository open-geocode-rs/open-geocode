use std::{
    cell::{OnceCell, RefCell},
    rc::Rc,
};

use super::*;

pub(super) struct Autocomplete<'a> {
    pub(super) documents: documents::Documents<'a>,
    pub(super) prefix_lists: Option<&'a prefix_lists::PrefixLists>,
    pub(super) request: &'a Request,
}

pub struct TypedPlaces<'s> {
    searcher: &'s TextSearcher,
    first: Option<Reading>,
    text: String,
    submitted: String,
    countries: Vec<String>,
    found: Vec<Reading>,
    best: StatedPlaces,
    places_typed: Vec<bool>,
    readings: Vec<OnceCell<ReadPlaces>>,
    names: AreaNames,
    request: Request,
}

impl TypedPlaces<'_> {
    pub(super) fn has_region(&self) -> bool {
        self.best.region.is_some()
    }

    pub(super) fn addressed(
        &self,
        options: &TextAutocompleteOptions,
    ) -> Result<Vec<TextSearchHit>> {
        let Some(reading) = self.first.as_ref() else {
            return Ok(Vec::new());
        };
        let plan = &reading.plan;
        if plan.house_number.is_none()
            || plan.subject.is_empty()
            || self
                .best
                .town
                .as_ref()
                .is_none_or(|town| town.ids.is_empty())
            || !self.best.resolves_every_piece(plan)
        {
            return Ok(Vec::new());
        }
        let mut hits = self.searcher.search_within(options, &self.request)?;
        hits.retain(|hit| {
            Precision::of(hit, true) <= Precision::Neighbour
                && !hit.fallback
                && hit.matched.locality == Some(PartMatch::Matched)
                && carries_asked_house(plan, None, &hit.record)
        });
        for hit in &mut hits {
            hit.highlights = typed_highlights(&options.query, &hit.record.label);
            hit.features.number = Some(true);
        }
        Ok(hits)
    }

    pub(crate) fn request(&self) -> &Request {
        &self.request
    }
}

impl fmt::Debug for TypedPlaces<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TypedPlaces")
            .field("first", &self.first)
            .finish_non_exhaustive()
    }
}

struct ReadPlaces {
    stated: Option<StatedPlaces>,
    before: Option<StatedPlaces>,
    typing: Option<Typing>,
}

impl ReadPlaces {
    fn places(&self) -> bool {
        self.stated.is_some() || self.before.is_some() || self.typing.is_some()
    }
}

struct Typing {
    words: String,
    last: String,
    head: Vec<StatedPlaces>,
}

impl TypedPlaces<'_> {
    pub fn place(&self, hits: &mut [TextSearchHit], groups: [usize; 2]) -> Result<()> {
        if !self.places()? {
            return Ok(());
        }
        for hit in hits.iter_mut() {
            if hit.placement == Placement::Beside {
                continue;
            }
            hit.placement = self.placement(hit)?;
            hit.fallback |= hit.placement.is_outside();
        }
        let mut others = hits;
        let mut placed = 0;
        for end in groups {
            let len = end.saturating_sub(placed).min(others.len());
            let (group, rest) = std::mem::take(&mut others).split_at_mut(len);
            group.sort_by_key(|hit| hit.placement);
            (others, placed) = (rest, placed + len);
        }
        others.sort_by_key(|hit| hit.placement);

        Ok(())
    }

    pub(crate) fn finish(&self, hits: &mut [TextSearchHit]) -> Result<()> {
        if let Some(plan) = self
            .found
            .first()
            .map(|reading| &reading.plan)
            .filter(|plan| plan.house_number.is_some())
        {
            let judging = self.searcher.judging();
            let ranking = plan_ranking(
                plan,
                &QueryWords::new(&self.submitted),
                None,
                plan.postcode(),
            );
            for hit in hits.iter_mut().filter(|hit| {
                hit.matched.is_empty()
                    && matches!(
                        Layer::parse(&hit.record.layer),
                        Some(Layer::Address | Layer::Interpolation | Layer::Street)
                    )
            }) {
                let verdict = judging.placer().judge(&self.best, hit, &self.request)?;
                hit.features.matched = judging.matched(plan, &ranking, &self.best, verdict, hit);
            }
        }
        rate(self.searcher.confidence.as_ref(), hits);
        Ok(())
    }

    fn places(&self) -> Result<bool> {
        for index in 0..self.readings.len() {
            if self.read(index)?.places() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn read(&self, index: usize) -> Result<&ReadPlaces> {
        let cell = &self.readings[index];
        if let Some(read) = cell.get() {
            return Ok(read);
        }
        let judging = self.searcher.judging();
        let placer = judging.placer();
        let reading = &self.found[index];
        let stated = match index {
            0 => self.best.clone(),
            _ => placer.resolve_after(reading, &self.best, &self.found[0], &self.countries)?,
        };
        let read = read_places(&placer, &reading.plan, stated, &self.text, &self.countries)?;
        Ok(cell.get_or_init(|| read))
    }

    pub(super) fn placement(&self, hit: &TextSearchHit) -> Result<Placement> {
        if self.named_by_every_word(hit)? {
            return Ok(Placement::Held);
        }
        self.best(0..self.readings.len(), hit)
    }

    fn named_by_every_word(&self, hit: &TextSearchHit) -> Result<bool> {
        let Some(text) = search_key(&self.text) else {
            return Ok(false);
        };
        if hit.record.layer == Layer::Postcode.as_str()
            && compact_postcode(&hit.record.name) == compact_postcode(&text)
        {
            return Ok(true);
        }
        let words = text.split_whitespace().collect::<Vec<_>>();
        if words.len() < 2 {
            return Ok(false);
        }
        let typing = still_typing(&self.text);
        let pack = &self.searcher.pack;
        let names = std::iter::once(hit.record.name.clone())
            .chain(pack.records().names(hit.record_id)?)
            .filter_map(|name| search_key(&name));
        for name in names {
            let mut left = name.split_whitespace().collect::<Vec<_>>();
            let explained = words.iter().enumerate().all(|(at, word)| {
                let last = typing && at + 1 == words.len();
                let found = left
                    .iter()
                    .position(|own| own == word || (last && own.starts_with(word)));
                found.map(|at| left.swap_remove(at)).is_some()
            });
            if explained {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn proof(&self, hit: &TextSearchHit) -> Result<Placement> {
        if self.places_typed.contains(&true) {
            self.best(
                (0..self.readings.len()).filter(|&index| self.places_typed[index]),
                hit,
            )
        } else {
            self.placement(hit)
        }
    }

    fn best(&self, indices: impl Iterator<Item = usize>, hit: &TextSearchHit) -> Result<Placement> {
        let mut best = None::<Placement>;
        for index in indices {
            let placement = self.placement_in(self.read(index)?, hit)?;
            best = Some(best.map_or(placement, |best| best.min(placement)));
            if best == Some(Placement::Held) {
                break;
            }
        }
        Ok(best.unwrap_or_default())
    }

    fn placement_in(&self, read: &ReadPlaces, hit: &TextSearchHit) -> Result<Placement> {
        let judging = self.searcher.judging();
        let placer = judging.placer();
        let judge = |stated: &Option<StatedPlaces>| -> Result<Placement> {
            match stated {
                Some(stated) => Ok(placer.judge(stated, hit, &self.request)?.placement),
                None => Ok(Placement::Held),
            }
        };
        let Some(typing) = &read.typing else {
            return judge(&read.stated);
        };
        let by_prefix = || typing.matches(&judging, hit, &self.request, &self.names);
        if read.stated.is_some() {
            let stated = judge(&read.stated)?;
            if stated.is_outside() && by_prefix()? {
                return Ok(judge(&read.before)?.max(Placement::Silent));
            }
            return Ok(stated);
        }
        let before = judge(&read.before)?;
        Ok(if before.is_held() && !by_prefix()? {
            Placement::Silent
        } else {
            before
        })
    }
}

fn states_a_place(stated: &StatedPlaces) -> bool {
    !stated.countries.is_empty()
        || stated.region.is_some()
        || stated.district.is_some()
        || stated.town.is_some()
        || stated.detail.is_some()
        || !stated.postcode.forms.is_empty()
}

fn complete_typed(
    typed: &TypedPlaces<'_>,
    houses: impl Iterator<Item = TextSearchHit>,
) -> Result<Option<TextSearchHit>> {
    let mut best: Option<TextSearchHit> = None;
    for mut hit in houses {
        hit.placement = typed.proof(&hit)?;
        if best
            .as_ref()
            .is_none_or(|first| hit.placement < first.placement)
        {
            hit.fallback = hit.placement.is_outside();
            best = Some(hit);
        }
    }
    Ok(best.filter(|hit| hit.placement.is_held() || hit.fallback))
}

pub(super) fn still_typing(text: &str) -> bool {
    text.chars()
        .last()
        .is_some_and(|last| !last.is_whitespace() && last != ',')
}

fn piece_being_typed(plan: &QueryPlan, text: &str) -> Option<usize> {
    let last = search_key(text)?;
    let last = last.split_whitespace().last()?;
    let at = plan.context.len().checked_sub(1)?;
    let part = &plan.context[at];
    (still_typing(text)
        && matches!(part.label, Label::Locality | Label::Region | Label::Country)
        && part.words.last().map(String::as_str) == Some(last))
    .then_some(at)
}

fn as_typed(mut plan: QueryPlan, text: &str) -> QueryPlan {
    if let Some(at) = piece_being_typed(&plan, text) {
        plan.context[at].corrected = None;
    }
    plan
}

fn resolves_piece(stated: &StatedPlaces, part: &ContextPart) -> bool {
    let named = [
        &stated.region,
        &stated.district,
        &stated.town,
        &stated.detail,
        &stated.region_town,
    ]
    .into_iter()
    .flatten()
    .flat_map(|level| level.names.iter().flatten())
    .chain(stated.country_names.iter().flatten())
    .collect::<HashSet<_>>();
    part.words.iter().all(|word| named.contains(word))
}

fn read_places(
    placer: &Placer<'_, '_>,
    plan: &QueryPlan,
    stated: StatedPlaces,
    text: &str,
    countries: &[String],
) -> Result<ReadPlaces> {
    let Some(at) = piece_being_typed(plan, text) else {
        return Ok(ReadPlaces {
            stated: states_a_place(&stated).then_some(stated),
            before: None,
            typing: None,
        });
    };
    let mut before = plan.clone();
    let piece = before.context.remove(at);
    let resolved = placer.resolve(&before, countries)?;
    let head = match piece.words.split_last() {
        Some((_, head)) if !head.is_empty() => {
            let mut with_head = before.clone();
            with_head.context.push(ContextPart {
                words: head.to_vec(),
                corrected: None,
                ..piece.clone()
            });
            let stated = placer.resolve(&with_head, countries)?;
            with_head
                .context
                .last()
                .is_some_and(|head| resolves_piece(&stated, head))
                .then_some(stated)
        }
        _ => None,
    };
    Ok(ReadPlaces {
        stated: (resolves_piece(&stated, &piece) && states_a_place(&stated)).then_some(stated),
        before: states_a_place(&resolved).then_some(resolved),
        typing: Some(Typing {
            words: piece.words.join(" "),
            last: piece.words.last().cloned().unwrap_or_default(),
            head: head.into_iter().collect(),
        }),
    })
}

fn places_word(plan: &QueryPlan, word: &str) -> bool {
    plan.context
        .iter()
        .filter(|part| matches!(part.label, Label::Locality | Label::Region | Label::Country))
        .any(|part| part.words.iter().any(|placed| placed == word))
}

#[derive(Default)]
struct AreaNames(RefCell<HashMap<RowIndex, Rc<[String]>>>);

impl AreaNames {
    fn of(&self, pack: &pack::Reader, id: RowIndex) -> Result<Rc<[String]>> {
        if let Some(names) = self.0.borrow().get(&id) {
            return Ok(Rc::clone(names));
        }
        let summary = pack.record_summary(id)?;
        let names = std::iter::once(summary.name.as_str())
            .chain(pack.language_names(id))
            .filter_map(search_key)
            .collect::<Rc<[String]>>();
        self.0.borrow_mut().insert(id, Rc::clone(&names));
        Ok(names)
    }
}

fn names_begin(
    judging: &judging::Judging<'_>,
    hit: &TextSearchHit,
    typed: &str,
    names: &AreaNames,
) -> Result<bool> {
    let pack = judging.postcodes.queries.pack;
    let begins = |name: &str| search_key(name).is_some_and(|name| name.starts_with(typed));
    let own = !matches!(
        hit.record.layer.as_str(),
        "poi" | "address" | "interpolation" | "street" | "postcode"
    );
    if own
        && pack
            .records()
            .names(hit.record_id)?
            .iter()
            .any(|name| begins(name))
    {
        return Ok(true);
    }
    let areas = judging.read_areas(hit.record_id)?;
    if areas
        .localities
        .iter()
        .chain(&areas.regions)
        .any(|name| begins(name))
    {
        return Ok(true);
    }
    if let Some(context) = pack.boundary_context(hit.record_id)? {
        for entry in context.admin_context.entries() {
            if names
                .of(pack, entry.record_id)?
                .iter()
                .any(|name| name.starts_with(typed))
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

impl Typing {
    fn matches(
        &self,
        judging: &judging::Judging<'_>,
        hit: &TextSearchHit,
        request: &Request,
        names: &AreaNames,
    ) -> Result<bool> {
        Ok(names_begin(judging, hit, &self.words, names)?
            || (inside_any(judging, &self.head, hit, request)?
                && names_begin(judging, hit, &self.last, names)?))
    }
}

fn inside_any(
    judging: &judging::Judging<'_>,
    places: &[StatedPlaces],
    hit: &TextSearchHit,
    request: &Request,
) -> Result<bool> {
    let placer = judging.placer();
    for stated in places {
        if placer.judge(stated, hit, request)?.placement.is_held() {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) struct Area<'j, 'a> {
    judging: &'j judging::Judging<'a>,
    readings: Vec<Vec<StatedPlaces>>,
    typing: Option<(usize, Typing)>,
    names: AreaNames,
}

impl Area<'_, '_> {
    pub(super) fn of<'j, 'a>(
        judging: &'j judging::Judging<'a>,
        parts: &[&str],
        countries: &[String],
        typing: bool,
    ) -> Result<Area<'j, 'a>> {
        let placer = judging.placer();
        let read = |part: &str| -> Result<Vec<StatedPlaces>> {
            let dictionaries = judging.postcodes.queries.tagger.dictionaries();
            let mut read = Vec::new();
            for label in [Label::Country, Label::Region, Label::Locality] {
                let Some(piece) = ContextPart::of(label, Some(part)) else {
                    continue;
                };
                let words = piece.words.clone();
                let plan = QueryPlan {
                    context: vec![piece],
                    ..QueryPlan::default()
                };
                let stated = placer.resolve(&plan, countries)?;
                let mut covered = [&stated.region, &stated.district, &stated.town]
                    .into_iter()
                    .flatten()
                    .filter(|level| {
                        !level.ids.is_empty()
                            || level.names.iter().all(|name| {
                                dictionary_key(&name.join(" ")).is_some_and(|key| {
                                    dictionaries.contains(NameField::Locality, &key)
                                        || dictionaries.contains(NameField::Region, &key)
                                })
                            })
                    })
                    .flat_map(|level| level.names.iter().flatten().cloned())
                    .collect::<Vec<_>>();
                covered.sort();
                let mut typed = words;
                typed.sort();
                let resolved = match label {
                    Label::Country => !stated.countries.is_empty(),
                    _ => covered == typed,
                };
                if resolved {
                    read.push(stated);
                }
            }
            Ok(read)
        };
        let mut readings = Vec::with_capacity(parts.len());
        let mut being_typed = None;
        for (at, part) in parts.iter().enumerate() {
            readings.push(read(part)?);
            if typing
                && at + 1 == parts.len()
                && let Some(words) = search_key(part)
            {
                let (head, last) = match words.rsplit_once(' ') {
                    Some((head, last)) => (read(head)?, last.to_string()),
                    None => (Vec::new(), words.clone()),
                };
                being_typed = Some((at, Typing { words, last, head }));
            }
        }
        Ok(Area {
            judging,
            readings,
            typing: being_typed,
            names: AreaNames::default(),
        })
    }

    pub(super) fn resolves(&self, part: usize) -> bool {
        let read = self.readings.get(part).is_some_and(|read| !read.is_empty());
        match &self.typing {
            Some((at, typed)) if *at == part => {
                let dictionaries = self.judging.postcodes.queries.tagger.dictionaries();
                let begins = |typed: &str| {
                    [NameField::Locality, NameField::Region, NameField::Country]
                        .into_iter()
                        .any(|field| {
                            dictionaries.contains(field, typed) || dictionaries.begins(field, typed)
                        })
                };
                read || begins(&typed.words) || (!typed.head.is_empty() && begins(&typed.last))
            }
            _ => read,
        }
    }

    pub(super) fn holds(&self, hit: &TextSearchHit, request: &Request) -> Result<bool> {
        let mut judged = false;
        for (at, read) in self.readings.iter().enumerate() {
            if let Some((_, typed)) = self.typing.as_ref().filter(|(index, _)| *index == at) {
                if typed.matches(self.judging, hit, request, &self.names)? {
                    judged = true;
                    continue;
                }
            } else if read.is_empty() {
                continue;
            }
            if !inside_any(self.judging, read, hit, request)? {
                return Ok(false);
            }
            judged = true;
        }
        Ok(judged)
    }
}

impl Autocomplete<'_> {
    pub(super) fn numbered_completion_focus(
        &self,
        options: &TextAutocompleteOptions,
    ) -> Option<[f64; 2]> {
        options.focus.filter(|_| {
            !self.documents.queries.places
                && search_key(&options.query).is_some_and(|key| {
                    let words = expand_address_abbreviations(&key);
                    let tokens = words.split_whitespace().collect::<Vec<_>>();
                    tokens.first().is_some_and(|word| is_numeric_token(word))
                        && tokens.iter().skip(1).any(|word| {
                            self.documents
                                .queries
                                .tagger
                                .dictionaries()
                                .describes_street(word)
                                || is_street_type(word)
                        })
                        && tokens.last().is_some_and(|word| {
                            self.documents
                                .queries
                                .tagger
                                .dictionaries()
                                .describes_street(word)
                                || is_street_type(word)
                                || key
                                    .split_whitespace()
                                    .last()
                                    .and_then(direction_word)
                                    .is_some()
                        })
                })
        })
    }

    pub(super) fn qualified_directional_completion(
        &self,
        options: &TextAutocompleteOptions,
    ) -> Result<Vec<TextSearchHit>> {
        if self.documents.queries.places
            || options.focus.is_some()
            || options.countries.is_empty()
            || !matches!(options.layer.as_deref(), None | Some("address"))
        {
            return Ok(Vec::new());
        }
        let Some(key) = search_key(&options.query) else {
            return Ok(Vec::new());
        };
        let words = key.split_whitespace().collect::<Vec<_>>();
        if words.len() < 4
            || !is_numeric_token(words[0])
            || !self
                .documents
                .queries
                .tagger
                .dictionaries()
                .describes_street(words[words.len() - 2])
            || direction_word(words[words.len() - 1]).is_none()
        {
            return Ok(Vec::new());
        }
        let local = TextAutocompleteOptions {
            limit: CHOOSER_HITS,
            layer: Some("address".to_string()),
            ..options.clone()
        };
        let mut found = self.autocomplete_as(&local, Completion::AddressPrefix)?;
        let Some(first) = found.first() else {
            return Ok(found);
        };
        let Some(point) = first.record.point else {
            return Ok(Vec::new());
        };
        let street = first
            .record
            .address
            .street
            .as_deref()
            .and_then(street_search_text);
        if found.len() >= CHOOSER_HITS
            || found.iter().any(|hit| {
                hit.record
                    .address
                    .street
                    .as_deref()
                    .and_then(street_search_text)
                    != street
                    || hit.record.point.is_none_or(|other| {
                        haversine_m(point.lon, point.lat, other.lon, other.lat) > FOCUS_BANDS_M[0]
                    })
            })
        {
            return Ok(Vec::new());
        }
        found.truncate(effective_autocomplete_limit(options.limit));
        Ok(found)
    }

    pub(super) fn place_in_area(
        &self,
        options: &TextAutocompleteOptions,
        judging: &judging::Judging<'_>,
    ) -> Result<Vec<TextSearchHit>> {
        let words = search_key(&options.query)
            .map(|key| {
                key.split_whitespace()
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let mut found = Vec::<(u8, TextSearchHit)>::new();
        let request = self.request;
        for tail in 1..words.len().min(4) {
            let (head, area) = words.split_at(words.len() - tail);
            let (head, area) = (head.join(" "), area.join(" "));
            let head_tokens = autocomplete_query_tokens(&head);
            if head.bytes().any(|byte| byte.is_ascii_digit()) {
                continue;
            }
            let own_field = options
                .query
                .rsplit_once(',')
                .is_some_and(|(_, last)| search_key(last).as_deref() == Some(area.as_str()));
            let placed = Area::of(
                judging,
                &[&area],
                &options.countries,
                still_typing(&options.query) && own_field,
            )?;
            if !placed.resolves(0) {
                continue;
            }
            let towns = self.famous_as(
                &TextAutocompleteOptions {
                    query: head.clone(),
                    layer: None,
                    focus: None,
                    ..options.clone()
                },
                &head_tokens,
            )?;
            for hit in towns {
                if hit.record.layer == Layer::Poi.as_str()
                    || found
                        .iter()
                        .any(|(_, kept)| kept.record_id == hit.record_id)
                    || !names_of(self.documents.pack, hit.record_id, &hit.record.name)?
                        .contains(&head)
                {
                    continue;
                }
                if placed.holds(&hit, request)? {
                    found.push((importance(self.documents.pack, hit.record_id)?, hit));
                }
            }
        }
        found.sort_by_key(|(fame, hit)| {
            let wide = [Layer::Country, Layer::Region].map(Layer::as_str);
            (
                wide.contains(&hit.record.layer.as_str()),
                std::cmp::Reverse(*fame),
            )
        });
        let hits = found
            .into_iter()
            .map(|(_, mut hit)| {
                hit.highlights = typed_highlights(&options.query, &hit.record.label);
                hit
            })
            .collect();
        reach::merge_twins(self.documents.pack, hits)
    }

    pub(super) fn listed_places(
        &self,
        options: &TextAutocompleteOptions,
    ) -> Result<Option<Vec<TextSearchHit>>> {
        let Some(lists) = self.prefix_lists else {
            return Ok(None);
        };
        let Some(text) = search_key(options.query.trim()) else {
            return Ok(None);
        };
        let tokens = autocomplete_query_tokens(&text);
        let [typed] = tokens.as_slice() else {
            return Ok(None);
        };
        if typed.chars().count() > prefix_lists::PREFIX_CHARS {
            return Ok(None);
        }
        let scoped = options
            .layer
            .as_deref()
            .is_some_and(|layer| !layer.trim().is_empty())
            || options
                .countries
                .iter()
                .any(|country| !country.trim().is_empty())
            || options.bbox.is_some();
        if scoped && typed_width(&text) >= MIN_AUTOCOMPLETE_QUERY_CHARS {
            return Ok(None);
        }
        let pack = self.documents.pack;
        let hit_as = |record_id: RowIndex, tokens: &[String]| -> Result<Option<TextSearchHit>> {
            let mut hit = TextSearchHit::of_record(record_id, pack.record_summary(record_id)?);
            if !in_scope(pack, options, &hit)? {
                return Ok(None);
            }
            hit.features.prefix = true;
            hit.highlights = highlight::Highlighter::new(Completion::InOrder, None, tokens, true)
                .ranges(&hit.record.label);
            Ok(Some(hit))
        };
        let mut hits = Vec::new();
        for part in prefix_lists::Part::NAMED {
            for record_id in lists.listed(typed, part, options.focus)? {
                hits.extend(hit_as(record_id, &tokens)?);
            }
        }
        for part in prefix_lists::Part::REST {
            if hits.len() >= effective_autocomplete_limit(options.limit) {
                break;
            }
            for record_id in lists.listed(typed, part, options.focus)? {
                hits.extend(hit_as(record_id, &tokens)?);
            }
        }
        let long = PLACE_SHORT_FORMS
            .iter()
            .find(|(short, _)| short == typed)
            .map(|(_, long)| [(*long).to_string()]);
        if let Some(long) = long {
            let start = long[0]
                .chars()
                .take(prefix_lists::PREFIX_CHARS)
                .collect::<String>();
            for record_id in lists.listed(&start, prefix_lists::Part::Name, options.focus)? {
                if hits.iter().any(|held| held.record_id == record_id) {
                    continue;
                }
                hits.extend(
                    hit_as(record_id, &long)?
                        .filter(|hit| name_starts_as(&hit.record.name, &long, false)),
                );
            }
        }
        Ok(Some(hits))
    }

    pub(super) fn short_named(
        &self,
        options: &TextAutocompleteOptions,
    ) -> Result<Vec<TextSearchHit>> {
        let Some(text) = search_key(options.query.trim()) else {
            return Ok(Vec::new());
        };
        if typed_width(&text) >= MIN_AUTOCOMPLETE_QUERY_CHARS || text.chars().count() < 2 {
            return Ok(Vec::new());
        }
        let filters = Filters::of(options);
        let words = text.split(' ').collect::<Vec<_>>();
        let mut clauses: Vec<(Occur, Box<dyn Query>)> = words
            .iter()
            .map(|word| {
                let field = self.documents.queries.fields.place_name_text;
                (Occur::Must, exact_term(field, word))
            })
            .collect();
        clauses.extend(self.documents.queries.scope_clauses(&filters));
        let query: Box<dyn Query> = Box::new(BooleanQuery::new(clauses));
        let ranking = Ranking {
            query_words: QueryWords::new(&options.query),
            focus: options.focus,
            fame_first: true,
            typed_words: u8::try_from(words.len()).unwrap_or(u8::MAX),
            ..Ranking::default()
        };
        let mut hits = self.documents.ranked_hits(
            &query,
            &ranking,
            FAME_WINDOW,
            self.request,
            &mut |hit| {
                Ok(filters.admit(hit)
                    && reach::is_famed(&hit.record.layer)
                    && names_of(self.documents.pack, hit.record_id, &hit.record.name)?
                        .contains(&text))
            },
        )?;
        for record_id in self.documents.queries.area_rows(&text)? {
            if !hits.iter().any(|hit| hit.record_id == record_id) {
                let hit = TextSearchHit::of_record(
                    record_id,
                    self.documents.pack.record_summary(record_id)?,
                );
                let names = names_of(self.documents.pack, record_id, &hit.record.name)?;
                if names.contains(&text) && in_scope(self.documents.pack, options, &hit)? {
                    hits.push(hit);
                }
            }
        }
        let mut found = Vec::new();
        for mut hit in hits {
            let fame = importance(self.documents.pack, hit.record_id)?;
            hit.highlights = Vec::new();
            let (_, lon, lat) = self.documents.pack.records().point(hit.record_id)?;
            let far = options.focus.is_none_or(|[from_lon, from_lat]| {
                haversine_m(from_lon, from_lat, lon, lat) > SHORT_NAME_REACH_M
            });
            found.push(((far, std::cmp::Reverse(fame)), hit));
        }
        found.sort_by_key(|(key, _)| *key);
        reach::merge_twins(
            self.documents.pack,
            found.into_iter().map(|(_, hit)| hit).collect(),
        )
    }

    pub(super) fn famous_as(
        &self,
        options: &TextAutocompleteOptions,
        tokens: &[String],
    ) -> Result<Vec<TextSearchHit>> {
        let filters = Filters::of(options);
        let queries = &self.documents.queries;
        let Some(query) = queries.autocomplete_query_in(
            Completion::InOrder,
            None,
            tokens,
            true,
            &filters,
            queries
                .fields
                .famed_subject_text
                .unwrap_or(queries.fields.autocomplete_subject_text),
        )?
        else {
            return Ok(Vec::new());
        };
        let ranking = Ranking {
            query_words: QueryWords::new(&options.query),
            focus: options.focus,
            fame_first: true,
            typed_words: u8::try_from(tokens.len()).unwrap_or(u8::MAX),
            ..Ranking::default()
        };
        let mut hits = self.documents.ranked_hits(
            &query,
            &ranking,
            FAME_WINDOW,
            self.request,
            &mut |hit| Ok(filters.admit(hit) && reach::is_famed(&hit.record.layer)),
        )?;
        let highlighter = highlight::Highlighter::new(Completion::InOrder, None, tokens, true);
        for hit in &mut hits {
            hit.features.prefix = true;
            hit.highlights = highlighter.ranges(&hit.record.label);
        }
        Ok(hits)
    }

    pub(super) fn autocomplete_as(
        &self,
        options: &TextAutocompleteOptions,
        completion: Completion,
    ) -> Result<Vec<TextSearchHit>> {
        let limit = effective_autocomplete_limit(options.limit);
        if limit == 0 {
            return Ok(Vec::new());
        }

        let Some(query_text) = search_key(options.query.trim()) else {
            return Ok(Vec::new());
        };
        if typed_width(&query_text) < MIN_AUTOCOMPLETE_QUERY_CHARS {
            return Ok(Vec::new());
        }

        let filters = Filters::of(options);
        let expanded;
        let text = if completion == Completion::AddressPrefix {
            expanded = expand_address_abbreviations(&query_text);
            &expanded
        } else {
            &query_text
        };
        let (tokens, unit) = unit_reading(&options.query, autocomplete_query_tokens(text));
        let first_number = autocomplete_number(&tokens);
        let mut houses = match first_number {
            Some(number) => self.autocomplete_reading(
                options,
                completion,
                Some(number),
                &tokens[1..],
                true,
                &filters,
            )?,
            None => Vec::new(),
        };
        let numbered_later = houses.is_empty()
            && tokens
                .iter()
                .skip(1)
                .any(|token| is_address_number_token(token));
        if let Some(number) = first_number.filter(|_| !numbered_later) {
            let mut streets = match &tokens[1..] {
                [street @ .., town]
                    if street.len() > 1 && town.chars().all(char::is_alphabetic) =>
                {
                    self.streets_for_number(
                        options,
                        completion,
                        number,
                        street,
                        Some(town),
                        &filters,
                    )?
                }
                _ => Vec::new(),
            };
            streets.extend(self.streets_for_number(
                options,
                completion,
                number,
                &tokens[1..],
                None,
                &filters,
            )?);
            if let Some(unit) = &unit {
                houses.sort_by_key(|hit| {
                    hit.record
                        .address
                        .unit
                        .as_deref()
                        .and_then(search_key)
                        .as_ref()
                        != Some(unit)
                });
            }
            let mut hits = Self::with_streets(houses, streets);
            hits.truncate(limit);
            if !(hits.is_empty() && self.documents.queries.places) {
                return Ok(hits);
            }
        }
        let mut as_typed =
            self.autocomplete_reading(options, completion, None, &tokens, true, &filters)?;
        if as_typed.is_empty() && self.documents.queries.places {
            let words = autocomplete_query_tokens(text);
            if words != tokens {
                as_typed =
                    self.autocomplete_reading(options, completion, None, &words, true, &filters)?;
            }
        }
        let numbers = (1..tokens.len()).filter(|&at| is_address_number_token(&tokens[at]));
        for at in numbers {
            let number = &tokens[at];
            let before = &tokens[at - 1];
            let names_it = |hit: &TextSearchHit| -> Result<bool> {
                let names = names_of(self.documents.pack, hit.record_id, &hit.record.name)?;
                Ok(names.iter().any(|name| {
                    let words = name.split_whitespace().collect::<Vec<_>>();
                    words.windows(2).any(|pair| {
                        types_word(before, pair[0], false) && types_word(number, pair[1], true)
                    })
                }))
            };
            for hit in &as_typed {
                if names_it(hit)? {
                    return Ok(as_typed);
                }
            }
            let hits = self.numbered_at(options, completion, &tokens, at, &filters)?;
            if !hits.is_empty() {
                return Ok(hits);
            }
        }
        Ok(as_typed)
    }

    fn numbered_at(
        &self,
        options: &TextAutocompleteOptions,
        completion: Completion,
        tokens: &[String],
        at: usize,
        filters: &Filters<'_>,
    ) -> Result<Vec<TextSearchHit>> {
        let number = &tokens[at];
        let after = &tokens[at + 1..];
        let hits =
            self.houses_numbered(options, completion, number, &tokens[..at], after, filters)?;
        let town = match after {
            [] => None,
            [town] if town.chars().all(char::is_alphabetic) => Some(town.as_str()),
            _ => return Ok(hits),
        };
        let streets =
            self.streets_for_number(options, completion, number, &tokens[..at], town, filters)?;
        let mut hits = Self::with_streets(hits, streets);
        hits.truncate(effective_autocomplete_limit(options.limit));
        Ok(hits)
    }

    pub(super) fn houses_numbered(
        &self,
        options: &TextAutocompleteOptions,
        completion: Completion,
        number: &str,
        street: &[String],
        after: &[String],
        filters: &Filters<'_>,
    ) -> Result<Vec<TextSearchHit>> {
        let words = [street, after].concat();
        let numbered = self.autocomplete_reading(
            options,
            completion,
            Some(number),
            &words,
            !after.is_empty(),
            filters,
        )?;
        let mut hits = match after {
            [town] if !street.is_empty() && town.chars().all(char::is_alphabetic) => {
                self.in_town_starting(options, number, street, town, filters)?
            }
            _ => Vec::new(),
        };
        for hit in numbered {
            push_new_record(&mut hits, hit);
        }
        Ok(hits)
    }

    pub(super) fn in_town_starting(
        &self,
        options: &TextAutocompleteOptions,
        number: &str,
        street: &[String],
        town: &str,
        filters: &Filters<'_>,
    ) -> Result<Vec<TextSearchHit>> {
        let limit = effective_autocomplete_limit(options.limit);
        let Some(street_query) = self.documents.queries.autocomplete_query(
            Completion::InOrder,
            Some(number),
            street,
            false,
            filters,
        )?
        else {
            return Ok(Vec::new());
        };
        let area = self.documents.queries.word_prefix_query(
            Term::from_field_text(self.documents.queries.fields.context_text, town),
            TOWN_PREFIX_MAX_EXPANSIONS,
        );
        let query: Box<dyn Query> = Box::new(BooleanQuery::new(vec![
            (Occur::Must, street_query),
            (Occur::Must, area),
        ]));
        let ranking = Ranking {
            query_words: QueryWords::new(&options.query),
            number_texts: vec![number.to_string()],
            focus: options.focus,
            near_first: options.focus.is_some(),
            typed_words: u8::try_from(street.len() + 2).unwrap_or(u8::MAX),
            ..Ranking::default()
        };
        let mut hits = self.documents.ranked_hits(
            &query,
            &ranking,
            TOWN_PREFIX_WINDOW,
            self.request,
            &mut |hit| Ok(filters.admit(hit)),
        )?;
        let town_starts = |hit: &TextSearchHit| {
            let address = &hit.record.address;
            [address.locality.as_deref(), address.place.as_deref()]
                .into_iter()
                .flatten()
                .chain(address.areas.iter().map(String::as_str))
                .filter_map(search_key)
                .any(|name| name.split_whitespace().any(|word| word.starts_with(town)))
        };
        hits.sort_by_key(|hit| !town_starts(hit));
        let words = street
            .iter()
            .cloned()
            .chain(std::iter::once(town.to_string()))
            .collect::<Vec<_>>();
        let highlighter =
            highlight::Highlighter::new(Completion::InOrder, Some(number), &words, true);
        for hit in &mut hits {
            hit.features.prefix = true;
            hit.features.number = Some(states_number(&hit.record, &ranking));
            hit.highlights = highlighter.ranges(&hit.record.label);
        }
        capture_margin(&mut hits, Numbered::Yes);
        hits.truncate(limit);
        Ok(hits)
    }

    pub(super) fn streets_for_number(
        &self,
        options: &TextAutocompleteOptions,
        completion: Completion,
        number: &str,
        street: &[String],
        town: Option<&str>,
        filters: &Filters<'_>,
    ) -> Result<Vec<TextSearchHit>> {
        let limit = effective_autocomplete_limit(options.limit);
        let wanted = |layer: &str| filters.layer.is_none_or(|only| only.trim() == layer);
        if self.documents.queries.places
            || street.is_empty()
            || !(wanted("street") || wanted("interpolation"))
        {
            return Ok(Vec::new());
        }
        let typing = town.is_none();
        let completion = if typing {
            completion
        } else {
            Completion::InOrder
        };
        let queries = &self.documents.queries;
        let Some(street_query) = queries.autocomplete_query_in(
            completion,
            None,
            street,
            typing,
            filters,
            queries
                .fields
                .street_subject_text
                .unwrap_or(queries.fields.autocomplete_subject_text),
        )?
        else {
            return Ok(Vec::new());
        };
        let layers = [Layer::Street, Layer::Interpolation]
            .into_iter()
            .map(|layer| {
                (
                    Occur::Should,
                    self.documents.queries.layer_query(layer.as_str()),
                )
            })
            .collect();
        let mut clauses: Vec<(Occur, Box<dyn Query>)> = vec![
            (Occur::Must, street_query),
            (Occur::Must, Box::new(BooleanQuery::new(layers))),
        ];
        if let Some(town) = town {
            clauses.push((
                Occur::Must,
                self.documents.queries.word_prefix_query(
                    Term::from_field_text(self.documents.queries.fields.context_text, town),
                    TOWN_PREFIX_MAX_EXPANSIONS,
                ),
            ));
        }
        let ranking = Ranking {
            query_words: QueryWords::new(&options.query),
            numbered: true,
            house_number: number.parse().ok(),
            focus: options.focus,
            near_first: options.focus.is_some(),
            typed_words: u8::try_from(street.len() + 1 + usize::from(town.is_some()))
                .unwrap_or(u8::MAX),
            enough: town.is_none().then_some(limit),
            regional: true,
            ..Ranking::default()
        };
        let mut hits = self.documents.ranked_hits(
            &BooleanQuery::new(clauses),
            &ranking,
            TOWN_PREFIX_WINDOW,
            self.request,
            &mut |hit| {
                let estimated = hit
                    .record
                    .point
                    .is_some_and(|point| point.precision == PointPrecision::Estimated);
                Ok(filters.admit(hit)
                    && wanted(&hit.record.layer)
                    && (hit.record.layer == Layer::Street.as_str() || estimated))
            },
        )?;
        let named_town = |hit: &TextSearchHit| {
            town.is_some_and(|town| {
                hit.record
                    .label
                    .split(", ")
                    .nth(1)
                    .and_then(search_key)
                    .is_some_and(|place| {
                        place.split_whitespace().any(|word| word.starts_with(town))
                    })
            })
        };
        hits.sort_by_key(|hit| {
            (
                hit.record.layer != Layer::Interpolation.as_str(),
                !named_town(hit),
            )
        });
        let words = street
            .iter()
            .cloned()
            .chain(town.map(str::to_string))
            .collect::<Vec<_>>();
        let highlighter = highlight::Highlighter::new(Completion::InOrder, None, &words, true);
        for hit in &mut hits {
            hit.features.prefix = true;
            hit.fallback = hit.record.layer == Layer::Street.as_str();
            hit.highlights = highlighter.ranges(&hit.record.label);
        }
        hits.truncate(limit);
        Ok(hits)
    }

    pub(super) fn with_streets(
        mut houses: Vec<TextSearchHit>,
        streets: Vec<TextSearchHit>,
    ) -> Vec<TextSearchHit> {
        let street_of = |hit: &TextSearchHit| match hit.record.layer.as_str() {
            "street" => search_key(&hit.record.name),
            _ => hit.record.address.street.as_deref().and_then(search_key),
        };
        let same = |left: &TextSearchHit, right: &TextSearchHit| {
            left.record.label == right.record.label
                || street_of(left).is_some_and(|name| street_of(right).as_ref() == Some(&name))
                    && left
                        .record
                        .point
                        .zip(right.record.point)
                        .is_some_and(|(a, b)| {
                            crate::util::geo::haversine_m(a.lon, a.lat, b.lon, b.lat)
                                <= SAME_STREET_M
                        })
        };
        for hit in streets {
            if !houses.iter().any(|held| same(held, &hit)) {
                houses.push(hit);
            }
        }
        houses
    }

    pub(super) fn autocomplete_reading(
        &self,
        options: &TextAutocompleteOptions,
        completion: Completion,
        number: Option<&str>,
        words: &[String],
        typing: bool,
        filters: &Filters<'_>,
    ) -> Result<Vec<TextSearchHit>> {
        let limit = effective_autocomplete_limit(options.limit);
        let Some(query) = self
            .documents
            .queries
            .autocomplete_query(completion, number, words, typing, filters)?
        else {
            return Ok(Vec::new());
        };
        let ranking = Ranking {
            query_words: QueryWords::new(&options.query),
            number_texts: number.map(str::to_string).into_iter().collect(),
            focus: options.focus,
            near_first: options.focus.is_some(),
            typed_words: u8::try_from(words.len() + usize::from(number.is_some()))
                .unwrap_or(u8::MAX),
            whole_last: words.last().map(|word| {
                Term::from_field_text(
                    self.documents.queries.fields.autocomplete_subject_text,
                    word,
                )
            }),
            regional: true,
            ..Ranking::default()
        };
        let mut hits =
            self.documents
                .ranked_hits(&query, &ranking, limit + 1, self.request, &mut |hit| {
                    Ok(filters.admit(hit))
                })?;
        for hit in &mut hits {
            let features = &mut hit.features;
            features.prefix = true;
            features.number = number.map(|number| {
                states_number(&hit.record, &ranking) || is_unit_of(&hit.record, number)
            });
            let label = label_words(&hit.record);
            features.dropped_words = count(words.iter().enumerate().filter(|(index, word)| {
                let last = index + 1 == words.len();
                !label.iter().any(|label| types_word(word, label, last))
            }));
        }
        if matches!(completion, Completion::AllWords | Completion::Typos) {
            hits.sort_by_cached_key(|hit| {
                let label = label_words(&hit.record);
                count(words.iter().enumerate().filter(|&(at, word)| {
                    unlisted_contraction(word)
                        && !label
                            .iter()
                            .any(|label| types_word(word, label, at + 1 == words.len()))
                }))
            });
        }
        let numbered = match number {
            Some(_) => Numbered::Yes,
            None => Numbered::No,
        };
        capture_margin(&mut hits, numbered);
        hits.truncate(limit);
        let highlighter = highlight::Highlighter::new(completion, number, words, typing);
        for hit in &mut hits {
            hit.highlights = highlighter.ranges(&hit.record.label);
        }
        Ok(hits)
    }
}

impl TextSearcher {
    pub fn typed_places(
        &self,
        query: &str,
        countries: &[String],
        request: &Request,
    ) -> Result<TypedPlaces<'_>> {
        self.typed_places_within(query, countries, &request.for_a_lookup())
    }

    pub(crate) fn typed_places_within(
        &self,
        query: &str,
        countries: &[String],
        request: &Request,
    ) -> Result<TypedPlaces<'_>> {
        let text = clean_query(query.trim());
        let mut typed = TypedPlaces {
            searcher: self,
            first: None,
            submitted: query.to_owned(),
            text,
            countries: countries.to_vec(),
            found: Vec::new(),
            best: StatedPlaces::default(),
            places_typed: Vec::new(),
            readings: Vec::new(),
            names: AreaNames::default(),
            request: request.clone(),
        };
        if typed.text.split_whitespace().nth(1).is_none() {
            return Ok(typed);
        }
        let mut parsed = readings(&self.queries(), &typed.text, &[], Parses::All, request)?;
        typed.first = parsed.plans.first().map(|plan| Reading {
            text: plan.text(),
            plan: plan.clone(),
            score: parsed.scores.first().copied().unwrap_or_default(),
            pieces: parsed.pieces.first().cloned().unwrap_or_default(),
            nesting: parsed
                .nestings
                .first()
                .copied()
                .unwrap_or(PlaceNesting::Unchecked),
        });
        parsed.plans = parsed
            .plans
            .into_iter()
            .map(|plan| as_typed(plan, &typed.text))
            .collect();
        let found = parsed.text_readings(&self.tagger);
        if let Some(first) = found.first() {
            typed.best = self.judging().placer().resolve_reading(first, countries)?;
        }
        let last = search_key(&typed.text).and_then(|key| {
            key.split_whitespace()
                .rev()
                .find(|word| found.iter().any(|reading| places_word(&reading.plan, word)))
                .map(str::to_string)
        });
        typed.places_typed = found
            .iter()
            .map(|reading| {
                last.as_deref()
                    .is_some_and(|word| places_word(&reading.plan, word))
            })
            .collect();
        typed.readings = found.iter().map(|_| OnceCell::new()).collect();
        typed.found = found;
        Ok(typed)
    }

    #[cfg(test)]
    pub(crate) fn autocomplete_text(
        &self,
        options: &TextAutocompleteOptions,
    ) -> Result<Vec<TextSearchHit>> {
        let request = self.request();
        let typed = self.typed_places(&options.query, &options.countries, &request)?;
        self.autocomplete(options, &typed)
    }

    pub fn autocomplete(
        &self,
        options: &TextAutocompleteOptions,
        typed: &TypedPlaces<'_>,
    ) -> Result<Vec<TextSearchHit>> {
        let hits = self.autocomplete_candidates(options, typed)?;
        let mut hits = self.with_marked_completions(options, hits, &typed.request)?;
        typed.finish(&mut hits)?;
        Ok(hits)
    }

    pub(crate) fn autocomplete_candidates(
        &self,
        options: &TextAutocompleteOptions,
        typed: &TypedPlaces<'_>,
    ) -> Result<Vec<TextSearchHit>> {
        let directional = self
            .completion(&typed.request)
            .qualified_directional_completion(options)?;
        if !directional.is_empty() {
            return Ok(directional);
        }
        let scoped = self
            .completion(&typed.request)
            .numbered_completion_focus(options);
        let street = scoped
            .and_then(|_| search_key(&options.query))
            .map(|query| expand_address_abbreviations(&query));
        let ordinal = street.as_deref().and_then(|street| {
            let mut words = street.split_whitespace().skip(1).peekable();
            while let Some(word) = words.next() {
                if words.peek().is_some_and(|next| is_street_type(next))
                    && let Some(number) = street_ordinal_number(word)
                {
                    return Some(number);
                }
            }
            None
        });
        let same_ordinal = |hit: &TextSearchHit| {
            ordinal.is_none_or(|number| {
                hit.record
                    .address
                    .street
                    .as_deref()
                    .and_then(search_key)
                    .is_some_and(|street| {
                        street.split_whitespace().any(|word| {
                            word == number || street_ordinal_number(word) == Some(number)
                        })
                    })
            })
        };
        let matching = |hit: &TextSearchHit, point| within_bias(hit, point) && same_ordinal(hit);
        let mut far = Vec::new();
        for completion in Completion::ALL {
            if completion == Completion::AllWords
                && let Some(point) = scoped
                && matches!(options.layer.as_deref(), None | Some("address"))
            {
                let local = TextAutocompleteOptions {
                    bbox: options.bbox.or_else(|| Some(bias_bounds(point))),
                    layer: Some("address".to_string()),
                    ..options.clone()
                };
                let mut hits = self
                    .completion(&typed.request)
                    .autocomplete_as(&local, Completion::AddressPrefix)?;
                hits.retain(|hit| matching(hit, point));
                if !hits.is_empty() {
                    return Ok(hits);
                }
            }
            let mut hits = self
                .completion(&typed.request)
                .autocomplete_as(options, completion)?;
            if let Some(point) = scoped {
                if options.focus.is_some() {
                    let (near, other): (Vec<_>, Vec<_>) =
                        hits.into_iter().partition(|hit| matching(hit, point));
                    if far.is_empty() {
                        far = other.into_iter().filter(same_ordinal).collect();
                    }
                    hits = near;
                } else {
                    hits.retain(|hit| matching(hit, point));
                }
            }
            if !hits.is_empty() {
                return Ok(hits);
            }
        }
        if let Some(normalized) = autocomplete_country_alias(options) {
            let typed =
                self.typed_places(&normalized.query, &normalized.countries, &typed.request)?;
            return self.autocomplete_candidates(&normalized, &typed);
        }
        let completed = self.complete_address(options, typed)?;
        Ok(if completed.is_empty() { far } else { completed })
    }

    pub(super) fn complete_address(
        &self,
        options: &TextAutocompleteOptions,
        typed: &TypedPlaces<'_>,
    ) -> Result<Vec<TextSearchHit>> {
        let hits = self.autocomplete_address(options, false, typed)?;
        if !hits.is_empty()
            || self.places
            || !matches!(
                options.layer.as_deref(),
                None | Some("address" | "interpolation")
            )
        {
            return Ok(hits);
        }
        let Some((subject, qualifiers)) = options.query.split_once(',') else {
            return Ok(hits);
        };
        let subject = subject.trim();
        let qualifiers = qualifiers.trim();
        let Some(at) = subject.find(char::is_whitespace) else {
            return Ok(hits);
        };
        let last = subject.rfind(char::is_whitespace).unwrap_or(at);
        let digits =
            |word: &str| !word.is_empty() && word.bytes().all(|byte| byte.is_ascii_digit());
        let (number, street) = if digits(&subject[..at]) {
            (&subject[..at], subject[at..].trim())
        } else {
            (subject[last..].trim(), subject[..last].trim())
        };
        if !digits(number) || !street.chars().any(char::is_alphabetic) || qualifiers.is_empty() {
            return Ok(hits);
        }

        let query = format!("{number} {street}, {qualifiers}");
        let Some(reading) = typed.first.clone().map(|reading| {
            let plan = as_typed(reading.plan, &options.query);
            Reading {
                text: plan.text(),
                plan,
                ..reading
            }
        }) else {
            return Ok(hits);
        };
        let read = &reading.pieces;
        if read.iter().any(|piece| piece.label == Label::Unit) {
            return Ok(hits);
        }
        let postcode = compact_postcode(
            &read
                .iter()
                .filter(|piece| piece.label == Label::Postcode)
                .map(|piece| piece.token.as_str())
                .collect::<Vec<_>>()
                .join(" "),
        );
        let (ended, unended) = query.rsplit_once(',').unwrap_or_default();
        let unended = unended.split_whitespace().collect::<Vec<_>>();
        let towns = reading
            .plan
            .context
            .iter()
            .filter(|part| part.label == Label::Locality)
            .map(|part| part.words.len())
            .sum::<usize>();
        let being_typed = piece_being_typed(&reading.plan, &options.query)
            .map(|at| &reading.plan.context[at])
            .filter(|piece| {
                let typed_town = match piece.label {
                    Label::Locality => unended.len().min(piece.words.len()),
                    _ => 0,
                };
                towns > typed_town
            });
        let sought = match being_typed {
            Some(piece) => {
                let kept = unended.len().saturating_sub(piece.words.len());
                [ended, &unended[..kept].join(" ")]
                    .join(", ")
                    .trim_end_matches([',', ' '])
                    .to_string()
            }
            None => query,
        };
        let found = self.search_within(
            &TextSearchOptions {
                countries: options.countries.clone(),
                focus: options.focus,
                bbox: options.bbox,
                ..TextSearchOptions::new(sought, 5)
            },
            &typed.request,
        )?;
        let houses = found.into_iter().filter(|hit| {
            let address = &hit.record.address;
            matches!(hit.record.layer.as_str(), "address" | "interpolation")
                && options
                    .layer
                    .as_ref()
                    .is_none_or(|layer| layer == &hit.record.layer)
                && address.housenumber.as_deref() == Some(number)
                && hit.matched.street == Some(PartMatch::Matched)
                && postcode.as_ref().is_none_or(|asked| {
                    address
                        .postcode
                        .as_deref()
                        .and_then(compact_postcode)
                        .as_ref()
                        == Some(asked)
                })
        });
        let completed = match being_typed {
            Some(_) => complete_typed(typed, houses)?,
            None => self.complete_stated(options, &reading, houses, &typed.request)?,
        };
        Ok(completed
            .map(|mut hit| {
                hit.highlights = typed_highlights(&options.query, &hit.record.label);
                vec![hit]
            })
            .unwrap_or(hits))
    }

    fn complete_stated(
        &self,
        options: &TextAutocompleteOptions,
        reading: &Reading,
        houses: impl Iterator<Item = TextSearchHit>,
        request: &Request,
    ) -> Result<Option<TextSearchHit>> {
        let judging = self.judging();
        let placer = judging.placer();
        let stated = placer.resolve_reading(reading, &options.countries)?;
        if reading
            .plan
            .context
            .iter()
            .rposition(|part| {
                matches!(part.label, Label::Locality | Label::Region | Label::Country)
            })
            .is_some_and(|piece| !resolves_piece(&stated, &reading.plan.context[piece]))
        {
            return Ok(None);
        }
        let mut outside = None;
        for mut hit in houses {
            if hit.placement == Placement::Beside && !hit.fallback {
                return Ok(Some(hit));
            }
            if hit.placement.is_outside() {
                outside.get_or_insert(hit);
                continue;
            }
            let verdict = placer.judge(&stated, &hit, request)?;
            let town = verdict.town.is_some_and(Stand::holds);
            if town
                && [verdict.region, verdict.country]
                    .into_iter()
                    .all(|stand| stand.is_none_or(|stand| stand == Stand::Holds))
            {
                return Ok(Some(hit));
            }
            if verdict.placement.is_outside() {
                hit.placement = verdict.placement;
            }
            outside.get_or_insert(hit);
        }
        Ok(outside.map(|mut hit| {
            hit.fallback = true;
            hit
        }))
    }

    pub(super) fn autocomplete_address(
        &self,
        options: &TextAutocompleteOptions,
        focus_only: bool,
        typed: &TypedPlaces<'_>,
    ) -> Result<Vec<TextSearchHit>> {
        let layers = match options.layer.as_deref() {
            None => &[Layer::Address, Layer::Interpolation][..],
            Some("address") => &[Layer::Address],
            Some("interpolation") => &[Layer::Interpolation],
            Some(_) => return Ok(Vec::new()),
        };
        let mut words = options.query.split_whitespace();
        if self.places
            || words.clone().take(3).count() < 3
            || !words.any(|word| is_numeric_token(word.trim_matches(',')))
        {
            return Ok(Vec::new());
        }

        crate::stop::check()?;
        let query = clean_query(options.query.trim());
        let Some(plan) = typed.first.as_ref().map(|reading| &reading.plan) else {
            return Ok(Vec::new());
        };
        let Some(number) = plan
            .house_number
            .as_ref()
            .filter(|number| number.plain().is_some())
        else {
            return Ok(Vec::new());
        };
        if plan.unit.is_some() || plan.subject_part.0 != Some(Label::Street) {
            return Ok(Vec::new());
        }
        let placed = self.queries().known_area_words(plan.locality_words())?;
        let nearby = if placed.is_empty() {
            if !plan.context.is_empty()
                || !plan.unplaced.is_empty()
                || !plan
                    .subject
                    .iter()
                    .any(|word| self.describes_street(&word.text))
            {
                return Ok(Vec::new());
            }
            let Some(focus) = options.focus else {
                return Ok(Vec::new());
            };
            Some(focus)
        } else if focus_only {
            return Ok(Vec::new());
        } else {
            None
        };
        let bbox = options.bbox.or_else(|| nearby.map(bias_bounds));

        let query_words = QueryWords::new(&query);
        let request = &typed.request;
        let stated = self.judging().placer().resolve(plan, &options.countries)?;
        for layer in layers {
            if nearby.is_some() && *layer != Layer::Interpolation {
                continue;
            }
            crate::stop::check()?;
            let search = Search {
                query_words: &query_words,
                filters: Filters::new(Some(layer.as_str()), &options.countries, bbox),
                focus: options.focus,
                limit: CHOOSER_HITS,
            };
            let Judged { mut hits, .. } = self.search_plan(
                plan,
                &stated,
                Attempt::Scoped,
                &search,
                request,
                &mut |offered| {
                    let hit = offered.hit;
                    Ok(
                        hit.record.address.housenumber.as_deref() == Some(number.text.as_str())
                            && nearby.is_none_or(|focus| within_bias(hit, focus)),
                    )
                },
            )?;
            hits.retain(|hit| {
                hit.matched.street == Some(PartMatch::Matched)
                    && (nearby.is_some()
                        || hit.matched.locality == Some(PartMatch::Matched)
                        || (*layer == Layer::Interpolation
                            && hit.matched.locality == Some(PartMatch::Partial)))
            });
            if !hits.is_empty() {
                hits.truncate(1);
                capture_margin(&mut hits, Numbered::Yes);
                for hit in &mut hits {
                    hit.highlights = typed_highlights(&query, &hit.record.label);
                }
                return Ok(hits);
            }
        }
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pack::fixture::PackFixture;
    use crate::search::test_corpus::*;
    use crate::test_support::TempDir;

    fn suggestion(id: &str, layer: &str, name: &str) -> TextSearchHit {
        TextSearchHit {
            score: 1.0,
            ..TextSearchHit::of_record(
                0,
                Summary {
                    id: id.to_string(),
                    layer: layer.to_string(),
                    name: name.to_string(),
                    label: name.to_string(),
                    ..street_summary()
                },
            )
        }
    }

    #[test]
    fn suggestions_mix_addresses_and_places_by_what_the_query_says() {
        let addresses = || {
            vec![
                suggestion("osm:node:1", "address", "10 Queen Street"),
                suggestion("osm:way:2", "street", "Queen Street"),
            ]
        };
        let places = || {
            vec![
                suggestion("osm:node:3", "poi", "Corner Store"),
                suggestion("osm:node:4", "poi", "Queen Bakery"),
            ]
        };
        assert_eq!(
            hit_ids(&mix_suggestions("queen", addresses(), places(), 0)),
            ["osm:node:4", "osm:node:1", "osm:way:2", "osm:node:3"],
            "a place named as typed first, then the addresses"
        );
        assert_eq!(
            hit_ids(&mix_suggestions("10 queen", addresses(), places(), 0)),
            ["osm:node:1", "osm:way:2", "osm:node:3", "osm:node:4"],
            "a house number asks for an address"
        );
        assert_eq!(mix_suggestions("queen", addresses(), places(), 2).len(), 2);
    }

    #[test]
    fn a_part_typed_near_the_caller_answers_what_is_near_first() {
        let hit = |id: &str, layer: &str, name: &str, focus_band: u8| TextSearchHit {
            signals: Signals {
                focus_band,
                ..Signals::default()
            },
            ..suggestion(id, layer, name)
        };
        let addresses = vec![hit("osm:way:1", "street", "Rest Area", 9)];
        let places = vec![
            hit("osm:node:2", "poi", "Restaurante Tio Pepe", 2),
            hit("osm:node:3", "poi", "Samos Restaurant", 2),
            hit("osm:node:4", "poi", "Far Restaurant", 9),
        ];
        let focused = mix("rest", addresses.clone(), places.clone(), 0, true, false);
        assert_eq!(
            hit_ids(&focused),
            ["osm:node:2", "osm:node:3", "osm:way:1", "osm:node:4"]
        );
        assert_eq!(
            hit_ids(&mix("rest", addresses, places, 0, false, false)),
            ["osm:node:2", "osm:way:1", "osm:node:3", "osm:node:4"]
        );
    }

    #[test]
    fn autocompletes_prefixes_and_hydrates_records_from_pack() {
        let searcher = TextSearcher::open(&*BASICS).expect("searcher");
        let hits = searcher
            .autocomplete_text(&TextAutocompleteOptions::new("kin", 5))
            .expect("autocomplete");

        assert!(!hits.is_empty());
        assert_eq!(hits[0].record.label, "10 King Street, Toronto, M5V 1A1");
    }

    #[test]
    fn autocompletes_with_layer_filter() {
        let searcher = TextSearcher::open(&*BASICS).expect("searcher");
        let hits = searcher
            .autocomplete_text(&TextAutocompleteOptions {
                layer: Some("street".to_string()),
                ..TextAutocompleteOptions::new("spa", 10)
            })
            .expect("autocomplete");

        assert_eq!(hit_ids(&hits), ["osm:way:29"]);
        assert_eq!(hits[0].record.layer, "street");
    }

    #[test]
    fn autocompletes_postcode_but_not_standalone_house_number_prefixes() {
        let searcher = TextSearcher::open(&*BASICS).expect("searcher");
        let postcode_hits = searcher
            .autocomplete_text(&TextAutocompleteOptions::new("nw16", 5))
            .expect("postcode autocomplete");
        let number_hits = searcher
            .autocomplete_text(&TextAutocompleteOptions::new("221", 5))
            .expect("number autocomplete");

        assert_eq!(postcode_hits.len(), 1);
        assert!(number_hits.is_empty());
        assert_eq!(postcode_hits[0].record.id, "osm:node:31");
    }

    #[test]
    fn autocompletes_area_words_and_abbreviated_words() {
        let searcher = TextSearcher::open(&*AUTOCOMPLETE).expect("searcher");
        let places = searcher.places();
        let suggested = |query: &str| {
            suggest_text(&searcher, &places, &TextAutocompleteOptions::new(query, 5))
                .expect("suggest")
                .into_iter()
                .map(|hit| hit.record.id)
                .collect::<Vec<_>>()
        };

        assert_eq!(suggested("tullys ballard"), ["osm:node:1001"]);
        assert_eq!(suggested("ballard tullys"), ["osm:node:1001"]);
        assert_eq!(suggested("fred meyer ballard"), ["osm:node:1003"]);
        assert_eq!(suggested("tullys ba"), ["osm:node:1001"]);
        assert_eq!(suggested("pike pl mar")[0], "osm:node:1004");
        assert_eq!(suggested("pike pl mkt")[0], "osm:node:1004");
        assert_eq!(suggested("2101 N 34th St")[0], "osm:node:1006");
        assert_eq!(suggested("2101 n 34")[0], "osm:node:1006");
        assert!(!suggested("ballard").contains(&"osm:node:1003".to_string()));
        assert_eq!(suggested("pike place mar"), ["osm:node:1004"]);
        assert_eq!(suggested("pike mkt"), ["osm:node:1004", "osm:node:1005"]);
    }

    #[test]
    fn autocompletes_a_house_number_after_its_street() {
        let searcher = TextSearcher::open(&*AUTOCOMPLETE).expect("searcher");
        let places = searcher.places();
        let first = |query: &str| {
            suggest_text(&searcher, &places, &TextAutocompleteOptions::new(query, 5))
                .expect("suggest")
                .first()
                .map(|hit| hit.record.id.clone())
        };

        assert_eq!(first("kerkstraat 12").as_deref(), Some("osm:node:2001"));
        assert_eq!(first("12 kerkstraat").as_deref(), Some("osm:node:2001"));
        assert_eq!(
            first("kerkstraat 12 amsterdam").as_deref(),
            Some("osm:node:2001")
        );
        assert_eq!(
            first("kerkstraat 29 amst").as_deref(),
            Some("osm:node:2002")
        );
        assert_eq!(first("pier 39").as_deref(), Some("osm:node:2003"));
    }

    #[test]
    fn a_short_number_after_a_street_finds_the_house_before_a_postcode() {
        let temp_dir = TempDir::new("autocomplete-street-number-postcode");
        let mut writer = PackFixture::create(&temp_dir).expect("writer");
        writer
            .add(
                &address_record("osm:node:1", "9", "King Street East", Some("Toronto"), None)
                    .into(),
                None,
            )
            .expect("house");
        for at in 0..8 {
            let postcode = format!("9810{at}");
            let record = AddressRecord {
                geometry: crate::geo::point_geometry(-122.33, 47.6),
                ..address_record(
                    &format!("osm:node:{}", at + 10),
                    &format!("90{at}"),
                    "South King Street",
                    None,
                    Some(&postcode),
                )
            };
            writer.add(&record.into(), None).expect("far house");
        }
        writer.finish().expect("finish");
        let searcher = TextSearcher::open(&temp_dir).expect("searcher");
        let places = searcher.places();
        let options = TextAutocompleteOptions {
            focus: Some([-79.38, 43.65]),
            ..TextAutocompleteOptions::new("king street 9", 5)
        };

        let found = suggest_text(&searcher, &places, &options).expect("suggest");
        assert_eq!(found[0].record.id, "osm:node:1");
    }

    #[test]
    fn a_postcode_written_apart_keeps_the_compact_record_ahead_of_a_street_prefix() {
        let at = [4.9, 52.37];
        let dir = corpus("autocomplete-spaced-postcode", |writer| {
            writer
                .add(&postcode_record("4321AB", Some("NL"), at), None)
                .expect("postcode");
            let address = address_record("osm:node:8", "4321", "Abbey Road", None, None);
            writer.add(&address.into(), None).expect("house");
        });
        let searcher = TextSearcher::open(&dir).expect("searcher");
        let query = "4321 AB";
        let request = searcher.request();
        let typed = searcher
            .typed_places(query, &[], &request)
            .expect("typed places");
        for focus in [None, Some(at)] {
            let options = TextAutocompleteOptions {
                focus,
                ..TextAutocompleteOptions::new(query, 5)
            };
            let mut hits = searcher.postcode_reading(&options).expect("postcode");
            assert!(typed.named_by_every_word(&hits[0]).expect("name"));
            hits.extend(
                searcher
                    .autocomplete(&options, &typed)
                    .expect("suggestions"),
            );
            typed.place(&mut hits, [0, 0]).expect("place");
            assert_eq!(hits[0].record.name, "4321AB");
            assert!(!hits[0].fallback);
        }
    }

    #[test]
    fn a_place_whose_own_name_holds_every_typed_word_is_not_placed_outside_the_town_in_it() {
        use crate::record::PlaceLayer::{Locality, Region};
        let temp_dir = TempDir::new("autocomplete-own-name");
        let mut writer = PackFixture::create(&temp_dir).expect("writer");
        let vellmark = place(
            &mut writer,
            Region,
            "Vellmark",
            ObjectType::Relation,
            1,
            [12.0, 50.0],
            None,
        );
        let varnholt = place(
            &mut writer,
            Locality,
            "Varnholt",
            ObjectType::Relation,
            2,
            [12.0, 50.0],
            chain(&[(Region, vellmark)]),
        );
        let quellby = place(
            &mut writer,
            Locality,
            "Quellby",
            ObjectType::Relation,
            3,
            [12.2, 50.1],
            chain(&[(Region, vellmark)]),
        );
        let grand = writer
            .add(
                &poi(
                    4,
                    "Varnholt Grand Airport",
                    "aeroway:aerodrome",
                    [12.2, 50.1],
                )
                .into(),
                chain(&[(Locality, quellby), (Region, vellmark)]),
            )
            .expect("grand airport");
        let field = writer
            .add(
                &poi(5, "Mill Field Airport", "aeroway:aerodrome", [12.0, 50.0]).into(),
                chain(&[(Locality, varnholt), (Region, vellmark)]),
            )
            .expect("field airport");
        writer.finish().expect("finish");
        let searcher = TextSearcher::open(&temp_dir).expect("searcher");
        let hit = |row| {
            TextSearchHit::of_record(row, searcher.pack.record_summary(row).expect("summary"))
        };
        let placed = |query: &str| {
            let request = searcher.request();
            let typed = searcher
                .typed_places(query, &[], &request)
                .expect("typed places");
            let mut hits = vec![hit(grand), hit(field)];
            typed.place(&mut hits, [0, 0]).expect("place");
            hits.into_iter()
                .map(|hit| (hit.record.id, hit.fallback))
                .collect::<Vec<_>>()
        };

        for query in ["varnholt airport", "varnholt airp", "airport varnholt"] {
            assert_eq!(
                placed(query),
                [
                    ("osm:node:4".to_string(), false),
                    ("osm:node:5".to_string(), false)
                ],
                "{query}"
            );
        }
        assert_eq!(placed("field airport varnholt")[0].0, "osm:node:5");
    }

    #[test]
    fn a_number_typed_after_an_other_name_keeps_the_place_it_names() {
        let temp_dir = TempDir::new("autocomplete-alias-number");
        let mut writer = PackFixture::create(&temp_dir).expect("writer");
        let pier = PoiRecord {
            alt_names: vec!["Dock 39".to_string()],
            ..poi(1, "Pier 39", "tourism:attraction", [-122.41, 37.81])
        };
        writer.add(&pier.into(), None).expect("pier");
        let house = address_record("osm:node:2", "39", "Harbor Road", Some("Oakland"), None);
        let dock = PoiRecord {
            address: Some(house.address),
            ..poi(2, "Dock", "leisure:marina", [-122.27, 37.8])
        };
        writer.add(&dock.into(), None).expect("dock");
        writer.finish().expect("finish");
        let searcher = TextSearcher::open(&temp_dir).expect("searcher");
        let places = searcher.places();

        let found = suggest_text(
            &searcher,
            &places,
            &TextAutocompleteOptions::new("dock 39", 5),
        )
        .expect("suggest");
        assert!(found.iter().any(|hit| hit.record.id == "osm:node:1"));
    }

    #[test]
    fn a_house_number_is_read_from_the_number_that_finds_a_house() {
        let searcher = TextSearcher::open(&*AUTOCOMPLETE).expect("searcher");
        let places = searcher.places();
        let first = |query: &str| {
            suggest_text(
                &searcher,
                &places,
                &TextAutocompleteOptions {
                    query: query.to_string(),
                    limit: 5,
                    layer: None,
                    countries: Vec::new(),
                    focus: Some([6.57, 52.36]),
                    bbox: None,
                },
            )
            .expect("suggest")
            .first()
            .map(|hit| hit.record.id.clone())
        };

        for query in ["3e esweg 1", "3e Esweg 1, W", "3e esweg 1 wierd"] {
            assert_eq!(first(query).as_deref(), Some("osm:node:2005"), "{query}");
        }
        assert_eq!(first("1e esweg 1").as_deref(), Some("osm:node:2006"));
        for query in ["rozengaard 14 18", "Rozengaard 14 18, Le"] {
            assert_eq!(first(query).as_deref(), Some("osm:node:2007"), "{query}");
        }
    }

    #[test]
    fn a_house_with_the_typed_number_goes_before_a_unit_under_it() {
        let searcher = TextSearcher::open(&*AUTOCOMPLETE).expect("searcher");
        let places = searcher.places();
        let first = |query: &str| {
            suggest_text(
                &searcher,
                &places,
                &TextAutocompleteOptions {
                    query: query.to_string(),
                    limit: 5,
                    layer: None,
                    countries: Vec::new(),
                    focus: None,
                    bbox: None,
                },
            )
            .expect("suggest")
            .first()
            .map(|hit| hit.record.id.clone())
        };
        for query in [
            "bahnhofstrasse 1 zur",
            "Bahnhofstrasse 1, Zurz",
            "bahnhofstrasse 1",
        ] {
            assert_eq!(first(query).as_deref(), Some("osm:node:2010"), "{query}");
        }
    }

    #[test]
    fn autocompletes_a_common_word_past_the_expansion_cap() {
        let temp_dir = TempDir::new("autocomplete-common-completion");
        let mut writer = PackFixture::create(&temp_dir).expect("writer");
        let store =
            |object_id, name: &str| poi(object_id, name, "shop:convenience", [-122.34, 47.61]);
        let cap = i64::from(AUTOCOMPLETE_PREFIX_MAX_EXPANSIONS);
        for at in 0..cap + 76 {
            writer
                .add(&store(at + 10, &format!("Mara{at:04}")).into(), None)
                .expect("filler");
        }
        for (at, name) in ["Pike Place Market", "Fish Market", "Flower Market"]
            .into_iter()
            .enumerate()
        {
            writer
                .add(&store(at as i64 + 1, name).into(), None)
                .expect("market");
        }
        writer.finish().expect("finish");
        let searcher = TextSearcher::open(&temp_dir).expect("searcher");
        let places = searcher.places();
        let options = TextAutocompleteOptions::new("pike place mar", 5);

        let in_order = places
            .completion(&Request::new(Budget::DEFAULT))
            .autocomplete_as(&options, Completion::InOrder)
            .expect("in order");
        assert_eq!(in_order[0].record.id, "osm:node:1");
        let found = suggest_text(&searcher, &places, &options).expect("suggest");
        assert_eq!(found[0].record.id, "osm:node:1");
    }

    #[test]
    fn autocompletes_the_branch_near_the_focus_before_known_far_ones() {
        let searcher = TextSearcher::open(&*AUTOCOMPLETE).expect("searcher");
        let options = TextAutocompleteOptions {
            focus: Some([13.40, 52.52]),
            ..TextAutocompleteOptions::new("greggs", 5)
        };

        let found = suggest_text(&searcher, &searcher.places(), &options).expect("suggest");
        assert_eq!(found[0].record.id, "osm:node:4001");
    }

    #[test]
    fn autocompletes_the_near_match_before_a_better_far_one() {
        let searcher = TextSearcher::open(&*AUTOCOMPLETE).expect("searcher");
        let first = |focus| {
            let options = TextAutocompleteOptions {
                focus: Some(focus),
                ..TextAutocompleteOptions::new("alki point", 5)
            };
            suggest_text(&searcher, &searcher.places(), &options).expect("suggest")[0]
                .record
                .id
                .clone()
        };

        assert_eq!(first([-112.33, 47.61]), "osm:node:5002");
        assert_eq!(first([-113.4, 47.61]), "osm:node:5001");
    }

    #[test]
    fn autocompletes_a_known_town_typed_whole_before_near_shops() {
        let searcher = TextSearcher::open(&*AUTOCOMPLETE).expect("searcher");
        let first = |query: &str| {
            let options = TextAutocompleteOptions {
                focus: Some([-102.33, 47.61]),
                ..TextAutocompleteOptions::new(query, 5)
            };
            suggest_text(&searcher, &searcher.places(), &options).expect("suggest")[0]
                .record
                .id
                .clone()
        };

        assert_eq!(first("paris"), "osm:node:6001");
        assert_eq!(first("moxee"), "osm:node:6004");
    }

    #[test]
    fn a_far_town_needs_its_whole_name_typed_to_lead() {
        let searcher = TextSearcher::open(&*AUTOCOMPLETE).expect("searcher");
        let options = TextAutocompleteOptions {
            focus: Some([-107.33, 47.61]),
            ..TextAutocompleteOptions::new("amazon", 1)
        };

        let found = suggest_text(&searcher, &searcher.places(), &options).expect("suggest");
        assert_eq!(found[0].record.id, "osm:way:7002");
    }

    #[test]
    fn autocompletes_through_a_typo() {
        let searcher = TextSearcher::open(&*AUTOCOMPLETE).expect("searcher");
        let first = |query: &str| {
            let options = TextAutocompleteOptions::new(query, 5);
            suggest_text(&searcher, &searcher.places(), &options)
                .expect("suggest")
                .first()
                .map(|hit| hit.record.id.clone())
        };

        assert_eq!(first("blackbirs").as_deref(), Some("osm:node:9001"));
        assert_eq!(first("blcakb").as_deref(), Some("osm:node:9001"));
        assert_eq!(
            first("gasworks harbro mark").as_deref(),
            Some("osm:node:9002")
        );
        assert_eq!(first("xlackbirds"), None);
    }

    #[test]
    fn a_suggestion_marks_where_its_label_has_what_was_typed() {
        let searcher = TextSearcher::open(&*AUTOCOMPLETE).expect("searcher");
        let first = |query: &str| {
            let options = TextAutocompleteOptions::new(query, 5);
            let hit = suggest_text(&searcher, &searcher.places(), &options)
                .expect("suggest")
                .into_iter()
                .next()
                .expect("a suggestion");
            let ranges = hit
                .highlights
                .iter()
                .map(|range| (range.start, range.end))
                .collect::<Vec<_>>();
            (hit.record.label, ranges)
        };
        let (palace, cafe) = ("Palais de l'Élysée", "Café Łódź");
        let house = "10 King Street, Toronto";
        for (typed, label, ranges) in [
            ("starb", "Starbucks", vec![(0, 5)]),
            ("lake shore", "Lake Shore Market", vec![(0, 4), (5, 10)]),
            ("lake sh", "Lake Shore Market", vec![(0, 4), (5, 7)]),
            ("shore mar", "Lake Shore Market", vec![(5, 10), (11, 14)]),
            ("elysee", palace, vec![(12, 18)]),
            (
                "palais de l'ely",
                palace,
                vec![(0, 6), (7, 9), (10, 11), (12, 15)],
            ),
            ("starbuks", "Starbucks", vec![(0, 9)]),
            ("strabu", "Starbucks", vec![(0, 6)]),
            (
                "lake sohre mark",
                "Lake Shore Market",
                vec![(0, 4), (5, 10), (11, 15)],
            ),
            ("lodz", cafe, vec![(5, 9)]),
            ("cafe lo", cafe, vec![(0, 4), (5, 7)]),
            ("10 king st", house, vec![(0, 2), (3, 7), (8, 10)]),
            ("king street 10", house, vec![(0, 2), (3, 7), (8, 14)]),
            ("toronto king", house, vec![(3, 7), (16, 23)]),
            ("king st tor", house, vec![(3, 7), (8, 14), (16, 19)]),
            ("sbux", "Starbucks", Vec::new()),
        ] {
            assert_eq!(first(typed), (label.to_string(), ranges), "{typed}");
        }
        assert_eq!(cafe.char_indices().nth(5).map(|(byte, _)| byte), Some(6));
        assert_eq!(cafe.chars().skip(5).take(4).collect::<String>(), "Łódź");
    }

    #[test]
    fn a_near_typo_leads_a_far_exact_spelling() {
        let searcher = TextSearcher::open(&*AUTOCOMPLETE).expect("searcher");
        let options = |focus| TextAutocompleteOptions {
            focus,
            ..TextAutocompleteOptions::new("moonbuks", 5)
        };

        let near = suggest_text(
            &searcher,
            &searcher.places(),
            &options(Some([-92.33, 47.61])),
        )
        .expect("suggest");
        assert_eq!(near[0].record.name, "Moonbucks");
        assert!(near.iter().any(|hit| hit.record.id == "osm:node:11001"));
        let anywhere =
            suggest_text(&searcher, &searcher.places(), &options(None)).expect("suggest");
        assert_eq!(anywhere[0].record.id, "osm:node:11001");
    }

    #[test]
    fn a_near_typo_street_outlasts_far_pois() {
        let searcher = TextSearcher::open(&*AUTOCOMPLETE).expect("searcher");
        let options = TextAutocompleteOptions {
            focus: Some([-84.0, 40.0]),
            ..TextAutocompleteOptions::new("sunbuks", 1)
        };

        let found = suggest_text(&searcher, &searcher.places(), &options).expect("suggest");
        assert_eq!(found[0].record.id, "osm:way:12004");
    }

    #[test]
    fn a_typed_word_stands_for_its_forms_prefixes_and_contractions() {
        assert!(types_word("market", "market", false));
        assert!(types_word("mar", "market", true));
        assert!(!types_word("mar", "market", false));
        assert!(types_word("pl", "place", false));
        assert!(types_word("n", "north", false));
        assert!(types_word("north", "n", false));
        assert!(types_word("mkt", "market", false));
        assert!(!types_word("cit", "chipotle", true));
        assert!(unlisted_contraction("mkt"));
        assert!(!unlisted_contraction("pl"));
        assert!(!unlisted_contraction("market"));

        let words = |query: &str| autocomplete_query_tokens(query);
        assert!(name_starts_as(
            "Pike Place Market",
            &words("pike pl mkt"),
            false
        ));
        assert!(name_starts_as(
            "Pike Place Market",
            &words("pike place mar"),
            false
        ));
        assert!(!name_starts_as(
            "Pike Place Market",
            &words("place pike"),
            false
        ));
        assert!(!name_starts_as("Pike", &words("pike place"), false));
        assert!(!name_starts_as(
            "Pike Place Market",
            &words("pike plcae mar"),
            false
        ));
        assert!(name_starts_as(
            "Pike Place Market",
            &words("pike plcae mar"),
            true
        ));
        assert!(name_starts_as("Space Needle", &words("spce"), true));
    }

    #[test]
    fn autocomplete_ignores_blank_and_short_queries() {
        let searcher = TextSearcher::open(&*BASICS).expect("searcher");

        assert!(
            searcher
                .autocomplete_text(&TextAutocompleteOptions::new(" ", 5))
                .expect("blank autocomplete")
                .is_empty()
        );
        assert!(
            searcher
                .autocomplete_text(&TextAutocompleteOptions::new("k", 5))
                .expect("single character autocomplete")
                .is_empty()
        );
        assert!(
            searcher
                .autocomplete_text(&TextAutocompleteOptions::new("ki", 5))
                .expect("two character autocomplete")
                .is_empty()
        );
    }

    #[test]
    fn autocomplete_retries_country_codes_only_for_numbered_addresses() {
        let options = TextAutocompleteOptions::new("82 Smith St, Providence, RI 02903, USA", 5);
        let normalized = autocomplete_country_alias(&options).expect("country alias");
        assert_eq!(normalized.query, "82 Smith St, Providence, RI 02903, US");
        assert_eq!(normalized.countries, ["US"]);
        assert!(autocomplete_country_alias(&normalized).is_none());
        assert!(
            autocomplete_country_alias(&TextAutocompleteOptions {
                countries: vec!["CA".to_string()],
                ..options.clone()
            })
            .is_none()
        );
        assert!(
            autocomplete_country_alias(&TextAutocompleteOptions {
                query: "Providence, USA".to_string(),
                ..options
            })
            .is_none()
        );
    }
}
