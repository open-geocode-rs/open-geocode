use std::collections::VecDeque;

use super::*;

pub(super) fn spelt(
    queries: &queries::Queries<'_>,
    plan: &QueryPlan,
    spellings: &Arc<Spellings>,
) -> Result<QueryPlan> {
    let mut spelt = plan.clone();
    for part in &mut spelt.context {
        let Some(words) = part.corrected.take() else {
            continue;
        };
        let reaches =
            words.len() == part.words.len()
                && part.words.iter().zip(&words).all(|(written, word)| {
                    written == word || typo_distance(written, word).is_some()
                });
        if reaches && queries.known_area_words(&part.words)?.len() < part.words.len() {
            part.words = words;
            part.respelt = true;
        }
    }
    spelt.spellings = Arc::clone(spellings);
    Ok(spelt)
}

fn written_street_name(tagger: &LatticeTagger, text: &str) -> Option<String> {
    let mut words = text.split_whitespace();
    let number = words.next().filter(|word| is_numeric_token(word))?;
    let kind = words.next()?;
    let title = words.next()?.trim_end_matches('.');
    let (_, full) = PLACE_SHORT_FORMS
        .iter()
        .find(|(short, _)| title.eq_ignore_ascii_case(short))?;
    let rest = words.collect::<Vec<_>>();
    let name = search_key(rest.first()?)?;
    let kind = search_key(kind)?;
    let dictionary = tagger.dictionaries();
    let street = std::iter::once(kind.clone())
        .chain(lattice::other_forms(&kind))
        .find(|word| {
            (is_street_type(word) || dictionary.is_street_type(word))
                && dictionary.contains(NameField::Street, &format!("{word} {full} {name}"))
        })?;
    Some(format!("{number} {street} {full} {}", rest.join(" ")))
}

fn prefer_separate_units(pieces: &[Vec<Tagged>], breaks: &[bool], kept: &mut [bool]) {
    let street = breaks
        .iter()
        .position(|split| *split)
        .filter(|&end| end >= 2)
        .and_then(|end| {
            pieces.iter().zip(kept.iter()).find_map(|(reading, keep)| {
                (*keep
                    && reading.get(end)?.label == Label::Locality
                    && reading[0].label == Label::HouseNumber
                    && reading[1..end]
                        .iter()
                        .all(|word| word.label == Label::Street))
                .then(|| (end, &reading[end..]))
            })
        });
    let separate = |pieces: &[Tagged]| {
        if let Some((end, town)) = street
            && pieces.get(end..) == Some(town)
            && matches!(pieces[0].label, Label::HouseNumber | Label::Unit)
            && is_numeric_token(&pieces[0].token)
            && pieces[1..end].iter().all(|word| {
                word.label == Label::Unit
                    && word.token.chars().all(char::is_alphabetic)
                    && word.token.chars().count() > 1
                    && !designates_unit(&word.token)
            })
        {
            return false;
        }
        !pieces.windows(2).enumerate().any(|(at, pair)| {
            breaks.get(at + 1).copied().unwrap_or(false)
                && pair[0].label == Label::Unit
                && pair[1].label == Label::Unit
                && pair[1].token.chars().all(char::is_alphabetic)
                && pair[1].token.chars().count() > 1
                && (!designates_unit(&pair[0].token)
                    || (at > 0 && pieces[at - 1].label == Label::Unit))
        })
    };
    if pieces
        .iter()
        .zip(kept.iter())
        .any(|(reading, keep)| *keep && separate(reading))
    {
        for (reading, keep) in pieces.iter().zip(kept) {
            *keep &= separate(reading);
        }
    }
}

fn text_reading_count(from_text: &[bool]) -> usize {
    from_text
        .iter()
        .take_while(|from| **from)
        .count()
        .max(usize::from(!from_text.is_empty()))
}

