use super::*;

#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct QueryPlan {
    pub(super) explicit_postcode: bool,
    pub(super) house_number: Option<HouseNumber>,
    pub(super) unit: Option<String>,
    pub(super) unit_words: Vec<String>,
    pub(super) subject: Vec<SubjectWord>,
    pub(super) unplaced: Vec<Word>,
    pub(super) optional: Vec<String>,
    pub(super) context: Vec<ContextPart>,
    pub(super) spellings: Arc<Spellings>,
    pub(super) number_kept: bool,
    pub(super) subject_part: SubjectPart,
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct SubjectPart(pub(super) Option<Label>, pub(super) Split);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Split(pub(super) bool);

impl PartialEq for SubjectPart {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Word {
    pub(super) text: String,
    pub(super) corrected: Option<String>,
}

impl Word {
    fn paired(written: Vec<String>, corrected: Option<Vec<String>>) -> Vec<Self> {
        let corrected = corrected.filter(|corrected| corrected.len() == written.len());
        written
            .into_iter()
            .enumerate()
            .map(|(index, text)| Self {
                corrected: corrected
                    .as_ref()
                    .map(|corrected| corrected[index].clone())
                    .filter(|corrected| *corrected != text),
                text,
            })
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct SubjectWord {
    pub(super) text: String,
    pub(super) corrected: Option<String>,
    pub(super) required: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct ContextPart {
    pub(super) label: Label,
    pub(super) words: Vec<String>,
    pub(super) corrected: Option<Vec<String>>,
    pub(super) respelt: bool,
    pub(super) split: bool,
}

impl ContextPart {
    pub(super) fn of(label: Label, value: Option<&str>) -> Option<Self> {
        let words = Tokens::new(value?).words;
        (!words.is_empty()).then_some(Self {
            label,
            words,
            corrected: None,
            respelt: false,
            split: false,
        })
    }

    pub(super) fn is_postcode(&self) -> bool {
        self.label == Label::Postcode
    }
}

pub(super) fn unit_in(words: &[String], from: usize) -> Option<usize> {
    let flat = |word: &String| {
        word.chars().any(|character| character.is_ascii_digit()) || word.chars().count() == 1
    };
    (from..words.len().saturating_sub(1))
        .find(|&at| designates_unit(&words[at]) && flat(&words[at + 1]))
}

fn street_subject(
    mut street: Vec<Word>,
    numbered: bool,
    describes_street: impl Fn(&str) -> bool,
) -> Vec<SubjectWord> {
    if numbered && let Some(last) = street.last_mut() {
        let mut text = [std::mem::take(&mut last.text)];
        expand_final_direction(&mut text);
        [last.text] = text;
    }
    let named = street.iter().any(|word| !describes_street(&word.text));
    street
        .into_iter()
        .map(|word| SubjectWord {
            required: !named || !describes_street(&word.text),
            text: word.text,
            corrected: word.corrected,
        })
        .collect()
}

type RunPart = (Vec<String>, Option<Vec<String>>);

fn split_run(
    words: &[String],
    corrected: Option<&[String]>,
    at: usize,
) -> (RunPart, Vec<String>, RunPart) {
    let part = |range: std::ops::Range<usize>| -> RunPart {
        (
            words[range.clone()].to_vec(),
            corrected.and_then(|corrected| corrected.get(range).map(<[String]>::to_vec)),
        )
    };
    (
        part(0..at),
        words[at..at + 2].to_vec(),
        part(at + 2..words.len()),
    )
}

fn named_unit(words: &[String]) -> Option<String> {
    words
        .iter()
        .rev()
        .find(|word| word.chars().any(|character| character.is_ascii_digit()))
        .or_else(|| match words {
            [only] => (!designates_unit(only)).then_some(only),
            [.., last] => Some(last),
            [] => None,
        })
        .cloned()
}

impl QueryPlan {
    pub(super) fn from_tagged(
        tokens: &[Tagged],
        corrections: &[Option<String>],
        breaks: &[bool],
        context: &[ContextPart],
        describes_street: impl Fn(&str) -> bool,
    ) -> Option<Self> {
        let mut plan = Self::default();
        let mut street = Vec::new();
        let expanded_run = |words: &[String], corrected: &Option<Vec<String>>| {
            Word::paired(
                expand_street_words(words),
                corrected.as_deref().map(expand_street_words),
            )
        };
        let mut runs = Vec::<(Label, Vec<String>, Option<Vec<String>>)>::new();
        let mut split = HashSet::new();
        for (index, tagged) in tokens.iter().enumerate() {
            let correction = corrections.get(index).cloned().flatten();
            let at = runs.len().saturating_sub(1);
            match runs.last_mut() {
                Some((label, ..))
                    if *label == Label::Region
                        && tagged.label == Label::Region
                        && breaks.get(index).copied().unwrap_or(false) =>
                {
                    *label = Label::Locality;
                    runs.push((
                        tagged.label,
                        vec![tagged.token.clone()],
                        correction.map(|word| vec![word]),
                    ));
                }
                Some((label, words, corrected))
                    if *label == tagged.label
                        || (*label == Label::Street
                            && matches!(tagged.label, Label::Locality | Label::Country)
                            && index + 1 == tokens.len()
                            && !breaks.get(index).copied().unwrap_or(false)
                            && direction_word(&tagged.token).is_some()
                            && expand_street_words(words)
                                .last()
                                .is_some_and(|word| is_street_type(word))) =>
                {
                    if breaks.get(index).copied().unwrap_or(false) {
                        split.insert(at);
                    }
                    if let Some(correction) = correction {
                        corrected
                            .get_or_insert_with(|| words.clone())
                            .push(correction);
                    } else if let Some(corrected) = corrected {
                        corrected.push(tagged.token.clone());
                    }
                    words.push(tagged.token.clone());
                }
                _ => runs.push((
                    tagged.label,
                    vec![tagged.token.clone()],
                    correction.map(|correction| vec![correction]),
                )),
            }
        }
        let unplaced_unit = runs
            .iter()
            .position(|(label, ..)| *label == Label::HouseNumber)
            .and_then(|at| at.checked_sub(1))
            .and_then(|before| match &runs[before] {
                (Label::Other, words, _) => words.last().cloned(),
                _ => None,
            })
            .filter(|word| word.chars().any(|character| character.is_ascii_digit()));
        for (run, (label, words, corrected)) in runs.into_iter().enumerate() {
            let split = split.contains(&run);
            let context_part = |words, corrected| ContextPart {
                label,
                words,
                corrected,
                respelt: false,
                split,
            };
            match label {
                Label::HouseNumber if plan.house_number.is_none() => {
                    if let Some(number) = HouseNumber::parse(&words.join("_"))
                        .or_else(|| HouseNumber::compound(&words))
                    {
                        plan.house_number = Some(number);
                    } else if let Some((at, number)) = labelled_number(&words) {
                        plan.house_number = Some(number);
                        plan.number_kept = true;
                        plan.optional.extend(
                            words
                                .into_iter()
                                .enumerate()
                                .filter(|(index, word)| *index != at || !is_numeric_token(word))
                                .map(|(_, word)| word),
                        );
                    } else {
                        street.extend(Word::paired(words, None));
                    }
                }
                Label::Unit => match named_unit(&words) {
                    Some(unit) => {
                        plan.unit = Some(unit);
                        plan.unit_words.extend(words);
                    }
                    None => plan.optional.extend(words),
                },
                Label::HouseNumber => plan.optional.extend(words),
                Label::Street => match unit_in(&words, 1).filter(|_| plan.unit.is_none()) {
                    Some(at) => {
                        let (before, unit, after) = split_run(&words, corrected.as_deref(), at);
                        street.extend(expanded_run(&before.0, &before.1));
                        plan.unit = named_unit(&unit);
                        plan.unit_words.extend(unit);
                        street.extend(expanded_run(&after.0, &after.1));
                    }
                    None => street.extend(expanded_run(&words, &corrected)),
                },
                Label::Other
                    if words.len() >= 2
                        && plan.unit.is_none()
                        && designates_unit(&words[0])
                        && let Some(unit) = named_unit(&words[..2]) =>
                {
                    plan.unit = Some(unit);
                    plan.unit_words.extend(words[..2].iter().cloned());
                    let rest = corrected
                        .as_ref()
                        .map(|corrected| corrected.get(2..).unwrap_or_default().to_vec());
                    plan.unplaced.extend(expanded_run(&words[2..], &rest));
                }
                Label::Other => plan.unplaced.extend(expanded_run(&words, &corrected)),
                Label::Locality | Label::Region | Label::Country
                    if plan.unit.is_none()
                        && let Some(at) = unit_in(&words, 0) =>
                {
                    let (before, unit, after) = split_run(&words, corrected.as_deref(), at);
                    plan.unit = named_unit(&unit);
                    plan.unit_words.extend(unit);
                    for (words, corrected) in [before, after] {
                        if !words.is_empty() {
                            plan.context.push(context_part(words, corrected));
                        }
                    }
                }
                Label::Locality | Label::Region | Label::Postcode | Label::Country => {
                    plan.context.push(context_part(words, corrected));
                }
            }
        }
        plan.context.extend(context.iter().cloned());
        plan.explicit_postcode = context.iter().any(ContextPart::is_postcode);
        if plan.unit.is_none() && plan.house_number.is_some() {
            plan.unit = unplaced_unit;
        }
        if tokens.iter().any(|tagged| tagged.label == Label::Street) && !street.is_empty() {
            plan.subject_part = SubjectPart(Some(Label::Street), Split::default());
        }
        plan.subject = street_subject(street, plan.house_number.is_some(), describes_street);
        if plan.subject.is_empty() && plan.unplaced.is_empty() {
            let words = if !plan.context.is_empty() {
                let part = plan.context.remove(0);
                plan.subject_part = SubjectPart(Some(part.label), Split(part.split));
                Word::paired(part.words, part.corrected)
            } else if let Some(number) = plan.house_number.take() {
                let words = number.text.split_whitespace().map(str::to_string);
                Word::paired(words.collect(), None)
            } else {
                Word::paired(std::mem::take(&mut plan.optional), None)
            };
            plan.subject = words
                .into_iter()
                .map(|word| SubjectWord {
                    text: word.text,
                    corrected: word.corrected,
                    required: true,
                })
                .collect();
        }
        if plan.subject.is_empty() && plan.unplaced.is_empty() {
            return None;
        }
        Some(plan)
    }

    pub(super) fn on_street(&self, name: &str, describes_street: impl Fn(&str) -> bool) -> Self {
        let words = expand_street_words(&Tokens::new(name).words);
        Self {
            subject: street_subject(
                Word::paired(words, None),
                self.house_number.is_some(),
                describes_street,
            ),
            ..self.clone()
        }
    }

    pub(super) fn stated_parts(&self) -> impl Iterator<Item = Label> + '_ {
        self.house_number
            .iter()
            .map(|_| Label::HouseNumber)
            .chain(self.unit.iter().map(|_| Label::Unit))
            .chain(self.subject_part.0)
            .chain(self.context.iter().map(|part| part.label))
    }

    pub(super) fn full_forms(&self, word: &str) -> Vec<String> {
        if STREET_TYPE_ABBREVIATIONS
            .iter()
            .any(|(abbreviation, _)| *abbreviation == word)
        {
            return Vec::new();
        }
        lattice::other_forms(word)
            .into_iter()
            .filter(|form| !self.sought_words().any(|sought| sought == form))
            .collect()
    }

    pub(super) fn locality_words(&self) -> impl Iterator<Item = &String> {
        self.context
            .iter()
            .filter(|part| part.label == Label::Locality)
            .flat_map(|part| &part.words)
    }

    pub(super) fn subject_texts(&self) -> Vec<String> {
        self.subject.iter().map(|word| word.text.clone()).collect()
    }

    pub(super) fn sought_words(&self) -> impl Iterator<Item = &String> {
        self.subject
            .iter()
            .map(|word| &word.text)
            .chain(self.unplaced.iter().map(|word| &word.text))
    }

    pub(super) fn area_terms(&self) -> Vec<String> {
        let words = self.sought_words().cloned();
        let parts = self.context.iter().flat_map(|part| {
            part.words
                .iter()
                .cloned()
                .chain((part.words.len() > 1).then(|| part.words.join(" ")))
        });
        unique_strings(words.chain(parts).collect())
    }

    pub(super) fn text(&self) -> String {
        let subject = self
            .house_number
            .iter()
            .map(|number| number.text.as_str())
            .chain(self.subject.iter().map(|word| word.text.as_str()))
            .chain(self.unplaced.iter().map(|word| word.text.as_str()))
            .chain(self.optional.iter().map(String::as_str))
            .chain(self.unit_words.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" ");
        std::iter::once(subject)
            .chain(self.context.iter().map(|part| part.words.join(" ")))
            .collect::<Vec<_>>()
            .join(", ")
    }

    pub(super) fn with_base_house_number(&self) -> Option<Self> {
        let number = self
            .house_number
            .as_ref()
            .filter(|number| number.marker.is_none())?;
        if let Some(short) = &number.short {
            let mut plan = Self {
                house_number: Some(HouseNumber::new(short.text.clone(), number.base, None)),
                number_kept: short.kept,
                ..self.clone()
            };
            plan.optional.extend(short.rest.iter().cloned());
            return Some(plan);
        }
        if number.plain().is_some() {
            return None;
        }
        Some(Self {
            house_number: Some(HouseNumber::new(number.base.to_string(), number.base, None)),
            ..self.clone()
        })
    }

    pub(super) fn postcode_may_be_house_number(&self) -> bool {
        self.house_number.is_none()
            && self.context.iter().any(|part| {
                part.is_postcode()
                    && matches!(part.words.as_slice(), [word] if HouseNumber::parse(word).is_some())
            })
    }

    pub(super) fn postcode(&self) -> QueryPostcode {
        let Some(part) = self.context.iter().rev().find(|part| part.is_postcode()) else {
            return QueryPostcode::default();
        };
        QueryPostcode {
            explicit: self.explicit_postcode,
            ..QueryPostcode::of(&part.words)
        }
    }

    pub(super) fn area_plans(
        &self,
        names: impl Fn(&ContextPart) -> Option<StatedNames>,
    ) -> Vec<(Self, &'static [Layer])> {
        let rank = |label: Label| match label {
            Label::Postcode => 0,
            Label::Locality => 1,
            Label::Region => 2,
            _ => 3,
        };
        let mut plans = Vec::new();
        let mut add = |words: Vec<String>, label: Label, split: bool| {
            let context = self
                .context
                .iter()
                .filter(|part| {
                    rank(part.label) > rank(label)
                        || (part.is_postcode() && label != Label::Postcode)
                })
                .cloned()
                .collect();
            let subject = words
                .into_iter()
                .map(|text| SubjectWord {
                    text,
                    corrected: None,
                    required: true,
                })
                .collect();
            plans.push((
                Self {
                    subject,
                    context,
                    subject_part: SubjectPart(Some(label), Split(split)),
                    ..Self::default()
                },
                area_layers(label),
            ));
        };
        for part in self.context.iter().rev().filter(|part| part.is_postcode()) {
            add(part.words.clone(), Label::Postcode, part.split);
            if part.words.len() > 1 {
                add(vec![part.words[0].clone()], Label::Postcode, false);
            }
        }
        for part in self
            .context
            .iter()
            .filter(|part| part.label == Label::Locality)
        {
            let named = names(part).map_or_else(|| vec![part.words.clone()], |names| names.names);
            for name in named {
                add(name, Label::Locality, part.split);
            }
        }
        for label in [Label::Region, Label::Country] {
            for part in self.context.iter().filter(|part| part.label == label) {
                add(part.words.clone(), label, part.split);
            }
        }
        plans
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct HouseNumber {
    pub(super) text: String,
    pub(super) base: u32,
    pub(super) short: Option<ShortNumber>,
    pub(super) forms: NumberForms,
    pub(super) marker: Option<NumberMarker>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub(super) struct NumberForms {
    pub(super) stated: Vec<String>,
    pub(super) abbreviated: Vec<String>,
}

impl NumberForms {
    pub(super) fn of(text: &str) -> Self {
        Self {
            stated: vec![text.to_string()],
            abbreviated: Vec::new(),
        }
    }

    pub(super) fn terms(&self) -> impl Iterator<Item = &String> {
        self.stated.iter().chain(&self.abbreviated)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum NumberFit {
    Stated,
    Abbreviated,
}

pub(super) fn number_runs(key: &str) -> Vec<&str> {
    let mut runs = Vec::new();
    for word in key.split_whitespace() {
        let mut start = 0;
        let mut digits = None;
        for (at, character) in word.char_indices() {
            let digit = character.is_ascii_digit();
            if digits.is_some_and(|before| before != digit) {
                runs.push(&word[start..at]);
                start = at;
            }
            digits = Some(digit);
        }
        runs.push(&word[start..]);
    }
    runs
}

pub(super) fn number_fit(sought: &[&str], stated: &[&str]) -> Option<NumberFit> {
    if sought.len() != stated.len() {
        return None;
    }
    let mut fit = NumberFit::Stated;
    for (sought, stated) in sought.iter().zip(stated) {
        if sought == stated {
            continue;
        }
        let digits = |run: &str| run.starts_with(|character: char| character.is_ascii_digit());
        if digits(sought)
            || digits(stated)
            || !(abbreviates(sought, stated) || abbreviates(stated, sought))
        {
            return None;
        }
        fit = NumberFit::Abbreviated;
    }
    Some(fit)
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct ShortNumber {
    pub(super) text: String,
    pub(super) rest: Vec<String>,
    pub(super) kept: bool,
}

impl HouseNumber {
    fn new(text: String, base: u32, short: Option<ShortNumber>) -> Self {
        Self {
            forms: NumberForms::of(&text),
            text,
            base,
            short,
            marker: None,
        }
    }

    fn compound(words: &[String]) -> Option<Self> {
        let first = words.first()?;
        if !first.starts_with(|character: char| character.is_ascii_digit()) {
            return None;
        }
        let short = match Self::parse(first) {
            Some(number) => ShortNumber {
                text: number.text,
                rest: words[1..].to_vec(),
                kept: false,
            },
            None => ShortNumber {
                text: base_house_number(first)?.to_string(),
                rest: words.to_vec(),
                kept: true,
            },
        };
        let text = words.join(" ");
        Some(Self::new(text, base_house_number(first)?, Some(short)))
    }

    pub(super) fn flat_text(&self, unit: &str) -> String {
        format!("{unit} {}", self.text)
    }

    pub(super) fn parse(word: &str) -> Option<Self> {
        let digits = word.trim_end_matches(|character: char| character.is_alphabetic());
        if word[digits.len()..].chars().count() > 1
            || !digits.split('_').all(|group| {
                !group.is_empty() && group.chars().all(|character| character.is_ascii_digit())
            })
        {
            return None;
        }
        let text = word.replace('_', " ");
        Some(Self::new(text, base_house_number(word)?, None))
    }

    #[inline]
    pub(super) fn plain(&self) -> Option<u32> {
        is_numeric_token(&self.text).then_some(self.base)
    }
}

fn labelled_number(words: &[String]) -> Option<(usize, HouseNumber)> {
    words
        .iter()
        .enumerate()
        .find_map(|(at, word)| HouseNumber::parse(word).map(|number| (at, number)))
        .or_else(|| {
            words.iter().enumerate().find_map(|(at, word)| {
                let digits = word
                    .find(|character: char| !character.is_ascii_digit())
                    .map_or(word.as_str(), |end| &word[..end]);
                (!digits.is_empty())
                    .then(|| HouseNumber::parse(digits))
                    .flatten()
                    .map(|number| (at, number))
            })
        })
}