fn code_readings(
    queries: &queries::Queries<'_>,
    first: &lattice::ParsedQuery,
) -> Result<Vec<lattice::ParsedQuery>> {
    let pieces = &first.pieces;
    let Some(at) = pieces
        .iter()
        .rposition(|part| part.label != Label::Postcode)
    else {
        return Ok(Vec::new());
    };
    let code = &pieces[at];
    if !matches!(
        code.label,
        Label::Region | Label::Country | Label::Locality | Label::Other
    ) || code.token.len() != 2
        || !code
            .token
            .bytes()
            .all(|letter| letter.is_ascii_alphabetic())
    {
        return Ok(Vec::new());
    }
    let start = pieces[..at]
        .iter()
        .rposition(|part| !matches!(part.label, Label::Locality | Label::Other))
        .map_or(0, |last| last + 1);
    let town = &pieces[start..at];
    if town.is_empty() || start > 0 && town.iter().any(|part| part.label != Label::Locality) {
        return Ok(Vec::new());
    }
    let table = queries.place_table;
    let name = town
        .iter()
        .map(|part| part.token.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let towns = table.exact(&name);
    if towns.is_empty() || !table.exact(&format!("{name} {}", code.token)).is_empty() {
        return Ok(Vec::new());
    }
    let (mut region, mut country) = (None, None);
    for id in table.exact(&code.token) {
        let entry = table.entry(id)?;
        let Some(role) = placement::code_role(queries.pack, &entry, &code.token) else {
            continue;
        };
        let extent = table.extent(id)?;
        let best = if role == Label::Country {
            &mut country
        } else {
            &mut region
        };
        for &town in &towns {
            let named = table.entry(town)?;
            if named.tier == Some(PlaceLayer::Locality) && table.extent(town)?.intersects(&extent) {
                *best = (*best).max(Some(named.importance));
            }
        }
    }
    let mut roles = [(Label::Region, region), (Label::Country, country)];
    roles.sort_by_key(|(role, importance)| (std::cmp::Reverse(*importance), *role != code.label));
    let mut readings = Vec::new();
    for (role, importance) in roles {
        if importance.is_some() {
            let mut read = first.clone();
            for part in &mut read.pieces[start..at] {
                part.label = Label::Locality;
            }
            read.pieces[at].label = role;
            read.nesting = PlaceNesting::Nested;
            readings.push(read);
        }
    }
    Ok(readings)
}

pub(super) fn readings(
    queries: &queries::Queries<'_>,
    query_text: &str,
    context: &[ContextPart],
    parses: Parses,
    request: &Request,
) -> Result<Readings> {
    if !context.is_empty() || parses != Parses::All {
        return read(queries, query_text, context, parses);
    }
    let key = (queries.places, query_text.to_owned());
    if let Some(held) = request.known.readings.borrow().get(&key) {
        return Ok(Readings::clone(held));
    }
    let made = Rc::new(read(queries, query_text, context, parses)?);
    request
        .known
        .readings
        .borrow_mut()
        .insert(key, Rc::clone(&made));
    Ok(Readings::clone(&made))
}

fn read(
    queries: &queries::Queries<'_>,
    query_text: &str,
    context: &[ContextPart],
    parses: Parses,
) -> Result<Readings> {
    let mut plans = Vec::<QueryPlan>::new();
    let mut scores = Vec::<f32>::new();
    let mut pieces = Vec::<Vec<Tagged>>::new();
    let mut nestings = Vec::<PlaceNesting>::new();
    let compound_unit = query_text.rfind('#').and_then(|at| {
        let before = &query_text[..at];
        if queries.places || !before.contains(char::is_numeric) {
            return None;
        }
        let signed = &query_text[at..];
        let unit = number_reading::signed_unit(signed)?;
        let key = search_key(unit)?;
        if !key.contains(' ') {
            return None;
        }
        let following = &signed[1..].trim_start()[unit.len()..];
        Some((format!("{before}{following}"), key))
    });
    let parsing_text = compound_unit.as_ref().map_or(query_text, |(text, _)| text);
    let expanded = (!queries.places)
        .then(|| written_street_name(queries.tagger, parsing_text))
        .flatten();
    let parsing_text = expanded.as_deref().unwrap_or(parsing_text);
    let (parsed, explanation) = if parses == Parses::AddressLine {
        queries
            .tagger
            .parse_address_line_n(parsing_text, STRUCTURED_READINGS)
    } else {
        queries
            .tagger
            .parse_explained_n(parsing_text, STRUCTURED_READINGS)
    };
    let mut from_text = Vec::<bool>::new();
    let breaks = Tokens::new(parsing_text).breaks;
    let codes = parsed
        .first()
        .map(|first| code_readings(queries, first))
        .transpose()?
        .unwrap_or_default();
    let alternatives = codes.into_iter().map(|parsed| (0, parsed));
    for (index, parsed) in alternatives.chain(parsed.into_iter().enumerate()) {
        let written = written_country(queries.tagger, &parsed.pieces);
        let read = country_not_town(parsed.pieces, written, parsed.country);
        let mut plan =
            QueryPlan::from_tagged(&read, &parsed.corrections, &breaks, context, |word| {
                queries.tagger.dictionaries().describes_street(word)
            });
        if let Some(plan) = &mut plan
            && plan.house_number.is_some()
            && let Some((_, unit)) = &compound_unit
        {
            plan.unit = Some(unit.clone());
            plan.unit_words = unit.split_whitespace().map(str::to_owned).collect();
        }
        if let Some(plan) = plan
            .map(|plan| queries.with_number_forms(plan))
            .transpose()?
            && !plans.contains(&plan)
        {
            plans.push(plan);
            scores.push(parsed.score);
            nestings.push(parsed.nesting);
            pieces.push(read);
            from_text.push(index < lattice::N_BEST);
        }
    }
    let numbered = parses == Parses::AddressLine
        && plans
            .first()
            .is_some_and(|plan| plan.house_number.is_some());
    let units =
        plans.len() > 1 && breaks.contains(&true) && plans.iter().any(|plan| plan.unit.is_some());
    if numbered || units {
        let mut kept = plans
            .iter()
            .map(|plan| !numbered || plan.house_number.is_some())
            .collect::<Vec<_>>();
        if units {
            prefer_separate_units(&pieces, &breaks, &mut kept);
        }
        let keep = |index: usize| kept[index];
        plans = filter_by(plans, keep);
        scores = filter_by(scores, keep);
        pieces = filter_by(pieces, keep);
        nestings = filter_by(nestings, keep);
        from_text = filter_by(from_text, keep);
    }
    let text_count = text_reading_count(&from_text);
    Ok(Readings {
        plans,
        scores,
        pieces,
        nestings,
        explanation: explanation.map(Arc::new),
        text_count,
    })
}

pub(super) fn append_trimmed(
    tagger: &LatticeTagger,
    readings: &mut Vec<Reading>,
    text_count: usize,
) {
    let looked_up = readings.len();
    let parsed = text_count.min(looked_up);
    for index in 0..parsed {
        if let Some(plan) = trim_plan(tagger, &readings[index].plan)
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
}

fn trim_plan(tagger: &LatticeTagger, plan: &QueryPlan) -> Option<QueryPlan> {
    let words = plan.subject_texts();
    if words.len() < 2 || tagger.names_street(&words) {
        return None;
    }
    let (start, end) = (1..words.len()).rev().find_map(|length| {
        (0..=words.len() - length)
            .map(|start| (start, start + length))
            .find(|&(start, end)| {
                let run = &words[start..end];
                run.iter()
                    .any(|word| !tagger.dictionaries().describes_street(word))
                    && tagger.names_street(run)
            })
    })?;
    let mut trimmed = plan.clone();
    let subject = std::mem::take(&mut trimmed.subject);
    for (index, mut word) in subject.into_iter().enumerate() {
        if (start..end).contains(&index) {
            word.required = !tagger.dictionaries().describes_street(&word.text);
            trimmed.subject.push(word);
        } else {
            trimmed.optional.push(word.text);
        }
    }
    Some(trimmed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Parses {
    All,
    AddressLine,
}

#[derive(Clone)]
pub(super) struct Readings {
    pub(super) plans: Vec<QueryPlan>,
    pub(super) scores: Vec<f32>,
    pub(super) pieces: Vec<Vec<Tagged>>,
    pub(super) nestings: Vec<PlaceNesting>,
    pub(super) explanation: Option<Arc<Explanation>>,
    pub(super) text_count: usize,
}

impl Readings {
    pub(super) fn text_readings(self, tagger: &LatticeTagger) -> Vec<Reading> {
        let text_count = self.text_count;
        let mut readings = self.into_readings();
        readings.truncate(text_count);
        append_trimmed(tagger, &mut readings, text_count);
        readings
    }

    pub(super) fn into_readings(self) -> Vec<Reading> {
        let Self {
            plans,
            scores,
            pieces,
            nestings,
            ..
        } = self;
        plans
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
            .collect::<Vec<_>>()
    }
}

pub(super) fn query_fields<T>(
    query_text: &str,
    pieces: &[Tagged],
    word: impl Fn(&Tagged, &str, Option<char>) -> T,
) -> Vec<Vec<(Vec<T>, Label)>> {
    let tokens = Tokens::new(query_text);
    let aligned = tokens.len() == pieces.len();
    let mut fields = Vec::<Vec<(Vec<T>, Label)>>::new();
    for (at, piece) in pieces.iter().enumerate() {
        if at == 0 || (aligned && tokens.breaks[at]) {
            fields.push(Vec::new());
        }
        let field = fields.last_mut().expect("the first token opens a field");
        let word = if aligned {
            word(piece, &tokens.words[at], tokens.joiners[at])
        } else {
            word(piece, &piece.token, None)
        };
        match field.last_mut() {
            Some((words, label)) if *label == piece.label => words.push(word),
            _ => field.push((vec![word], piece.label)),
        }
    }
    fields
}

pub(super) fn clean_query(query: &str) -> String {
    let query = query.replace('\u{fffd}', "");
    let mut words = Vec::<String>::new();
    for word in query.split_whitespace() {
        let characters = word.chars().collect::<Vec<_>>();
        let mut piece = String::new();
        for (at, &character) in characters.iter().enumerate() {
            if at > 0 {
                let before = characters[at - 1];
                let run_before = characters[..at]
                    .iter()
                    .rev()
                    .take_while(|character| character.is_alphabetic())
                    .count();
                let run_after = characters[at..]
                    .iter()
                    .take_while(|character| character.is_alphabetic())
                    .count();
                let lower_before = characters[..at]
                    .iter()
                    .rev()
                    .take_while(|character| character.is_lowercase())
                    .count();
                let spaced = |character: char| {
                    use unicode_script::{Script, UnicodeScript};
                    !lattice::is_unspaced(character) && character.script() != Script::Hangul
                };
                let split = (before.is_alphabetic()
                    && spaced(before)
                    && character.is_ascii_digit()
                    && run_before >= 3)
                    || (before.is_ascii_digit()
                        && character.is_alphabetic()
                        && spaced(character)
                        && run_after >= 4
                        && !number_reading::is_french_suffix(&characters[at..at + run_after]))
                    || (before.is_lowercase() && character.is_uppercase() && lower_before >= 4);
                if split && !piece.is_empty() {
                    words.push(std::mem::take(&mut piece));
                }
            }
            piece.push(character);
        }
        if !piece.is_empty() {
            words.push(piece);
        }
    }
    let key = |word: &String| {
        word.chars()
            .filter(|character| character.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect::<String>()
    };
    let mut at = 0;
    while at < words.len() {
        let longest = (words.len() - at) / 2;
        let repeated = (2..=longest).rev().find(|&len| {
            (0..len).all(|offset| {
                let word = key(&words[at + offset]);
                !word.is_empty() && word == key(&words[at + len + offset])
            })
        });
        match repeated {
            Some(len) => {
                words.drain(at + len..at + 2 * len);
            }
            None => at += 1,
        }
    }
    words.join(" ")
}

fn written_country(tagger: &LatticeTagger, pieces: &[Tagged]) -> Option<(String, Range<usize>)> {
    let dictionaries = tagger.dictionaries();
    let covered = |country: &CountryCode| dictionaries.country_weight(*country) > 0.0;
    let country_of = |pieces: &[Tagged]| {
        let words = pieces
            .iter()
            .map(|piece| piece.token.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        dictionary_key(&words)
            .and_then(|key| dictionaries.get(NameField::Country, &key))
            .and_then(|entry| entry.country)
            .filter(covered)
    };
    let mut ends = vec![pieces.len()];
    if pieces.len() > 1
        && matches!(
            pieces[pieces.len() - 1].label,
            Label::Postcode | Label::Country
        )
    {
        ends.push(pieces.len() - 1);
    }
    for end in ends {
        for take in (1..=3.min(end)).rev() {
            let window = &pieces[end - take..end];
            if window.iter().any(|piece| {
                matches!(
                    piece.label,
                    Label::Region
                        | Label::Postcode
                        | Label::Street
                        | Label::HouseNumber
                        | Label::Unit
                )
            }) {
                continue;
            }
            if let Some(country) = country_of(window) {
                return Some((country.as_str().to_ascii_uppercase(), end - take..end));
            }
        }
    }
    None
}

fn country_not_town(
    mut pieces: Vec<Tagged>,
    written: Option<(String, Range<usize>)>,
    parsed: Option<CountryCode>,
) -> Vec<Tagged> {
    if let Some((country, at)) = written
        && parsed.is_some_and(|parsed| parsed.as_str().eq_ignore_ascii_case(&country))
        && pieces[at.clone()]
            .iter()
            .all(|piece| piece.label == Label::Locality)
    {
        for piece in &mut pieces[at] {
            piece.label = Label::Country;
        }
    }
    pieces
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FormKind {
    French,
    Variant,
    Ordinal,
    Street,
    Abbreviation,
}

#[derive(Clone)]
pub(super) struct FormText {
    pub(super) text: String,
    pub(super) kind: FormKind,
    pub(super) number: Option<number_reading::AddressVariant>,
}

enum Form {
    Written(Box<FormText>),
    Renamed(Box<Reading>),
}

pub(super) fn form_texts(query_text: &str, layer: Option<&str>) -> Vec<FormText> {
    if layer.is_some_and(|layer| layer != Layer::Address.as_str()) {
        return Vec::new();
    }
    let french = number_reading::french_variant(query_text, layer, None).map(|variant| FormText {
        text: variant.query.clone(),
        kind: FormKind::French,
        number: Some(variant),
    });
    let variant = number_reading::address_variant(query_text).map(|variant| FormText {
        text: variant.query.clone(),
        kind: FormKind::Variant,
        number: Some(variant),
    });
    let ordinals = ordinal_texts(query_text).into_iter().map(|text| FormText {
        text,
        kind: FormKind::Ordinal,
        number: None,
    });
    let mut forms = Vec::<FormText>::new();
    for form in french.into_iter().chain(variant).chain(ordinals) {
        if form.text != query_text && !forms.iter().any(|held| held.text == form.text) {
            forms.push(form);
        }
    }
    forms
}

fn ordinal_texts(query_text: &str) -> Vec<String> {
    let Some(key) = search_key(query_text) else {
        return Vec::new();
    };
    let expanded = expand_address_abbreviations(&key);
    let mut words = expanded.split_whitespace().collect::<Vec<_>>();
    let Some((index, number)) = words
        .windows(2)
        .enumerate()
        .skip(1)
        .find_map(|(index, pair)| {
            if !is_street_type(pair[1]) {
                return None;
            }
            street_ordinal_number(pair[0]).map(|number| (index, number))
        })
    else {
        return Vec::new();
    };
    words[index] = number;
    let street_type = words[index + 1];
    let abbreviated = STREET_TYPE_ABBREVIATIONS
        .iter()
        .find_map(|(short, full)| (*full == street_type).then_some(*short));
    let mut texts = Vec::new();
    for road_type in std::iter::once(street_type).chain(abbreviated) {
        words[index + 1] = road_type;
        texts.push(words.join(" "));
    }
    texts
}

pub(super) struct FormRequest<'f, 'q> {
    pub(super) query_text: &'f str,
    pub(super) context: &'f [ContextPart],
    pub(super) parses: Parses,
    pub(super) forms: Vec<FormText>,
    pub(super) structured: Option<&'f StructuredIndex>,
    pub(super) search: &'f Search<'q>,
    pub(super) request: &'f Request,
}

impl TextSearcher {
    pub(super) fn read_forms(
        &self,
        form: FormRequest<'_, '_>,
        held: &mut Vec<Reading>,
        stated: &mut Vec<StatedPlaces>,
        accept: &mut impl FnMut(&Offered<'_>) -> Result<bool>,
        pool: &mut Pool,
    ) -> Result<()> {
        let FormRequest {
            query_text,
            context,
            parses,
            mut forms,
            structured,
            search,
            request,
        } = form;
        let filters = &search.filters;
        let Some(first) = held.first() else {
            return Ok(());
        };
        let numbered = first.plan.house_number.is_some();
        if self.places || !forms_run(filters.layer, pool, held) {
            return Ok(());
        }
        let french_answered = pool.candidates.iter().any(|candidate| {
            let hit = &candidate.hit;
            matched_house(hit)
                && hit.record.layer == Layer::Address.as_str()
                && ![hit.matched.postcode, hit.matched.country]
                    .contains(&Some(PartMatch::Unmatched))
        });
        forms.retain(|form| match form.kind {
            FormKind::French => !french_answered,
            FormKind::Variant => true,
            FormKind::Ordinal | FormKind::Street => numbered,
            FormKind::Abbreviation => !pool
                .candidates
                .iter()
                .any(|candidate| reads_street(&candidate.hit, numbered)),
        });
        if numbered && filters.layer != Some(Layer::Street.as_str()) && request.allows_search() {
            for text in self.abbreviated_streets(query_text, filters, pool, request)? {
                if !forms.iter().any(|form| form.text == text) {
                    forms.push(FormText {
                        text,
                        kind: FormKind::Street,
                        number: None,
                    });
                }
            }
        }
        let renamed = self.renamed_streets(held, &pool.candidates)?;
        if forms.is_empty() && renamed.is_empty() {
            return Ok(());
        }
        let mut forms = forms
            .into_iter()
            .map(Box::new)
            .map(Form::Written)
            .chain(renamed.into_iter().map(Box::new).map(Form::Renamed))
            .collect::<VecDeque<_>>();
        let focused;
        let search = match search.focus {
            None if pool
                .candidates
                .iter()
                .any(|candidate| candidate.hit.matched.postcode == Some(PartMatch::Unmatched)) =>
            {
                match self.form_focus(&first.plan)? {
                    Some(point) => {
                        focused = Search {
                            focus: Some(point),
                            ..*search
                        };
                        &focused
                    }
                    None => search,
                }
            }
            _ => search,
        };
        let judging = self.judging();
        let placer = judging.placer();
        let mut found = Pool::default();
        while let Some(form) = forms.pop_front() {
            let written = matches!(form, Form::Written(_));
            let abbreviation = matches!(
                &form,
                Form::Written(text) if text.kind == FormKind::Abbreviation
            );
            let before = found.candidates.len();
            let (number, read) = match form {
                Form::Written(form) => {
                    let cleaned = clean_query(&form.text);
                    let read = readings(&self.queries(), &cleaned, context, parses, request)?;
                    let count = read.text_count;
                    let mut read = read.into_readings();
                    read.truncate(count);
                    (form.number, read)
                }
                Form::Renamed(reading) => (None, vec![*reading]),
            };
            for reading in read {
                crate::stop::check()?;
                let index = held.len();
                if found.found_inside(held, index) {
                    break;
                }
                let spellings = self.queries().spellings(std::iter::once(&reading.plan))?;
                let plan = spelt(&self.queries(), &reading.plan, &spellings)?;
                if held.iter().any(|reading| reading.plan == plan) {
                    continue;
                }
                #[cfg(test)]
                FORM_READINGS.with(|forms| forms.set(forms.get() + 1));
                let reading = Reading {
                    text: plan.text(),
                    plan,
                    ..reading
                };
                stated.push(placer.resolve_after(
                    &reading,
                    &stated[0],
                    &held[0],
                    filters.countries,
                )?);
                held.push(reading);
                let mut waiting = Vec::new();
                let settled = self.structured_search().structured_stage(
                    &StructuredContext {
                        structured,
                        readings: held,
                        stated,
                        search,
                        request,
                        from: index,
                    },
                    &mut found,
                    &mut waiting,
                )?;
                if !settled {
                    self.gather(
                        held,
                        stated,
                        index..index + 1,
                        search,
                        request,
                        accept,
                        &mut found,
                    )?;
                    found.admit_waiting(held, waiting);
                }
                if written {
                    let renamed = self.renamed_streets(held, &found.candidates[before..])?;
                    forms.extend(renamed.into_iter().map(Box::new).map(Form::Renamed));
                }
                let confirms = |hit: &TextSearchHit| {
                    if abbreviation {
                        return reads_street(hit, numbered);
                    }
                    number.as_ref().map_or_else(
                        || number_reading::AddressVariant::reads_right(hit),
                        |number| number.confirms(hit),
                    )
                };
                let mut at = 0;
                found.candidates.retain(|candidate| {
                    at += 1;
                    at <= before || confirms(&candidate.hit)
                });
                if settled {
                    break;
                }
            }
            if let Some(number) = &number
                && number.reads_apart(
                    found.candidates[before..]
                        .iter()
                        .map(|candidate| &candidate.hit),
                )
            {
                found.candidates.truncate(before);
            }
            if found.found_inside(held, held.len()) {
                break;
            }
        }
        pool.candidates.append(&mut found.candidates);
        Ok(())
    }

    fn renamed_streets(&self, held: &[Reading], candidates: &[Candidate]) -> Result<Vec<Reading>> {
        let describes_street = |word: &str| self.describes_street(word);
        let mut renamed = Vec::<Reading>::new();
        for candidate in candidates {
            let hit = &candidate.hit;
            let reading = &held[candidate.reading];
            if reading.plan.house_number.is_none()
                || hit.record.layer != Layer::Street.as_str()
                || hit.placement.is_outside()
            {
                continue;
            }
            let asked = reading.plan.subject_texts().join(" ");
            if road::same_road(&asked, &hit.record.name)
                || !self
                    .pack
                    .records()
                    .names(hit.record_id)?
                    .iter()
                    .any(|name| road::same_road(&asked, name))
            {
                continue;
            }
            let plan = reading.plan.on_street(&hit.record.name, describes_street);
            if !renamed.iter().any(|held| held.plan == plan) {
                renamed.push(Reading {
                    plan,
                    ..reading.clone()
                });
            }
        }
        Ok(renamed)
    }

    fn form_focus(&self, plan: &QueryPlan) -> Result<Option<[f64; 2]>> {
        let Some(written) = plan
            .context
            .iter()
            .rev()
            .find(|part| part.is_postcode())
            .and_then(|part| search_key(&part.words.join(" ")))
        else {
            return Ok(None);
        };
        let mut points = Vec::new();
        for id in self
            .postcodes()
            .postcode_records(std::slice::from_ref(&written), POSTCODE_RECORDS_READ)?
        {
            let summary = self.pack.record_summary(id)?;
            if summary.layer == Layer::Postcode.as_str()
                && search_key(&summary.name).as_deref() == Some(written.as_str())
                && let Some(point) = summary.point
            {
                points.push([point.lon, point.lat]);
            }
        }
        Ok(match points.as_slice() {
            [point] => Some(*point),
            _ => None,
        })
    }

    fn abbreviated_streets(
        &self,
        query_text: &str,
        filters: &Filters<'_>,
        pool: &Pool,
        request: &Request,
    ) -> Result<Vec<String>> {
        let Some(point) = pool
            .candidates
            .iter()
            .filter(|candidate| candidate.reading == 0 && !candidate.hit.placement.is_outside())
            .find(|candidate| {
                let matched = &candidate.hit.matched;
                matched.housenumber != Some(PartMatch::Matched)
                    && matched.locality == Some(PartMatch::Matched)
                    && matched.street == Some(PartMatch::Partial)
            })
            .and_then(|candidate| candidate.hit.record.point)
        else {
            return Ok(Vec::new());
        };
        let Some(query) = search_key(query_text) else {
            return Ok(Vec::new());
        };
        let expanded = expand_address_abbreviations(&query);
        let words = expanded.split_whitespace().collect::<Vec<_>>();
        let Some((number, _)) = words
            .split_first()
            .filter(|(number, _)| is_numeric_token(number))
        else {
            return Ok(Vec::new());
        };
        let Some(kind) = words
            .iter()
            .enumerate()
            .skip(2)
            .find_map(|(index, word)| is_street_type(word).then_some(index))
        else {
            return Ok(Vec::new());
        };
        let end = kind
            + 1
            + usize::from(words.get(kind + 1).is_some_and(|word| {
                matches!(
                    *word,
                    "north"
                        | "south"
                        | "west"
                        | "east"
                        | "northwest"
                        | "northeast"
                        | "southwest"
                        | "southeast"
                )
            }));
        let Some(town) = words.get(end..).filter(|town| !town.is_empty()) else {
            return Ok(Vec::new());
        };
        let focus = [point.lon, point.lat];
        let complete = TextSearchOptions {
            layer: Some(Layer::Address.as_str().to_owned()),
            countries: filters.countries.to_vec(),
            focus: Some(focus),
            bbox: filters.bbox.or_else(|| Some(bias_bounds(focus))),
            ..TextSearchOptions::new(words[..end].join(" "), 3)
        };
        let town = town.join(" ");
        Ok(self
            .completion(request)
            .autocomplete_as(&complete, Completion::AddressPrefix)?
            .into_iter()
            .filter(|candidate| filters.admit(candidate))
            .filter_map(|candidate| {
                let street = candidate.record.address.street?;
                Some(format!("{number} {street}, {town}"))
            })
            .collect())
    }
}

fn matched_house(hit: &TextSearchHit) -> bool {
    !hit.fallback
        && !hit.placement.is_outside()
        && hit.matched.housenumber == Some(PartMatch::Matched)
        && hit.matched.street == Some(PartMatch::Matched)
        && ![hit.matched.locality, hit.matched.region].contains(&Some(PartMatch::Unmatched))
}

fn reads_street(hit: &TextSearchHit, numbered: bool) -> bool {
    if numbered {
        return matched_house(hit);
    }
    !hit.fallback
        && !hit.placement.is_outside()
        && hit.features.dropped_words == 0
        && hit.record.layer == Layer::Street.as_str()
        && hit.matched.street == Some(PartMatch::Matched)
}

fn forms_run(layer: Option<&str>, pool: &Pool, readings: &[Reading]) -> bool {
    layer.is_none_or(|layer| {
        [Layer::Address, Layer::Street]
            .map(Layer::as_str)
            .contains(&layer)
    }) && !pool.candidates.iter().any(|candidate| {
        matched_house(&candidate.hit) && candidate.hit.matched.unit != Some(PartMatch::Unmatched)
    }) && !pool.found(readings).any(|candidate| {
        matches!(
            candidate.hit.placement,
            Placement::Outside | Placement::Misstated
        )
    })
}

#[derive(Debug, Clone)]
pub(super) struct Reading {
    pub(super) text: String,
    pub(super) plan: QueryPlan,
    pub(super) score: f32,
    pub(super) pieces: Vec<Tagged>,
    pub(super) nesting: PlaceNesting,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::PlaceLayer;
    use crate::search::test_corpus::*;
    use crate::test_support::TempDir;
    use std::sync::LazyLock;

    static FORMS: LazyLock<TempDir> = LazyLock::new(|| {
        corpus("search-forms", |writer| {
            let [france, usa] = countries(
                writer,
                [
                    ("FR", "France", 9201, [5.5, 47.2]),
                    ("US", "United States", 9202, [-122.0, 37.4]),
                ],
            );
            let jouhe = boundary(
                writer,
                PlaceLayer::Locality,
                "Jouhe",
                9211,
                [5.48, 47.15],
                chain(&[(PlaceLayer::Country, france)]),
            );
            let view = boundary(
                writer,
                PlaceLayer::Locality,
                "Mountain View",
                9212,
                [-122.08, 37.42],
                chain(&[(PlaceLayer::Country, usa)]),
            );
            let gotham = boundary(
                writer,
                PlaceLayer::Locality,
                "Gotham",
                9213,
                [-122.3, 37.6],
                chain(&[(PlaceLayer::Country, usa)]),
            );
            writer
                .add(
                    &crate::search::test_corpus::street_at(
                        "osm:way:9231",
                        "Amphitheatre Parkway",
                        [-122.085, 37.423],
                    )
                    .into(),
                    chain(&[(PlaceLayer::Country, usa), (PlaceLayer::Locality, view)]),
                )
                .expect("street");
            for (id, number, street, town, name, at) in [
                (
                    "osm:node:9221",
                    "6quater",
                    "Rue du Mont",
                    jouhe,
                    "Jouhe",
                    [5.481, 47.151],
                ),
                (
                    "osm:node:9222",
                    "1600",
                    "Amphitheatre Parkway",
                    view,
                    "Mountain View",
                    [-122.084, 37.422],
                ),
                (
                    "osm:node:9223",
                    "350",
                    "5th Avenue",
                    gotham,
                    "Gotham",
                    [-122.301, 37.601],
                ),
            ] {
                let country = if name == "Jouhe" { france } else { usa };
                write_located(
                    writer,
                    address_record(id, number, street, Some(name), None),
                    at,
                    chain(&[(PlaceLayer::Country, country), (PlaceLayer::Locality, town)]),
                );
            }
        })
    });

    fn counted<T>(run: impl FnOnce() -> T) -> (T, usize, usize, usize) {
        PIPELINE_ENTRIES.with(|entries| entries.set(0));
        FORM_READINGS.with(|forms| forms.set(0));
        FORM_ANSWERS.with(|answers| answers.set(0));
        let value = run();
        (
            value,
            PIPELINE_ENTRIES.with(Cell::get),
            FORM_READINGS.with(Cell::get),
            FORM_ANSWERS.with(Cell::get),
        )
    }

    #[test]
    fn no_request_runs_the_pipeline_twice() {
        let placement = TextSearcher::open(&*placement::tests::PLACEMENT).expect("searcher");
        for (query, id) in [
            ("100 Main Street, Columbus, Indiana", "osm:node:19030"),
            ("10 Eden Road, Mount Eden, Auckland", "osm:node:19072"),
        ] {
            let (hits, entries, ..) = counted(|| {
                placement
                    .search(&TextSearchOptions::new(query, 5))
                    .expect("search")
            });
            assert_eq!((hits[0].record.id.as_str(), entries), (id, 1), "{query}");
        }
        let numbers = TextSearcher::open(&*NUMBERS).expect("searcher");
        let (found, entries, ..) =
            counted(|| geocode(&numbers, "Quay Street 1番12号", Some("Portside"), None));
        assert_eq!((found.as_deref(), entries), (Some("osm:node:101"), 1));
    }

    #[test]
    fn a_wrong_state_query_runs_no_form_reading() {
        let searcher = TextSearcher::open(&*placement::tests::PLACEMENT).expect("searcher");
        let (hits, entries, forms, _) = counted(|| {
            searcher
                .search(&TextSearchOptions::new(
                    "100 Main Street, Columbus, Indiana",
                    5,
                ))
                .expect("search")
        });
        assert_eq!(
            (hits[0].record.id.as_str(), hits[0].fallback, entries, forms),
            ("osm:node:19030", true, 1, 0)
        );
    }

    #[test]
    fn a_two_letter_code_after_a_town_is_the_region_in_every_way_it_is_written() {
        let searcher = TextSearcher::open(&*placement::tests::PLACEMENT).expect("searcher");
        let ask = |query: &str| {
            searcher
                .search(&TextSearchOptions::new(query, 5))
                .expect("search")
                .into_iter()
                .map(|hit| (hit.record.id, hit.fallback, hit.matched.region))
                .collect::<Vec<_>>()
        };
        let held = |id: &str| (id.to_string(), false, Some(PartMatch::Matched));
        for query in ["Columbus, IN", "Columbus IN", "columbus in"] {
            assert_eq!(ask(query)[0], held("osm:relation:19021"), "{query}");
        }
        for query in [
            "5 Washington Street, Columbus, IN",
            "5 Washington Street Columbus IN",
            "5 washington street columbus in",
            "5 Washington Street, Columbus, IN 47201",
        ] {
            assert_eq!(ask(query), [held("osm:node:19032")], "{query}");
        }
        for query in [
            "100 Main Street, Columbus, IN",
            "100 Main Street Columbus IN",
            "100 main street columbus in",
            "100 Main Street, Columbus, IN 47201",
        ] {
            let found = ask(query);
            assert!(
                found.iter().all(|(_, fallback, _)| *fallback)
                    && found.contains(&(
                        "osm:relation:19021".to_string(),
                        true,
                        Some(PartMatch::Matched)
                    )),
                "{query} {found:?}"
            );
        }
    }

    #[test]
    fn each_retry_kind_answers_through_a_form_reading_in_one_pass() {
        let forms = TextSearcher::open(&*FORMS).expect("searcher");
        let numbers = TextSearcher::open(&*NUMBERS).expect("searcher");
        let address = |query: &str| TextSearchOptions {
            layer: Some(Layer::Address.as_str().to_owned()),
            ..TextSearchOptions::new(query, 1)
        };
        for (searcher, query, id) in [
            (&forms, "6 quater Rue du Mont, Jouhe", "osm:node:9221"),
            (&numbers, "Portside, Quay Street 1番12号", "osm:node:101"),
        ] {
            let (hits, entries, read, answered) =
                counted(|| searcher.search(&address(query)).expect("search"));
            assert_eq!(hits[0].record.id, id, "{query}");
            assert_eq!(entries, 1, "{query}");
            assert!(read > 0 && answered > 0, "{query}");
        }
        let (found, entries, read, answered) =
            counted(|| geocode(&numbers, "Quay Street 1番12号", Some("Portside"), None));
        assert_eq!((found.as_deref(), entries), (Some("osm:node:101"), 1));
        assert!(read > 0 && answered > 0);
        assert_eq!(
            form_texts("350 Fifth Avenue, Gotham", None)
                .into_iter()
                .map(|form| (form.text, form.kind))
                .collect::<Vec<_>>(),
            [
                ("350 5 avenue gotham".to_owned(), FormKind::Ordinal),
                ("350 5 ave gotham".to_owned(), FormKind::Ordinal),
            ]
        );
    }

    #[test]
    fn a_house_is_found_by_every_name_of_its_street() {
        let (dir, streets) = &*NAMED_STREETS;
        let searcher = TextSearcher::open(dir).expect("searcher");
        let first = |query: &str| {
            let hits = searcher
                .search(&TextSearchOptions::new(query, 1))
                .expect("search");
            hits.into_iter().next().expect("an answer")
        };
        let mut found = 0;
        let mut missed = Vec::new();
        for street in streets {
            let Some(house) = &street.house else {
                continue;
            };
            for (_, name) in street.names.iter().filter(|(_, name)| *name != street.name) {
                let query = format!("{} {name}, {}", street.number, street.town);
                let hit = first(&query);
                if hit.record.id == *house {
                    found += 1;
                } else if hit.matched.street != Some(PartMatch::Unmatched) {
                    missed.push((query, &street.name, hit.record.id));
                }
            }
        }
        assert_eq!(missed, []);
        assert!(found > 5, "{found}");
    }

    #[test]
    fn form_readings_answer_inside_the_request_scope() {
        let searcher = TextSearcher::open(&*FORMS).expect("searcher");
        let query = "6 quater Rue du Mont, Jouhe";
        let away = BoundingBox {
            min_lon: -123.0,
            min_lat: 37.0,
            max_lon: -122.0,
            max_lat: 38.0,
        };
        for options in [
            TextSearchOptions {
                countries: vec!["US".to_owned()],
                ..TextSearchOptions::new(query, 5)
            },
            TextSearchOptions {
                bbox: Some(away),
                ..TextSearchOptions::new(query, 5)
            },
            TextSearchOptions {
                layer: Some(Layer::Street.as_str().to_owned()),
                ..TextSearchOptions::new(query, 5)
            },
        ] {
            let (hits, entries, ..) = counted(|| searcher.search(&options).expect("search"));
            assert!(
                hits.iter().all(|hit| hit.record.id != "osm:node:9221"),
                "{:?} {:?} {:?}",
                options.countries,
                options.bbox,
                options.layer
            );
            assert_eq!(entries, 1);
        }
        let (_, _, read, _) = counted(|| {
            searcher
                .search(&TextSearchOptions {
                    layer: Some(Layer::Street.as_str().to_owned()),
                    ..TextSearchOptions::new(query, 5)
                })
                .expect("search")
        });
        assert_eq!(read, 0, "a street layer reads no address form");
    }

    fn tagged_plan(text: &str) -> Option<QueryPlan> {
        QueryPlan::from_tagged(&tagged(text), &[], &[], &[], |_| false)
    }

    #[test]
    fn a_numbered_street_field_keeps_the_next_field_as_the_town() {
        for road in ["birch", "maple lane", "orchard pl"] {
            for first in ["house_number", "unit"] {
                let field = |label: &str| {
                    road.split_whitespace()
                        .map(|word| format!("{word}/{label}"))
                        .collect::<Vec<_>>()
                        .join(" ")
                };
                let town = "oakville/locality on/region";
                let unit = tagged(&format!("53/{first} {} {town}", field("unit")));
                let street = tagged(&format!("53/house_number {} {town}", field("street")));
                let mut breaks = vec![false; unit.len()];
                breaks[1 + road.split_whitespace().count()] = true;
                let pieces = [unit, street];
                let mut kept = [true, true];
                prefer_separate_units(&pieces, &breaks, &mut kept);
                assert_eq!(kept, [false, true], "{first} {road}");
                let mut alone = [true, false];
                prefer_separate_units(&pieces, &breaks, &mut alone);
                assert_eq!(alone, [true, false]);
                let mut joined = [true, true];
                prefer_separate_units(&pieces, &[], &mut joined);
                assert_eq!(joined, [true, true]);
            }
        }
        for unit in ["apt", "suite", "b", "3a"] {
            let readings = [
                tagged(&format!("5/house_number {unit}/unit newton/locality")),
                tagged(&format!("5/house_number {unit}/street newton/locality")),
            ];
            let mut kept = [true, true];
            prefer_separate_units(&readings, &[false, false, true], &mut kept);
            assert_eq!(kept, [true, true], "{unit}");
        }
    }

    #[test]
    fn a_surviving_town_and_region_reading_is_available_to_text_search() {
        let town = tagged("5/house_number elm/street exeter/locality ri/region");
        let alternatives = [
            tagged("5/house_number elm/street exeter/unit ri/unit"),
            tagged("5/postcode elm/street exeter/unit ri/unit"),
            tagged("5/unit elm/street exeter/unit ri/unit"),
        ];
        let breaks = [false, false, true, true];
        for rejected in 0..=alternatives.len() {
            let mut pieces = alternatives[..rejected].to_vec();
            pieces.push(town.clone());
            let mut kept = vec![true; pieces.len()];
            prefer_separate_units(&pieces, &breaks, &mut kept);
            let from_text = (0..pieces.len())
                .map(|index| index < lattice::N_BEST)
                .collect();
            let retained = filter_by(from_text, |at| kept[at]);
            assert_eq!(text_reading_count(&retained), 1, "{rejected} discarded");
        }
        assert_eq!(text_reading_count(&[]), 0);
        assert_eq!(text_reading_count(&[true, true, false]), 2);
    }

    #[test]
    fn a_completed_unit_does_not_swallow_another_named_field() {
        for first in ["unit/unit b/unit", "apt/unit 34/unit", "greenwood/unit"] {
            for second in ["boston", "manitoba", "ny"] {
                let reading = format!("main/street {first} {second}/unit");
                let words = tagged(&reading);
                let mut breaks = vec![false; words.len()];
                let valid = tagged(&format!("main/street {first} {second}/region"));
                let pieces = [words, valid];
                let mut kept = [true, true];
                prefer_separate_units(&pieces, &breaks, &mut kept);
                assert_eq!(kept, [true, true]);
                breaks[pieces[0].len() - 1] = true;
                prefer_separate_units(&pieces, &breaks, &mut kept);
                assert_eq!(kept, [false, true], "{reading}");
                let mut only = [true, false];
                prefer_separate_units(&pieces, &breaks, &mut only);
                assert_eq!(only, [true, false]);
            }
        }
    }

    #[test]
    fn a_query_is_read_once_unglued_and_without_replacement_characters() {
        assert_eq!(
            clean_query("191 Beaufort Street 191 Beaufort Street ACT 6000 AU"),
            "191 Beaufort Street ACT 6000 AU"
        );
        assert_eq!(
            clean_query("Site de Choranche2865 route des Grottes"),
            "Site de Choranche 2865 route des Grottes"
        );
        assert_eq!(clean_query("EmbarcadèreRue Haute"), "Embarcadère Rue Haute");
        assert_eq!(clean_query("rue de Beaus\u{fffd}jour"), "rue de Beausjour");
        assert_eq!(
            clean_query("116bis T5H 0W2 18th DeKalb"),
            "116bis T5H 0W2 18th DeKalb"
        );
        assert_eq!(
            clean_query("Zaragoza Zaragoza 50017"),
            "Zaragoza Zaragoza 50017"
        );
    }

    #[test]
    fn a_name_of_hangul_or_an_unspaced_script_keeps_its_numbers() {
        assert_eq!(
            clean_query("수성구 달구벌대로530길 145-2"),
            "수성구 달구벌대로530길 145-2"
        );
        assert_eq!(clean_query("東橄榄路4081号"), "東橄榄路4081号");
    }

    #[test]
    fn a_number_the_parser_labels_is_kept_with_its_designator_or_suffix() {
        let number = |text: &str| {
            let plan = tagged_plan(text).expect("plan");
            let plan = plan.with_base_house_number().unwrap_or(plan);
            (
                plan.house_number.map(|number| number.text),
                plan.number_kept,
            )
        };
        assert_eq!(
            number("116bis/house_number gracia/street barcelona/locality"),
            (Some("116".to_string()), true)
        );
        assert_eq!(
            number("no/house_number 2/house_number jalan/street stesen/street"),
            (Some("2".to_string()), true)
        );
        assert_eq!(
            number("lau/house_number 4/house_number 34a/house_number pham/street"),
            (Some("4".to_string()), true)
        );
        assert_eq!(
            number("12/house_number main/street street/street"),
            (Some("12".to_string()), false)
        );
        assert_eq!(number("near/house_number megha/street"), (None, false));
    }

    #[test]
    fn a_unit_is_read_from_a_letter_or_a_word_glued_to_the_number() {
        let unit = |text: &str| tagged_plan(text).expect("plan").unit;
        assert_eq!(
            unit("g/unit 9/house_number gore/street street/street").as_deref(),
            Some("g")
        );
        assert_eq!(
            unit("flat/unit b/unit 9/house_number gore/street street/street").as_deref(),
            Some("b")
        );
        assert_eq!(
            unit("g11/other 40/house_number rosedale/street road/street").as_deref(),
            Some("g11")
        );
        assert_eq!(
            unit("unit/unit 9/house_number gore/street street/street"),
            None
        );
        assert_eq!(
            unit("acme/other 40/house_number rosedale/street road/street"),
            None
        );
    }

    #[test]
    fn plans_numbers_units_streets_and_places_from_labelled_tokens() {
        let plan = |text: &str| tagged_plan(text).expect("plan");
        let words = |words: &[&str]| words.iter().map(ToString::to_string).collect::<Vec<_>>();
        let part = |label: Label, words: &[&str]| ContextPart {
            label,
            words: words.iter().map(ToString::to_string).collect(),
            corrected: None,
            respelt: false,
            split: false,
        };

        let floor =
            plan("79/house_number wellington/street st/street w/street fl36/unit toronto/locality");
        assert_eq!(floor.house_number.as_ref().expect("number").text, "79");
        assert_eq!(
            floor.subject_texts(),
            words(&["wellington", "street", "west"])
        );
        assert_eq!(floor.unit.as_deref(), Some("fl36"));
        assert!(floor.optional.is_empty());
        assert_eq!(floor.context, [part(Label::Locality, &["toronto"])]);

        let unit = plan(
            "unit/unit 602/unit 670/house_number king/street st/street w/street \
             toronto/locality on/region m5v/postcode 1m9/postcode",
        );
        assert_eq!(unit.unit.as_deref(), Some("602"));
        assert!(unit.optional.is_empty());
        let unplaced = plan("unit/other 2/other 1/house_number balfour/street street/street");
        assert_eq!(unplaced.unit.as_deref(), Some("2"));
        assert!(unplaced.unplaced.is_empty());
        assert_eq!(unplaced.subject_texts(), words(&["balfour", "street"]));
        assert_eq!(
            unit.context,
            [
                part(Label::Locality, &["toronto"]),
                part(Label::Region, &["on"]),
                part(Label::Postcode, &["m5v", "1m9"]),
            ]
        );
        assert_eq!(unit.postcode().forms, ["m5v1m9"]);
        assert_eq!(
            unit.text(),
            "670 king street west unit 602, toronto, on, m5v 1m9"
        );
        assert_eq!(
            plan("306/unit 1333/house_number sheppard/street ave/street e/street")
                .house_number
                .expect("number")
                .text,
            "1333"
        );

        assert_eq!(
            plan("1000/house_number highway/street 7/street").subject_texts(),
            words(&["highway", "7"])
        );
        assert_eq!(
            plan("st/street clair/street ave/street w/street").subject_texts(),
            words(&["st", "clair", "avenue", "west"])
        );
        assert_eq!(
            plan("15/house_number the/street donway/street e/street").subject_texts(),
            words(&["the", "donway", "east"])
        );
        let german = plan("maximilianstr/street 5/house_number münchen/locality");
        assert_eq!(german.house_number.as_ref().expect("number").text, "5");
        assert_eq!(german.subject_texts(), words(&["maximilianstr"]));

        for (text, number, base) in [
            (
                "993/house_number 5/house_number bloor/street st/street",
                "993 5",
                993,
            ),
            (
                "1384/house_number 1/house_number 2/house_number queen/street",
                "1384 1 2",
                1384,
            ),
            ("407a/house_number yonge/street st/street", "407a", 407),
        ] {
            let plan = plan(text);
            let house = plan.house_number.as_ref().expect("number");
            assert_eq!((house.text.as_str(), house.base), (number, base), "{text}");
            let fallback = plan.with_base_house_number().expect("fallback");
            assert_eq!(
                fallback.house_number.expect("number").text,
                base.to_string()
            );
        }
        assert_eq!(
            plan("10/house_number king/street st/street").with_base_house_number(),
            None
        );
        for (text, number, rest) in [
            (
                "221/house_number b/house_number baker/street street/street",
                "221 b",
                &["b"][..],
            ),
            (
                "81/house_number к1/house_number вавилова/street",
                "81 к1",
                &["к1"][..],
            ),
            ("81к1/house_number вавилова/street", "81к1", &["81к1"][..]),
        ] {
            let compound = plan(text);
            let house = compound.house_number.as_ref().expect("number");
            assert_eq!(house.text, number, "{text}");
            assert!(compound.optional.is_empty(), "{text}");
            let short = compound.with_base_house_number().expect("short");
            assert_eq!(short.house_number.expect("number").base, house.base);
            assert_eq!(short.optional, words(rest), "{text}");
        }
        let slashed = plan("12/house_number 10/house_number king/street st/street");
        assert_eq!(slashed.house_number.expect("number").text, "12 10");

        let places = QueryPlan::from_tagged(
            &tagged("seaforth/locality huron/locality east/locality"),
            &[],
            &[],
            &[part(Label::Region, &["ontario"])],
            |_| false,
        )
        .expect("plan");
        assert_eq!(
            places.subject_texts(),
            words(&["seaforth", "huron", "east"])
        );
        assert_eq!(places.context, [part(Label::Region, &["ontario"])]);
        let number = plan("670/house_number");
        assert_eq!(
            (number.house_number.clone(), number.subject_texts()),
            (None, words(&["670"]))
        );
        assert!(QueryPlan::from_tagged(&[], &[], &[], &[], |_| false).is_none());
    }

    #[test]
    fn only_text_readings_can_suppress_a_trimmed_street() {
        let searcher = TextSearcher::open(&*NUMBERS).expect("searcher");
        let text = "1040/house_number w/street harrison/street street/street mail/street code/street 147/street";
        let original = Reading {
            plan: reading_plan(&searcher, text),
            pieces: tagged(text),
            text: text.to_owned(),
            score: 1.0,
            nesting: PlaceNesting::Nested,
        };
        let short = trim_plan(&searcher.tagger, &original.plan).expect("street");
        for copies in 1..=3 {
            let lookup = Reading {
                plan: short.clone(),
                score: 0.0,
                ..original.clone()
            };
            for text_count in [copies, copies + 1] {
                let mut readings = vec![original.clone(); copies];
                readings.push(lookup.clone());
                append_trimmed(&searcher.tagger, &mut readings, text_count);
                assert_eq!(
                    readings.len(),
                    copies + 1 + usize::from(text_count == copies)
                );
                let last = readings.last().expect("trimmed or looked up");
                assert_eq!(last.plan, short);
                assert_eq!(
                    last.score,
                    if text_count == copies {
                        original.score
                    } else {
                        lookup.score
                    }
                );
                assert_eq!(last.nesting, original.nesting);
            }
        }
    }

    #[test]
    fn noise_around_an_address_leaves_the_address() {
        let searcher = TextSearcher::open(&*NUMBERS).expect("searcher");

        assert_eq!(
            answer(
                &searcher,
                "8600/house_number n/street main/street street/street suite/locality a/locality dayton/locality",
            )[0],
            "osm:node:1711"
        );
        assert_eq!(
            answer(
                &searcher,
                "7451/house_number warner/street ave/street ste/street g/street"
            )[0],
            "osm:node:1714"
        );
        assert_eq!(
            answer(&searcher, "5/house_number unit/street road/street")[0],
            "osm:node:1715"
        );

        let zip = answer_plan(
            &searcher,
            &reading_plan(
                &searcher,
                "8600/house_number n/street main/street street/street 45415/postcode 3457/postcode",
            ),
        );
        assert_eq!(zip[0].record.id, "osm:node:1711");
        assert_eq!(zip[0].features.postcode, Agreement::Agrees);

        let mail = reading_plan(
            &searcher,
            "1040/house_number w/street harrison/street street/street mail/street code/street 147/street",
        );
        assert!(answer_plan(&searcher, &mail).is_empty());
        let trimmed = trim_plan(&searcher.tagger, &mail).expect("trimmed");
        assert_eq!(
            answer_plan(&searcher, &trimmed)[0].record.id,
            "osm:node:1710"
        );
        assert!(
            trim_plan(&searcher.tagger, &trimmed).is_none(),
            "the whole street is one"
        );

        assert_eq!(
            answer(&searcher, "eibacher/street hauptstr/street 73/house_number"),
            ["osm:node:1712"]
        );

        let mangled = reading_plan(
            &searcher,
            "131/house_number impasse/street de/street la/street nor\u{fffd}a/street",
        );
        assert!(answer_plan(&searcher, &mangled).is_empty());
        let spellings = searcher
            .queries()
            .spellings(std::iter::once(&mangled))
            .expect("spellings");
        let spelt = spelt(&searcher.queries(), &mangled, &spellings).expect("spelt");
        let search = Search {
            query_words: &QueryWords::new("131 impasse de la nor\u{fffd}a"),
            filters: Filters::default(),
            focus: None,
            limit: 5,
        };
        let stated = searcher
            .judging()
            .placer()
            .resolve(&spelt, &[])
            .expect("stated places");
        let Judged { hits, .. } = searcher
            .search_plan(
                &spelt,
                &stated,
                Attempt::Scoped,
                &search,
                &Request::new(Budget::DEFAULT),
                &mut |_| Ok(true),
            )
            .expect("search");
        assert_eq!(hits[0].record.id, "osm:node:1713");
        assert_eq!(typo_distance("\u{fffd}tretat", "etretat"), Some(1));
    }

    #[test]
    fn a_country_code_read_as_a_town_is_the_country() {
        let france = CountryCode::parse("FR");
        let read = tagged(
            "12/house_number rue/street paix/street lyon/locality 69002/postcode fr/locality",
        );
        let written = Some(("FR".to_string(), 5..6));
        let last = |pieces: Vec<Tagged>| pieces[5].label;
        assert_eq!(
            last(country_not_town(read.clone(), written.clone(), france)),
            Label::Country
        );
        assert_eq!(
            last(country_not_town(
                read.clone(),
                written.clone(),
                CountryCode::parse("CH")
            )),
            Label::Locality
        );
        let region =
            tagged("12/house_number rue/street paix/street lyon/locality 69002/postcode fr/region");
        assert_eq!(
            last(country_not_town(region, written, france)),
            Label::Region
        );
        assert_eq!(last(country_not_town(read, None, france)), Label::Locality);
    }
}
