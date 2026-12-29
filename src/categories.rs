use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::OnceLock,
};

use serde::{Deserialize, de::IgnoredAny};

use crate::util::fold::search_key;

#[derive(Deserialize)]
struct Catalog {
    presets: Vec<(String, String, Vec<usize>, Vec<String>)>,
    kinds: Vec<(String, Vec<String>)>,
    sought: BTreeMap<String, Vec<Sense>>,
    asides: BTreeMap<String, (Says, Vec<String>)>,
    ands: BTreeMap<String, Vec<String>>,
    endings: BTreeMap<String, Vec<(String, String)>>,
    groups: Vec<(IgnoredAny, Vec<GroupWord>)>,
    names: BTreeMap<String, Vec<usize>>,
    regional: BTreeMap<String, Vec<usize>>,
    languages: BTreeMap<String, Vec<String>>,
    titles: Vec<BTreeMap<String, String>>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum GroupWord {
    Whole(String),
    Prefix(String, usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Says {
    How,
    Here,
    About,
}

#[derive(Debug, Clone, Deserialize)]
struct Sense {
    languages: Vec<String>,
    country: String,
    steps: Vec<Vec<usize>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Kind {
    pub category: &'static str,
    pub tags: &'static [String],
}

impl From<&'static str> for Kind {
    fn from(category: &'static str) -> Self {
        Self {
            category,
            tags: &[],
        }
    }
}

impl Kind {
    pub fn terms(self) -> impl Iterator<Item = String> {
        std::iter::once(self.category.replacen(' ', "=", 1)).chain(self.tags.iter().cloned())
    }

    pub fn is_of(self, category: &str, tags: &[String]) -> bool {
        self.terms().all(|term| {
            let (key, value) = category.split_once(':').unwrap_or((category, ""));
            term == key || term.split_once('=') == Some((key, value)) || tags.contains(&term)
        })
    }

    pub fn is_cuisine(self) -> bool {
        self.category.starts_with("cuisine ")
    }

    pub fn includes(self, other: Self) -> bool {
        let within = other.category.strip_prefix(self.category);
        within.is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
            && self.tags.iter().all(|tag| other.tags.contains(tag))
    }
}

struct Table {
    presets: Vec<(String, Vec<String>)>,
    ids: HashMap<String, usize>,
    stated: HashSet<String>,
    stated_by: HashSet<String>,
    sought: HashMap<String, Vec<Sense>>,
    asides: Asides,
    ands: HashMap<String, Vec<String>>,
    endings: BTreeMap<String, Vec<(String, String)>>,
    phrases: Box<[Phrase]>,
    spoken: Vec<Vec<String>>,
    categories: Vec<String>,
    says_more: HashMap<String, Vec<String>>,
    strong: HashMap<String, Box<[usize]>>,
    named: HashMap<String, Box<[usize]>>,
    strong_sorted: Box<[String]>,
    name_words: HashMap<String, Box<[usize]>>,
    phrase_words: HashSet<String>,
    prefixed: Vec<Prefixed>,
    languages: HashMap<String, Vec<String>>,
    titles: HashMap<String, BTreeMap<String, String>>,
    own_titles: Vec<BTreeMap<String, String>>,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Phrase {
    key: Box<str>,
    spelt: Box<str>,
    spoken: usize,
}

#[derive(Debug, Default)]
pub struct Weights(Vec<f32>);

impl Weights {
    pub fn add(&mut self, kinds: &[usize], share: f32) {
        for &kind in kinds {
            if self.0.len() <= kind {
                self.0.resize(kind + 1, 0.0);
            }
            self.0[kind] += share;
        }
    }

    fn of(&self, kind: usize) -> f32 {
        self.0.get(kind).copied().unwrap_or(0.0)
    }
}

struct Prefixed {
    word: String,
    min_chars: usize,
    presets: Box<[usize]>,
}

pub fn of_preset(id: &str) -> Option<Kind> {
    let table = table();
    let (category, tags) = &table.presets[*table.ids.get(id)?];
    Some(Kind { category, tags })
}

pub fn states(tag: &str) -> bool {
    table().stated.contains(tag)
}

pub fn states_by(key: &str) -> bool {
    table().stated_by.contains(key)
}

pub fn load() {
    table();
}

fn table() -> &'static Table {
    static TABLE: OnceLock<Table> = OnceLock::new();
    TABLE.get_or_init(|| {
        let text = zstd::decode_all(&include_bytes!("../catalog/categories.json.zst")[..])
            .expect("catalog/categories.json.zst is zstd");
        let catalog: Catalog =
            serde_json::from_slice(&text).expect("catalog/categories.json is a category catalog");
        build(&catalog)
    })
}

fn build(catalog: &Catalog) -> Table {
    let ands = catalog
        .ands
        .iter()
        .filter_map(|(word, languages)| Some((search_key(word)?, languages.clone())))
        .collect::<HashMap<_, _>>();
    let categories: Vec<String> = catalog
        .presets
        .iter()
        .map(|(_, category, ..)| category.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut members = vec![BTreeSet::new(); catalog.groups.len()];
    for (preset, (_, _, groups, _)) in catalog.presets.iter().enumerate() {
        for &group in groups {
            members[group].insert(preset);
        }
    }

    let mut strong = HashMap::<String, BTreeSet<usize>>::new();
    let mut named = HashMap::<String, BTreeSet<usize>>::new();
    let mut name_words = HashMap::<String, BTreeSet<usize>>::new();
    let add = |table: &mut HashMap<String, BTreeSet<usize>>, key: &str, presets: &[usize]| {
        table.entry(key.to_string()).or_default().extend(presets);
    };
    for (names, regional) in [(&catalog.names, false), (&catalog.regional, true)] {
        for (name, presets) in names {
            let Some(key) = search_key(name) else {
                continue;
            };
            let whole = if regional {
                &mut name_words
            } else {
                &mut strong
            };
            add(whole, &key, presets);
            if !regional {
                add(&mut named, &key, presets);
            }
            for word in key.split(' ') {
                add(&mut name_words, word, presets);
            }
        }
    }
    let mut prefixed = Vec::new();
    for ((_, words), members) in catalog.groups.iter().zip(&members) {
        for word in words {
            let (word, min_chars) = match word {
                GroupWord::Whole(word) => (word, None),
                GroupWord::Prefix(word, min_chars) => (word, Some(*min_chars)),
            };
            let Some(key) = search_key(word) else {
                continue;
            };
            strong.entry(key.clone()).or_default().extend(members);
            if let Some(min_chars) = min_chars {
                prefixed.push(Prefixed {
                    word: key,
                    min_chars,
                    presets: members.iter().copied().collect(),
                });
            }
        }
    }
    prefixed.sort_by(|a, b| a.word.cmp(&b.word));
    let frozen = |table: HashMap<String, BTreeSet<usize>>| {
        table
            .into_iter()
            .map(|(word, set)| (word, set.into_iter().collect()))
            .collect()
    };
    let mut titles = HashMap::<String, BTreeMap<String, String>>::new();
    for ((id, category, ..), named) in catalog.presets.iter().zip(&catalog.titles) {
        let own = id.replace('/', " ") == *category;
        if own || !titles.contains_key(category) {
            titles.insert(category.clone(), named.clone());
        }
    }
    let mut languages = HashMap::<String, Vec<String>>::new();
    for (word, spoken) in &catalog.languages {
        if let Some(key) = search_key(word) {
            languages
                .entry(key)
                .or_default()
                .extend(spoken.iter().cloned());
        }
    }
    let mut sought = HashMap::<String, Vec<Sense>>::new();
    let mut signed = HashMap::<String, Vec<Sense>>::new();
    for (word, senses) in &catalog.sought {
        let Some(key) = search_key(word) else {
            continue;
        };
        for sense in senses {
            let said = |word: &&str| {
                !(ands.get(*word)).is_some_and(|spoken| {
                    spoken
                        .iter()
                        .any(|language| sense.languages.contains(language))
                })
            };
            let with_the_sign = key.split(' ').filter(said).collect::<Vec<_>>().join(" ");
            if with_the_sign != key && !with_the_sign.is_empty() {
                signed.entry(with_the_sign).or_default().push(sense.clone());
            }
        }
        sought
            .entry(key)
            .or_default()
            .extend(senses.iter().cloned());
    }
    for (key, senses) in signed {
        sought.entry(key).or_insert(senses);
    }
    let (phrases, spoken) = phrases(catalog);
    let mut strong_sorted = strong.keys().cloned().collect::<Vec<_>>();
    strong_sorted.sort_unstable();
    let stated = catalog
        .presets
        .iter()
        .flat_map(|(_, _, _, tags)| tags.iter().cloned())
        .chain(
            catalog
                .kinds
                .iter()
                .map(|(category, _)| category.replacen(' ', "=", 1)),
        )
        .collect::<HashSet<_>>();
    let phrase_words = sought
        .keys()
        .chain(named.keys())
        .flat_map(|phrase| phrase.split(' '))
        .map(str::to_owned)
        .collect();
    Table {
        presets: catalog
            .presets
            .iter()
            .map(|(_, category, _, tags)| (category.clone(), tags.clone()))
            .chain(catalog.kinds.iter().cloned())
            .collect(),
        ids: catalog
            .presets
            .iter()
            .enumerate()
            .map(|(at, (id, ..))| (id.clone(), at))
            .collect(),
        stated_by: stated
            .iter()
            .filter_map(|tag| Some(tag.split_once('=')?.0.to_string()))
            .collect(),
        stated,
        sought,
        asides: asides(catalog),
        ands,
        endings: catalog.endings.clone(),
        phrase_words,
        phrases,
        spoken,
        says_more: categories
            .iter()
            .chain(catalog.kinds.iter().map(|(category, _)| category))
            .filter(|category| {
                let key = category.split(' ').next().unwrap_or_default();
                key == "cuisine" || key.starts_with("diet:")
            })
            .map(|category| (category.clone(), vec![category.replacen(' ', "=", 1)]))
            .collect(),
        categories,
        strong_sorted: strong_sorted.into_boxed_slice(),
        strong: frozen(strong),
        named: frozen(named),
        name_words: frozen(name_words),
        prefixed,
        languages,
        titles,
        own_titles: catalog.titles.clone(),
    }
}

fn phrases(catalog: &Catalog) -> (Box<[Phrase]>, Vec<Vec<String>>) {
    let mut spoken = BTreeMap::<Vec<String>, usize>::new();
    let mut phrases = BTreeSet::new();
    let sought = catalog.sought.iter().map(|(word, senses)| {
        let languages = senses.iter().flat_map(|sense| &sense.languages);
        (word, languages.cloned().collect::<BTreeSet<_>>())
    });
    let named = catalog.names.keys().filter_map(|word| {
        let languages = catalog.languages.get(word)?;
        Some((word, languages.iter().cloned().collect()))
    });
    for (word, languages) in sought.chain(named) {
        let Some(key) = search_key(word) else {
            continue;
        };
        let count = spoken.len();
        phrases.insert(Phrase {
            key: key.into(),
            spelt: word.as_str().into(),
            spoken: *spoken
                .entry(languages.into_iter().collect())
                .or_insert(count),
        });
    }
    let mut lists = vec![Vec::new(); spoken.len()];
    for (languages, at) in spoken {
        lists[at] = languages;
    }
    (phrases.into_iter().collect(), lists)
}

pub fn holding(kind: Kind) -> Box<[usize]> {
    let table = table();
    let terms = kind.terms().collect::<HashSet<_>>();
    let holds = |(category, tags): &(String, Vec<String>)| {
        terms.contains(&category.replacen(' ', "=", 1))
            && tags.iter().all(|tag| terms.contains(tag))
    };
    (0..table.presets.len())
        .filter(|&at| holds(&table.presets[at]))
        .collect()
}

#[derive(Debug, Clone)]
pub struct Becoming {
    pub text: &'static str,
    pub wanted: Wanted,
    pub weight: f32,
}

pub fn in_words(kind: Kind, said: &Said, first: &[String]) -> Option<&'static str> {
    let table = table();
    let at = table
        .presets
        .iter()
        .position(|(category, tags)| *category == kind.category && tags.as_slice() == kind.tags)?;
    let titles = table.own_titles.get(at)?;
    first
        .iter()
        .chain(&said.languages)
        .map(String::as_str)
        .chain(["en"])
        .filter_map(|language| in_language(titles, language))
        .find(|title| {
            wanted(title, said).is_some_and(|wanted| {
                let first = wanted.steps.first().into_iter().flatten();
                first
                    .copied()
                    .any(|told| told == kind || told.includes(kind))
            })
        })
}

const NEARLY_TYPED: f32 = 3.0;

pub fn becoming(typed: &str, said: &Said, weights: &Weights, most: usize) -> Vec<Becoming> {
    let table = table();
    let Some(mut key) = search_key(typed) else {
        return Vec::new();
    };
    let written = key.len();
    if typed.ends_with(char::is_whitespace) {
        key.push(' ');
    }
    let from = table
        .phrases
        .partition_point(|phrase| *phrase.key < *key.trim_end());
    let first_kinds = |key: &str| {
        let sought = table.sought.get(key).into_iter().flatten();
        let sought = sought.filter_map(|sense| sense.steps.first()).flatten();
        let named = table.named.get(key).into_iter().flatten();
        sought.chain(named).copied()
    };
    let mut found = table.phrases[from..]
        .iter()
        .take_while(|phrase| phrase.key.starts_with(key.trim_end()))
        .filter(|phrase| phrase.key.len() == written || phrase.key.starts_with(&key))
        .filter(|phrase| said.any_of(&table.spoken[phrase.spoken]))
        .map(|phrase| {
            let weight = first_kinds(&phrase.key)
                .map(|kind| weights.of(kind))
                .fold(0.0, f32::max);
            let left = phrase.key[written..].chars().count() as f32;
            (weight / (NEARLY_TYPED + left), phrase)
        })
        .collect::<Vec<_>>();
    let foreign = |phrase: &Phrase| {
        let spoken = &table.spoken[phrase.spoken];
        said.languages.is_empty() && !spoken.iter().any(|language| language == "en")
    };
    found.sort_by(|(a, one), (b, other)| {
        (foreign(one).cmp(&foreign(other)))
            .then_with(|| b.total_cmp(a))
            .then_with(|| one.cmp(other))
    });
    let mut kept = Vec::<Becoming>::new();
    let mut keys = HashSet::new();
    for (weight, phrase) in found {
        if kept.len() >= most {
            break;
        }
        if !keys.insert(&phrase.key) {
            continue;
        }
        if let Some(wanted) = wanted(&phrase.key, said).filter(|wanted| wanted.here) {
            kept.push(Becoming {
                text: &phrase.spelt,
                wanted,
                weight,
            });
        }
    }
    kept
}

fn said_in(key: &str, said: &Said) -> bool {
    table()
        .languages
        .get(key)
        .is_some_and(|languages| said.any_of(languages))
}

fn in_language<'a>(titles: &'a BTreeMap<String, String>, language: &str) -> Option<&'a str> {
    titles
        .get(language)
        .or_else(|| titles.get(language.split('-').next()?))
        .map(String::as_str)
}

pub fn title(category: &str, language: &str) -> Option<&'static str> {
    in_language(table().titles.get(category)?, language)
}

pub fn presets_for_word(word: &str) -> Vec<&'static str> {
    search_key(word).map_or_else(Vec::new, |key| for_key(&key, false))
}

pub fn presets_for_prefix(prefix: &str) -> Vec<&'static str> {
    search_key(prefix).map_or_else(Vec::new, |key| for_key(&key, true))
}

pub fn of_query(query: &str) -> Option<Vec<Kind>> {
    let table = table();
    let key = search_key(query)?;
    let found = kinds(table, table.strong.get(&key).into_iter().flatten().copied());
    (!found.is_empty()).then_some(found)
}

#[derive(Debug, Default)]
pub struct Said {
    pub country: Option<String>,
    pub languages: Vec<String>,
    pub here: bool,
}

impl Said {
    fn any_of(&self, told: &[String]) -> bool {
        self.languages.is_empty()
            || self
                .languages
                .iter()
                .filter_map(|language| language.split(['-', '_', '@']).next())
                .any(|base| told.iter().any(|told| told.eq_ignore_ascii_case(base)))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wanted {
    pub steps: Vec<Vec<Kind>>,
    pub here: bool,
}

const SHORTEST_WORD_WITH_AN_ENDING: usize = 3;
const MOST_WORDS_WITH_AN_ENDING: usize = 4;

pub fn wanted(query: &str, said: &Said) -> Option<Wanted> {
    let key = search_key(query)?;
    let known = listed(&key, said);
    if known.as_ref().is_some_and(|wanted| wanted.here) {
        return known;
    }
    of_one(&key, said).or(known)
}

pub fn is_listed_here(words: &str, said: &Said) -> bool {
    search_key(words)
        .and_then(|key| listed(&key, said))
        .is_some_and(|wanted| wanted.here)
}

fn of_one(key: &str, said: &Said) -> Option<Wanted> {
    if key.split(' ').count() > MOST_WORDS_WITH_AN_ENDING {
        return None;
    }
    let endings = &table().endings;
    let mut spoken = endings
        .iter()
        .filter(|(language, _)| said.any_of(std::slice::from_ref(language)))
        .filter(|(language, _)| !begins_a_longer_word(key, language));
    spoken.find_map(|(language, changes)| {
        let said = Said {
            country: said.country.clone(),
            languages: vec![language.clone()],
            here: said.here,
        };
        singulars(key, changes)
            .iter()
            .find_map(|one| listed(one, &said).filter(|wanted| wanted.here))
    })
}

fn begins_a_longer_word(key: &str, language: &String) -> bool {
    let table = table();
    let from = table.phrases.partition_point(|phrase| *phrase.key < *key);
    table.phrases[from..]
        .iter()
        .map_while(|phrase| Some((phrase.key.strip_prefix(key)?, phrase.spoken)))
        .filter(|(rest, _)| !rest.is_empty() && !rest.starts_with(' '))
        .any(|(_, spoken)| table.spoken[spoken].contains(language))
}

fn singulars(key: &str, changes: &[(String, String)]) -> Vec<String> {
    let mut read = vec![String::new()];
    for word in key.split(' ') {
        let mut longer = Vec::new();
        for before in &read {
            let kept = [before.as_str(), word].join(" ").trim_start().to_owned();
            longer.extend(changes.iter().filter_map(|(one, many)| {
                let one = format!("{}{one}", kept.strip_suffix(many.as_str())?);
                let word = one.rsplit(' ').next()?;
                (word.chars().count() >= SHORTEST_WORD_WITH_AN_ENDING).then_some(one)
            }));
            longer.push(kept);
        }
        read = longer;
    }
    read.retain(|one| one != key);
    read
}

fn listed(key: &str, said: &Said) -> Option<Wanted> {
    let table = table();
    let named_here = said_in(key, said);
    let senses = table.sought.get(key).map_or(&[][..], Vec::as_slice);
    let of_country = senses
        .iter()
        .filter(|sense| said.country.as_ref() == Some(&sense.country))
        .collect::<Vec<_>>();
    let anywhere = || senses.iter().filter(|sense| sense.country.is_empty());
    let commonest = || anywhere().rev().max_by_key(|sense| sense.languages.len());
    let mut told = if !of_country.is_empty() {
        of_country
    } else if said.languages.is_empty() {
        commonest().into_iter().collect()
    } else {
        anywhere()
            .filter(|sense| said.any_of(&sense.languages))
            .collect()
    };
    let here = named_here || !told.is_empty();
    if !here {
        told.extend(commonest());
    }
    let named = |words: &'static HashMap<String, Box<[usize]>>| {
        words
            .get(key)
            .filter(|_| named_here || !here)
            .into_iter()
            .flatten()
            .copied()
    };
    let deepest = told.iter().map(|sense| sense.steps.len()).max();
    let mut steps = (0..deepest.unwrap_or_default())
        .map(|step| {
            let sold = told.iter().filter_map(|sense| sense.steps.get(step));
            kinds(table, sold.flatten().copied())
        })
        .collect::<Vec<_>>();
    let own = kinds(table, named(&table.named));
    if !own.is_empty() {
        let told = steps.first_mut().map(std::mem::take).unwrap_or_default();
        let agreed = told.iter().any(|kind| own.contains(kind));
        let (with_own, after) = told
            .into_iter()
            .partition::<Vec<_>, _>(|kind| !agreed || kind.is_cuisine() || own.contains(kind));
        let first = without_narrower(&own.into_iter().chain(with_own).collect());
        steps.splice(..steps.len().min(1), [first, after]);
    }
    steps.retain(|kinds| !kinds.is_empty());
    if steps.is_empty() {
        steps.push(kinds(table, named(&table.strong)));
    }
    steps.retain(|kinds| !kinds.is_empty());
    (!steps.is_empty()).then_some(Wanted { steps, here })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub words: String,
    pub wanted: Wanted,
    pub place: Option<String>,
    pub beside: Option<String>,
    pub linked: bool,
    pub place_is_a_town: bool,
    pub whole: bool,
}

const MOST_JOINING_WORDS: usize = 3;

impl Request {
    pub fn places(&self) -> Vec<String> {
        let Some(place) = &self.place else {
            return Vec::new();
        };
        let beside = self.beside.as_ref().unwrap_or(place);
        let words = beside.split(' ').collect::<Vec<_>>();
        let size = place.split(' ').count();
        let opens = words.windows(size).position(|run| run.join(" ") == *place);
        let opens = opens.unwrap_or_default();
        let ends = opens + size;
        let last = words.len().min(ends + MOST_JOINING_WORDS);
        let mut runs = (opens.saturating_sub(MOST_JOINING_WORDS)..=opens)
            .flat_map(|from| (ends..=last).map(move |to| from..to))
            .collect::<Vec<_>>();
        runs.sort_by_key(|run| std::cmp::Reverse(run.len()));
        runs.into_iter()
            .filter_map(|run| words.get(run))
            .map(|run| run.join(" "))
            .collect()
    }
}

pub fn of_request(query: &str, wanted: &dyn Fn(&str) -> Option<Wanted>) -> Option<Request> {
    of_requests(query, wanted).into_iter().next()
}

pub fn both(steps: &[Vec<Kind>], wider: &[Vec<Kind>]) -> Vec<Vec<Kind>> {
    let within = |kind: Kind, wider: Kind| {
        if wider != kind && wider.includes(kind) {
            return Some(kind);
        }
        let tags = table().says_more.get(kind.category)?;
        (!table().says_more.contains_key(wider.category) && wider.tags.is_empty()).then_some(Kind {
            category: wider.category,
            tags,
        })
    };
    let wider = wider.concat();
    steps
        .iter()
        .map(|kinds| {
            let pairs = kinds
                .iter()
                .flat_map(|&kind| wider.iter().map(move |&wider| (kind, wider)));
            pairs
                .filter_map(|(kind, wider)| within(kind, wider))
                .collect::<Vec<_>>()
        })
        .filter(|kinds| !kinds.is_empty())
        .collect()
}

pub fn of_requests(query: &str, wanted: &dyn Fn(&str) -> Option<Wanted>) -> Vec<Request> {
    let mut requests = Vec::new();
    let Some(key) = search_key(query) else {
        return requests;
    };
    if let Some(wanted) = wanted(&key) {
        requests.push(Request {
            words: key,
            wanted,
            place: None,
            beside: None,
            linked: false,
            place_is_a_town: false,
            whole: true,
        });
        return requests;
    }
    let tokens = key.split_whitespace().collect::<Vec<_>>();
    for size in (1..tokens.len()).rev() {
        let (first, behind) = tokens.split_at(size);
        let (before, last) = tokens.split_at(tokens.len() - size);
        for (words, rest, is_behind) in [(first, behind, true), (last, before, false)] {
            let words = words.join(" ");
            if words.chars().count() < crate::util::text::MIN_TYPO_CHARS {
                continue;
            }
            let Some(kind) = wanted(&words) else {
                continue;
            };
            let (place, links) = without_connectors(rest);
            requests.push(Request {
                words,
                wanted: kind,
                place: (!place.is_empty()).then(|| place.join(" ")),
                beside: (links || !place.is_empty()).then(|| rest.join(" ")),
                linked: links,
                place_is_a_town: is_behind && says_only_how(&rest.join(" ")),
                whole: false,
            });
        }
    }
    requests
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Split {
    pub written: String,
    pub what: String,
    pub beside: String,
    pub place: String,
    pub linked: bool,
}

const MOST_WORDS_SPLIT_OFF: usize = 4;

pub fn splits(query: &str) -> Vec<Split> {
    let key = search_key(query).unwrap_or_default();
    let tokens = key.split_whitespace().collect::<Vec<_>>();
    let mut splits = Vec::new();
    for size in (1..tokens.len()).rev() {
        if size.min(tokens.len() - size) > MOST_WORDS_SPLIT_OFF {
            continue;
        }
        let (first, behind) = tokens.split_at(tokens.len() - size);
        let (before, last) = tokens.split_at(size);
        for (what, place, is_behind) in [(first, behind, true), (last, before, false)] {
            let (asked, links_behind) = without_connectors(what);
            let (named, links_before) = without_connectors(place);
            if asked.is_empty() || named.is_empty() {
                continue;
            }
            let meet = if is_behind {
                what.ends_with(asked) && place.starts_with(named)
            } else {
                place.ends_with(named) && what.starts_with(asked)
            };
            splits.push(Split {
                written: what.join(" "),
                what: asked.join(" "),
                beside: place.join(" "),
                place: named.join(" "),
                linked: !meet && (links_behind || links_before),
            });
        }
    }
    splits
}

#[derive(Debug, PartialEq, Eq)]
pub struct Plainer {
    pub words: String,
    pub here: bool,
    pub about: bool,
    pub joined: bool,
    pub may_be_named: bool,
    pub half_typed: bool,
}

pub fn plainer(query: &str, said: &Said) -> Vec<Plainer> {
    let mut readings = Vec::new();
    let Some(key) = search_key(query) else {
        return readings;
    };
    let mut text = key.as_str();
    let (mut may_be_named, mut here, mut about) = (true, false, false);
    let mut whole_end = None;
    while let Some(end) = without_an_end(text, Some(said)) {
        if !end.opens {
            let size = text.len() - end.rest.len();
            whole_end.get_or_insert(if end.joined { 0 } else { size });
        }
        may_be_named &= end.joined && end.opens;
        here |= end.here;
        about |= end.about;
        text = end.rest;
        if !text.is_empty() {
            readings.push(Plainer {
                words: text.to_string(),
                here,
                about,
                joined: end.joined,
                may_be_named,
                half_typed: false,
            });
        }
    }
    if text.is_empty() {
        readings.clear();
    }
    let is_longer = |end: &WithoutAnEnd<'_>| {
        !end.rest.is_empty() && key.len() - end.rest.len() > whole_end.unwrap_or(0)
    };
    if !query.ends_with(char::is_whitespace)
        && let Some(end) = without_half_an_end(&key).filter(is_longer)
    {
        let whole = std::iter::successors(Some((end.rest.to_owned(), end.here)), |(text, here)| {
            without_an_end(text, None).map(|end| (end.rest.to_owned(), end.here || *here))
        });
        let whole = whole.collect::<Vec<_>>();
        if whole.last().is_some_and(|(text, _)| !text.is_empty()) {
            readings.extend(whole.into_iter().map(|(words, here)| Plainer {
                words,
                here,
                about: false,
                joined: false,
                may_be_named: false,
                half_typed: true,
            }));
        }
    }
    readings
}

fn without_half_an_end(text: &str) -> Option<WithoutAnEnd<'_>> {
    let said = &table().asides;
    word_starts(text).find_map(|at| {
        let half = text[at..].trim_start();
        let from = said.sorted.partition_point(|(phrase, _)| **phrase < *half);
        let mut begun = said.sorted[from..]
            .iter()
            .take_while(|(phrase, _)| phrase.starts_with(half))
            .filter(|(phrase, aside)| {
                phrase.len() > half.len() && !matches!(aside, Aside::About(_))
            })
            .peekable();
        begun.peek()?;
        Some(WithoutAnEnd {
            rest: text[..at].trim_end(),
            here: begun.any(|(_, aside)| *aside == Aside::Here),
            about: false,
            joined: false,
            opens: false,
        })
    })
}

fn word_starts(text: &str) -> impl DoubleEndedIterator<Item = usize> {
    let parts = |before: Option<char>, after: Option<char>| {
        [before, after].iter().any(|side| {
            side.is_none_or(|side| side == ' ' || crate::parse::lattice::is_unspaced(side))
        })
    };
    text.char_indices()
        .map(|(at, _)| at)
        .filter(move |&at| parts(text[..at].chars().next_back(), text[at..].chars().next()))
}

pub(crate) fn says_only_how(words: &str) -> bool {
    let Some(key) = search_key(words) else {
        return false;
    };
    let mut text = key.as_str();
    while let Some(end) = without_an_end(text, None) {
        text = end.rest;
    }
    text.is_empty()
}

struct WithoutAnEnd<'a> {
    rest: &'a str,
    here: bool,
    about: bool,
    joined: bool,
    opens: bool,
}

fn without_an_end<'a>(text: &'a str, said: Option<&Said>) -> Option<WithoutAnEnd<'a>> {
    let Asides {
        phrases, longest, ..
    } = &table().asides;
    let counts = |phrase: &&Aside| match phrase {
        Aside::About(languages) => said.is_some_and(|said| said.any_of(languages)),
        _ => true,
    };
    let cuts = word_starts(text).chain([text.len()]).collect::<Vec<_>>();
    let behind = cuts
        .iter()
        .filter(|&&at| text.len() - at <= *longest)
        .find_map(|&at| {
            let phrase = phrases.get(text[at..].trim_start()).filter(counts)?;
            Some(WithoutAnEnd {
                rest: text[..at].trim_end(),
                here: *phrase == Aside::Here,
                about: matches!(phrase, Aside::About(_)),
                joined: *phrase == Aside::Joins,
                opens: false,
            })
        });
    let before = cuts
        .iter()
        .rev()
        .filter(|&&at| at <= *longest)
        .find_map(|&at| {
            let phrase = phrases.get(text[..at].trim_end()).filter(counts)?;
            let rest = text[at..].trim_start();
            let words = rest.split_whitespace().collect::<Vec<_>>();
            let of_a_place = without_connectors(&words).0.len() < words.len();
            Some(WithoutAnEnd {
                rest,
                here: *phrase == Aside::Here && !of_a_place,
                about: matches!(phrase, Aside::About(_)),
                joined: *phrase == Aside::Joins,
                opens: true,
            })
        });
    [behind, before]
        .into_iter()
        .flatten()
        .min_by_key(|end| end.joined)
}

#[derive(Clone, PartialEq, Eq)]
enum Aside {
    Joins,
    How,
    Here,
    About(Vec<String>),
}

struct Asides {
    phrases: HashMap<String, Aside>,
    sorted: Vec<(String, Aside)>,
    longest: usize,
}

pub fn is_and(word: &str, said: &Said) -> bool {
    search_key(word)
        .and_then(|word| table().ands.get(&word))
        .is_some_and(|languages| said.any_of(languages))
}

fn asides(catalog: &Catalog) -> Asides {
    let joins = connectors()
        .keys()
        .map(|phrase| (phrase.clone(), Aside::Joins));
    let listed = catalog
        .asides
        .iter()
        .filter_map(|(phrase, (says, languages))| {
            let aside = match says {
                Says::How => Aside::How,
                Says::Here => Aside::Here,
                Says::About => Aside::About(languages.clone()),
            };
            Some((search_key(phrase)?, aside))
        });
    let phrases = joins.chain(listed).collect::<HashMap<_, _>>();
    let longest = phrases.keys().map(|phrase| phrase.len() + 1).max();
    let mut sorted = phrases
        .iter()
        .map(|(phrase, aside)| (phrase.clone(), aside.clone()))
        .collect::<Vec<_>>();
    sorted.sort_unstable_by(|(one, _), (other, _)| one.cmp(other));
    Asides {
        phrases,
        sorted,
        longest: longest.unwrap_or(0),
    }
}

pub fn is_in_no_phrase(words: &str) -> bool {
    let known = &table().phrase_words;
    !words.split(' ').any(|word| known.contains(word))
}

pub fn without_joining_words(text: &str) -> Option<String> {
    let key = search_key(text)?;
    let words = key.split_whitespace().collect::<Vec<_>>();
    let own = without_connectors(&words).0;
    Some(if own.is_empty() { key } else { own.join(" ") })
}

fn without_connectors<'a>(mut words: &'a [&'a str]) -> (&'a [&'a str], bool) {
    let connectors = connectors();
    let longest = connectors
        .keys()
        .map(|connector| connector.split(' ').count())
        .max();
    let longest = longest.unwrap_or(0);
    let (mut cut, mut links) = (true, false);
    while cut {
        cut = false;
        for size in (1..=longest.min(words.len())).rev() {
            let (before, behind) = (&words[..size], &words[words.len() - size..]);
            let (says_where, rest) = if let Some(told) = connectors.get(&before.join(" ")) {
                (told, &words[size..])
            } else if let Some(told) = connectors.get(&behind.join(" ")) {
                (told, &words[..words.len() - size])
            } else {
                continue;
            };
            links |= says_where;
            words = rest;
            cut = true;
            break;
        }
    }
    (words, links)
}

fn connectors() -> &'static HashMap<String, bool> {
    static CONNECTORS: OnceLock<HashMap<String, bool>> = OnceLock::new();
    CONNECTORS.get_or_init(|| {
        let listed = include_str!("parse/lattice/data/near.txt")
            .lines()
            .filter(|line| !line.starts_with('#'))
            .flat_map(|line| line.split('|'))
            .filter_map(search_key)
            .collect::<HashSet<_>>();
        let only_join = listed
            .iter()
            .flat_map(|longer| {
                longer
                    .match_indices(' ')
                    .map(move |(at, _)| longer.split_at(at))
            })
            .filter(|(front, _)| listed.contains(*front))
            .map(|(_, end)| end.trim_start())
            .collect::<HashSet<_>>();
        let says_where = |connector: &String| !only_join.contains(connector.as_str());
        listed
            .iter()
            .map(|connector| (connector.clone(), says_where(connector)))
            .collect()
    })
}

pub fn strong_words_starting(prefix: &str) -> impl Iterator<Item = &'static str> {
    let sorted = &table().strong_sorted;
    let from = sorted.partition_point(|word| word.as_str() < prefix);
    sorted[from..]
        .iter()
        .map(String::as_str)
        .take_while(move |word| word.starts_with(prefix))
}

pub fn keys() -> Vec<&'static str> {
    let mut keys = table()
        .categories
        .iter()
        .map(|category| {
            category
                .split_once(' ')
                .map_or(category.as_str(), |(key, _)| key)
        })
        .collect::<Vec<_>>();
    keys.dedup();
    keys
}

pub fn is_known(category: &str) -> bool {
    let table = table();
    table
        .categories
        .binary_search_by(|known| known.as_str().cmp(category))
        .is_ok()
        || table.categories.iter().any(|known| {
            known
                .split_once(' ')
                .is_some_and(|(key, _)| key == category)
        })
}

const ACCESS_POINTS: [&str; 10] = [
    "amenity:bicycle_parking",
    "amenity:bicycle_rental",
    "amenity:parking",
    "amenity:parking_entrance",
    "amenity:taxi",
    "highway:bus_stop",
    "public_transport:platform",
    "public_transport:stop_position",
    "railway:platform",
    "railway:tram_stop",
];

pub fn is_access_point(category: &str) -> bool {
    ACCESS_POINTS.contains(&category)
}

pub fn holds(categories: &[&str], category: &str) -> bool {
    let (key, value) = category.split_once(':').unwrap_or((category, ""));
    categories.iter().any(|named| match named.split_once(' ') {
        Some((named_key, named_value)) => named_key == key && named_value == value,
        None => *named == key,
    })
}

fn for_key(key: &str, prefix: bool) -> Vec<&'static str> {
    let table = table();
    let full = table.strong.get(key).into_iter().flatten().copied();
    let reached = prefix.then(|| {
        let typed = key.chars().count();
        let start = table
            .prefixed
            .partition_point(|entry| entry.word.as_str() < key);
        table.prefixed[start..]
            .iter()
            .take_while(|entry| entry.word.starts_with(key))
            .filter(move |entry| typed >= entry.min_chars)
            .flat_map(|entry| entry.presets.iter().copied())
    });
    let strong = names(table, full.chain(reached.into_iter().flatten()));
    if !strong.is_empty() {
        return strong;
    }
    names(
        table,
        table.name_words.get(key).into_iter().flatten().copied(),
    )
}

fn names(table: &'static Table, presets: impl Iterator<Item = usize>) -> Vec<&'static str> {
    presets
        .map(|preset| table.presets[preset].0.as_str())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn kinds(table: &'static Table, presets: impl Iterator<Item = usize>) -> Vec<Kind> {
    without_narrower(
        &presets
            .map(|preset| {
                let (category, tags) = &table.presets[preset];
                Kind { category, tags }
            })
            .collect(),
    )
}

#[cfg(test)]
pub fn every_kind() -> impl Iterator<Item = Kind> {
    table()
        .presets
        .iter()
        .map(|(category, tags)| Kind { category, tags })
}

pub fn without_narrower(kinds: &BTreeSet<Kind>) -> Vec<Kind> {
    kinds
        .iter()
        .copied()
        .filter(|&kind| {
            !kinds
                .iter()
                .any(|&other| other != kind && other.includes(kind))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn said_anywhere(word: &str) -> Option<Wanted> {
        wanted(word, &Said::default())
    }

    fn said_by(languages: &[&str]) -> Said {
        Said {
            country: None,
            languages: languages.iter().map(|code| (*code).to_string()).collect(),
            here: false,
        }
    }

    #[test]
    fn a_kind_name_names_no_more_kinds_than_the_group_word_it_also_is() {
        for word in ["supermarkt", "ziekenhuis", "hospital"] {
            let narrow =
                said_anywhere(word).map_or_else(Vec::new, |wanted| wanted.steps[0].clone());
            let wide = of_query(word).unwrap_or_default();
            assert!(narrow.iter().all(|kind| wide.contains(kind)), "{word}");
        }
        assert!(
            said_anywhere("hospital")
                .is_some_and(|wanted| wanted.steps[0].contains(&"amenity hospital".into()))
        );
    }

    fn typed(text: &str) -> Vec<Plainer> {
        plainer(text, &Said::default())
    }

    fn typed_whole(text: &str) -> Vec<Plainer> {
        let mut readings = typed(text);
        readings.retain(|reading| !reading.half_typed);
        readings
    }

    #[test]
    fn words_that_only_say_how_are_read_past_at_both_ends() {
        for (text, left) in [
            ("best cheap sushi", Some("sushi")),
            ("authentic mexican food near me", Some("mexican food")),
            ("cheap hotels springfield", Some("hotels springfield")),
            ("günstige hotels", Some("hotels")),
            ("寿司 現在地付近", Some("寿司")),
            ("내 근처 치킨", Some("치킨")),
            ("new york pizza", None),
            ("bestseller books", None),
            ("sushi", None),
            ("best cheap", None),
            ("", None),
        ] {
            let left = left.and_then(search_key);
            let read = typed_whole(text).pop().map(|plainer| plainer.words);
            assert_eq!(read, left, "{text}");
        }
    }

    #[test]
    fn a_word_that_says_how_or_here_is_read_past_while_it_is_typed() {
        let sorted = table().asides.sorted.iter();
        let is_about = |aside: &Aside| matches!(aside, Aside::About(_));
        for (phrase, _) in sorted.filter(|(_, aside)| !is_about(aside)) {
            for (at, _) in phrase.char_indices().skip(1) {
                let half = &phrase[..at];
                if half.ends_with(' ') {
                    continue;
                }
                let text = format!("sushi {half}");
                let read = typed(&text);
                assert!(read.iter().any(|read| read.words == "sushi"), "{text}");
                let done = typed(&format!("{text} "));
                assert!(done.iter().all(|read| !read.half_typed), "{text}");
            }
        }
        for (text, here) in [("sushi near m", true), ("sushi open n", false)] {
            let read = typed(text).pop().expect("a word to read past");
            assert_eq!((read.words.as_str(), read.here), ("sushi", here), "{text}");
        }
    }

    #[test]
    fn a_listed_phrase_is_among_those_a_beginning_of_it_may_become() {
        for phrase in table().phrases.iter().step_by(199) {
            let senses = table().sought.get(&*phrase.key);
            let country = senses.map(|senses| senses[0].country.clone());
            let there = Said {
                country: country.filter(|country| !country.is_empty()),
                ..Said::default()
            };
            let letters = phrase.key.char_indices().map(|(at, _)| at).rev();
            for at in letters.take(3).filter(|&at| at > 0) {
                let typed = &phrase.key[..at];
                let found = becoming(typed, &there, &Weights::default(), usize::MAX);
                let keys = found
                    .iter()
                    .filter_map(|phrase| search_key(phrase.text))
                    .collect::<Vec<_>>();
                assert!(
                    keys.iter().any(|key| **key == *phrase.key),
                    "{typed}: {keys:?}"
                );
                let typed = typed.trim_end();
                assert!(keys.iter().all(|key| key.starts_with(typed)), "{typed}");
            }
        }
    }

    #[test]
    fn the_likelier_phrase_comes_first_and_the_shorter_one_among_equals() {
        let anyone = said_by(&["en"]);
        let florist = holding("shop florist".into());
        let mut weights = Weights::default();
        weights.add(&florist, 1.0);
        let first = |typed: &str, weights: &Weights| {
            let found = becoming(typed, &anyone, weights, 1);
            found.first().map(|phrase| phrase.text)
        };
        assert_eq!(first("flower", &weights), Some("flowers"));
        assert_eq!(first("banh m", &Weights::default()), Some("banh mi"));
        assert_eq!(first("banh m ", &Weights::default()), None);
    }

    #[test]
    fn two_kinds_asked_for_at_once_are_one_that_is_both() {
        let presets = table().presets.iter();
        let kinds = presets.map(|(category, tags)| Kind { category, tags });
        let kinds = kinds.collect::<Vec<_>>();
        let mut said_more = 0;
        for attribute in table().says_more.keys() {
            let attribute = Kind::from(attribute.as_str());
            for &wider in &kinds {
                let both = both(&[vec![attribute]], &[vec![wider]]).concat();
                said_more += both.len();
                for kind in both {
                    let terms = kind.terms().collect::<Vec<_>>();
                    assert!(wider.includes(kind), "{kind:?} is no {wider:?}");
                    assert!(attribute.terms().all(|term| terms.contains(&term)));
                }
            }
        }
        assert!(said_more > 10_000, "{said_more}");
        for &kind in &kinds {
            assert!(both(&[vec![kind]], &[vec![kind]]).is_empty(), "{kind:?}");
        }
    }

    #[test]
    fn a_listed_phrase_is_known_with_the_sign_for_and_as_with_the_word() {
        for (word, senses) in &table().sought {
            for language in senses.iter().flat_map(|sense| &sense.languages) {
                let said = said_by(&[language]);
                let parts = word.split(' ').collect::<Vec<_>>();
                for at in 1..parts.len().saturating_sub(1) {
                    if is_and(parts[at], &said) {
                        let mut parts = parts.clone();
                        parts[at] = "&";
                        let signed = search_key(&parts.join(" ")).expect("words");
                        assert!(table().sought.contains_key(&signed), "{word}: {signed}");
                    }
                }
            }
        }
        for (language, word) in [("en", "and"), ("de", "und"), ("ar", "و"), ("vi", "và")] {
            assert!(is_and(word, &said_by(&[language])), "{word}");
        }
        assert!(!is_and("and", &said_by(&["fr"])));
    }

    #[test]
    fn a_plural_asks_for_what_its_singular_asks_for() {
        for (language, one, many) in [
            ("en", "restroom", "restrooms"),
            ("en", "public toilet", "public toilets"),
            ("en", "bakery", "bakeries"),
            ("fr", "h\u{f4}pital", "h\u{f4}pitaux"),
            ("de", "museum", "museen"),
            ("es", "peluquer\u{ed}a", "peluquer\u{ed}as"),
            ("tr", "eczane", "eczaneler"),
        ] {
            let said = said_by(&[language]);
            let asked = wanted(one, &said).filter(|wanted| wanted.here);
            assert!(asked.is_some(), "{one}");
            assert_eq!(wanted(many, &said), asked, "{many}");
        }
        for typed in ["parkx", "restroom 5", "restroomies"] {
            assert_eq!(wanted(typed, &said_by(&["en"])), None, "{typed}");
        }
    }

    #[test]
    fn every_plural_of_a_phrase_reads_back_to_the_phrase() {
        let table = table();
        assert!(!table.endings.is_empty());
        for phrase in table.phrases.iter().step_by(29) {
            for changes in table.endings.values() {
                for (one, many) in changes {
                    let Some(stem) = phrase.key.strip_suffix(one.as_str()) else {
                        continue;
                    };
                    let last = phrase.key.rsplit(' ').next().unwrap_or_default();
                    if last.chars().count() < SHORTEST_WORD_WITH_AN_ENDING || last == one {
                        continue;
                    }
                    let plural = format!("{stem}{many}");
                    let read = singulars(&plural, changes);
                    let is_read =
                        plural == *phrase.key || read.iter().any(|one| *one == *phrase.key);
                    assert!(is_read, "{plural} is {read:?}, not {}", phrase.key);
                }
            }
        }
    }

    #[test]
    fn a_phrase_half_typed_is_not_taken_for_a_plural() {
        let table = table();
        for phrase in table.phrases.iter().step_by(29) {
            for language in &table.spoken[phrase.spoken] {
                let said = said_by(&[language]);
                for (at, _) in phrase.key.char_indices().skip(1) {
                    let (begun, rest) = phrase.key.split_at(at);
                    if !rest.starts_with(' ') && !begun.ends_with(' ') {
                        assert_eq!(of_one(begun, &said), None, "{begun} of {}", phrase.key);
                    }
                }
            }
        }
    }

    #[test]
    fn a_word_that_only_joins_does_not_say_that_a_place_follows() {
        for (query, linked) in [
            ("need a haircut", false),
            ("magasin de chaussettes", false),
            ("hotel à paris", false),
            ("hotel in paris", true),
            ("hotel cerca de paris", true),
            ("restaurace v praze", true),
            ("гостиница в москве", true),
        ] {
            let splits = splits(query);
            assert_eq!(splits.iter().any(|split| split.linked), linked, "{query}");
        }
    }

    #[test]
    fn a_kind_is_offered_only_in_words_that_ask_for_it() {
        for language in ["en", "fr", "de", "nl", "es", "ja"] {
            let said = said_by(&[language]);
            let kinds = table().presets.iter().zip(&table().own_titles);
            let (mut offered, mut all) = (0, 0);
            for ((category, tags), _) in kinds.filter(|(_, titles)| !titles.is_empty()) {
                let kind = Kind { category, tags };
                all += 1;
                let Some(text) = in_words(kind, &said, &[]) else {
                    continue;
                };
                offered += 1;
                let steps = wanted(text, &said).expect("a kind").steps;
                let asks = steps[0].iter().any(|told| told.includes(kind));
                assert!(asks, "{language} {text}: {kind:?}");
            }
            assert!(offered * 10 > all * 8, "{language}: {offered} of {all}");
        }
    }

    #[test]
    fn a_person_who_says_near_me_says_the_place_is_here() {
        for (text, here) in [
            ("sushi near me", true),
            ("sushi nearby open now", true),
            ("nearby sushi", true),
            ("sushi in der nähe", true),
            ("in der nähe von sushi", false),
            ("在我附近 药店", true),
            ("best sushi", false),
            ("nearest sushi", false),
        ] {
            let read = typed_whole(text).pop().expect("a word to read past");
            assert_eq!(read.here, here, "{text}");
        }
        assert_eq!(typed("best buy near me")[0].words, "best buy");
    }

    #[test]
    fn a_word_that_asks_about_a_place_is_read_past_only_where_its_language_is_said() {
        for (phrase, aside) in &table().asides.phrases {
            let Aside::About(languages) = aside else {
                continue;
            };
            for text in [format!("{phrase} quillby"), format!("quillby {phrase}")] {
                let there = languages.iter().map(String::as_str).collect::<Vec<_>>();
                let read = plainer(&text, &said_by(&there));
                assert!(
                    read.iter()
                        .any(|read| read.about && read.words == "quillby"),
                    "{text}"
                );
                let elsewhere = plainer(&text, &said_by(&["xx"]));
                assert!(elsewhere.iter().all(|read| !read.about), "{text}");
            }
        }
    }

    #[test]
    fn a_joining_word_that_opens_a_text_may_be_the_start_of_a_name() {
        for text in ["de do", "the wha", "la cas"] {
            assert!(typed(text).iter().all(|read| read.may_be_named), "{text}");
        }
        for (text, left) in [
            ("de goedkope pizza", "pizza"),
            ("starbucks near", "starbucks"),
        ] {
            let read = typed(text).pop().expect("a word to read past");
            assert_eq!(read.words, left, "{text}");
            assert!(!read.may_be_named, "{text}");
        }
    }

    #[test]
    fn a_joining_word_is_read_past_only_after_every_word_that_says_how() {
        let Asides { phrases, .. } = &table().asides;
        let joins = |aside: &Aside| *aside == Aside::Joins;
        let joining = phrases.iter().filter(|(_, aside)| joins(aside));
        for (word, _) in joining {
            let name = format!("quillby {word}");
            for (phrase, _) in phrases.iter().filter(|(_, aside)| !joins(aside)).step_by(7) {
                let text = format!("{phrase} {name}");
                if phrases.keys().any(|other| {
                    other != word
                        && name.ends_with(&format!(" {other}"))
                        && phrases[other] != Aside::Joins
                }) {
                    continue;
                }
                let first = typed(&text)
                    .into_iter()
                    .find(|read| !read.words.starts_with(phrase));
                assert_eq!(first.map(|read| read.words), Some(name.clone()), "{text}");
            }
        }
        let read = |text: &str| {
            typed_whole(text)
                .into_iter()
                .map(|read| read.words)
                .collect::<Vec<_>>()
        };
        assert_eq!(read("nearest c&a"), ["c a", "c"]);
        assert_eq!(read("c&a near me"), ["c a", "c"]);
    }

    #[test]
    fn reading_past_how_words_drops_whole_words_and_never_adds_letters() {
        let Asides { phrases, .. } = &table().asides;
        for (phrase, aside) in phrases {
            if *aside == Aside::Joins {
                continue;
            }
            for text in [format!("{phrase} sushi"), format!("sushi {phrase}")] {
                let left = typed_whole(&text).pop().expect("a word to read past");
                let left = left.words;
                assert!(left.contains("sushi"), "{text}: {left}");
                assert!(search_key(&text).is_some_and(|key| key.contains(&left)));
                assert_eq!(typed_whole(&left), [], "{text}: {left}");
            }
        }
    }

    #[test]
    fn a_word_that_names_a_kind_asks_for_it_first_and_for_no_group() {
        for (word, first, never) in [
            ("art gallery", "tourism gallery", "tourism museum"),
            (
                "swimming pool",
                "leisure swimming_pool",
                "leisure fitness_centre",
            ),
            ("dog park", "leisure dog_park", "leisure park"),
        ] {
            let steps = said_anywhere(word).expect("a kind").steps;
            assert!(steps[0].contains(&first.into()), "{word}: {steps:?}");
            assert!(!steps[0].contains(&never.into()), "{word}: {steps:?}");
        }
        assert!(
            said_anywhere("sport").is_some_and(|wanted| wanted.steps[0].len() > 1),
            "a word for a group still asks for all of it"
        );
    }

    #[test]
    fn a_coffee_house_is_any_cafe_after_those_that_say_so() {
        for word in ["coffee", "coffee shop", "Kaffee", "cafetería", "caffè"] {
            let steps = said_anywhere(word).expect("a kind").steps;
            assert!(steps[0].iter().any(|kind| kind.is_cuisine()), "{word}");
            assert!(
                steps
                    .iter()
                    .flatten()
                    .any(|kind| *kind == "amenity cafe".into()),
                "{word}"
            );
        }
    }

    #[test]
    fn a_stop_or_a_car_park_is_an_access_point_and_a_station_is_not() {
        assert!(is_access_point("highway:bus_stop"));
        assert!(is_access_point("amenity:parking"));
        assert!(!is_access_point("public_transport:station"));
        assert!(!is_access_point("shop:mall"));
    }

    #[test]
    fn pharmacy_words_name_pharmacies_in_each_language() {
        for word in ["pharmacy", "apotheek", "Apotheke"] {
            assert!(
                presets_for_word(word).contains(&"amenity pharmacy"),
                "{word}: {:?}",
                presets_for_word(word)
            );
        }
    }

    #[test]
    fn group_word_names_every_member() {
        let food = presets_for_word("food");
        assert!(food.contains(&"amenity restaurant"), "{food:?}");
        assert!(food.contains(&"amenity fast_food"), "{food:?}");
    }

    #[test]
    fn prefix_reaching_a_minimum_length_names_the_group() {
        assert_eq!(presets_for_prefix("phar"), vec!["amenity pharmacy"]);
        assert_eq!(presets_for_prefix("pha"), vec!["amenity pharmacy"]);
        assert_eq!(presets_for_word("phar"), Vec::<&str>::new());
        assert!(presets_for_prefix("groc").contains(&"shop supermarket"));
        assert_eq!(presets_for_prefix("gro"), Vec::<&str>::new());
    }

    #[test]
    fn word_without_a_minimum_length_matches_only_in_full() {
        assert_eq!(presets_for_prefix("restauran"), Vec::<&str>::new());
        assert!(presets_for_prefix("restaurant").contains(&"amenity restaurant"));
        assert!(presets_for_prefix("Restaurant").contains(&"amenity restaurant"));
    }

    #[test]
    fn name_words_outrank_wider_terms() {
        let coffee = presets_for_word("coffee");
        assert!(coffee.contains(&"amenity cafe"), "{coffee:?}");
        assert!(!coffee.contains(&"amenity restaurant"), "{coffee:?}");
        let park = presets_for_word("park");
        assert!(park.contains(&"leisure park"), "{park:?}");
        assert!(!park.contains(&"amenity parking"), "{park:?}");
        let pharmacy = presets_for_word("pharmacy");
        assert!(pharmacy.contains(&"amenity pharmacy"), "{pharmacy:?}");
        assert!(!pharmacy.contains(&"shop chemist"), "{pharmacy:?}");
    }

    #[test]
    fn search_terms_name_nothing() {
        assert_eq!(presets_for_word("drugstore"), vec!["shop chemist"]);
        assert_eq!(presets_for_word("chemist"), vec!["shop chemist"]);
        assert!(presets_for_word("apothecary").is_empty());
    }

    #[test]
    fn query_takes_whole_names_and_group_words_only() {
        assert_eq!(of_query("Pharmacy"), Some(vec!["amenity pharmacy".into()]));
        assert_eq!(of_query("phar"), None);
        assert_eq!(of_query("for"), None);
        let gas = of_query("gas station").expect("a kind");
        assert_eq!(
            gas.iter().map(|kind| kind.category).collect::<Vec<_>>(),
            presets_for_word("gas station")
        );
        assert_eq!(of_query(""), None);
        assert_eq!(of_query("zzzqqq"), None);
    }

    #[test]
    fn holds_matches_value_or_any_value_of_a_bare_key() {
        assert!(holds(&["amenity pharmacy"], "amenity:pharmacy"));
        assert!(!holds(&["amenity pharmacy"], "shop:chemist"));
        assert!(!holds(&["amenity pharmacy"], "amenity:pharmacy_counter"));
        assert!(holds(&["shop"], "shop:chemist"));
        assert!(!holds(&["shop"], "amenity:shop"));
        assert!(!holds(&[], "shop:chemist"));
    }

    #[test]
    fn every_word_asks_for_a_sense_of_its_own_language_or_country() {
        let table = table();
        for (word, senses) in &table.sought {
            for sense in senses {
                let first = sense.steps.iter().find(|step| !step.is_empty());
                let first = kinds(table, first.expect("a kind").iter().copied());
                for language in &sense.languages {
                    let said = Said {
                        country: Some(sense.country.clone()).filter(|code| !code.is_empty()),
                        languages: vec![language.clone()],
                        here: false,
                    };
                    let wanted = wanted(word, &said).expect("a sense");
                    assert!(wanted.here, "{word} {said:?}");
                    let in_steps = |kind: &Kind, steps: &[Vec<Kind>]| {
                        steps.iter().flatten().any(|step| step.includes(*kind))
                    };
                    let early = &wanted.steps[..wanted.steps.len().min(2)];
                    let own = search_key(word).and_then(|key| table.named.get(&key));
                    let own = kinds(table, own.into_iter().flatten().copied());
                    assert!(
                        first.iter().all(|kind| in_steps(kind, early))
                            && first
                                .iter()
                                .chain(&own)
                                .any(|kind| in_steps(kind, &early[..1])),
                        "{word} {said:?}: {:?} lacks {first:?}",
                        wanted.steps
                    );
                }
            }
        }
    }

    #[test]
    fn a_word_of_no_language_said_here_never_leads() {
        for (word, senses) in &table().sought {
            let wanted = wanted(word, &said_by(&["xx"])).filter(|wanted| wanted.here);
            assert_eq!(wanted, None, "{word}: {senses:?}");
        }
    }

    #[test]
    fn a_word_that_is_two_things_is_the_one_said_where_it_is_asked() {
        let first = |country: &str, language: &str| {
            let said = Said {
                country: Some(country.to_string()),
                languages: vec![language.to_string()],
                here: false,
            };
            wanted("torta", &said).expect("a sense").steps.remove(0)
        };
        assert_ne!(first("MX", "es"), first("IT", "it"));
        assert_eq!(first("IT", "it"), first("HU", "hu"));
    }

    #[test]
    fn every_kind_keeps_the_tags_that_set_it_apart_from_others_of_its_category() {
        let table = table();
        for (word, presets) in &table.strong {
            let kinds = of_query(word).expect("a kind");
            for &preset in presets {
                let (category, tags) = &table.presets[preset];
                let place = category.replacen(' ', ":", 1);
                assert!(
                    kinds.iter().any(|kind| kind.is_of(&place, tags)),
                    "a place with every tag of {category} {tags:?} is what {word} asks for"
                );
            }
            for kind in &kinds {
                let place = kind.category.replacen(' ', ":", 1);
                for left_out in 0..kind.tags.len() {
                    let mut stated = kind.tags.to_vec();
                    stated.remove(left_out);
                    assert!(!kind.is_of(&place, &stated), "{word}: {kind:?}");
                }
            }
        }
    }

    #[test]
    fn a_wider_kind_leaves_no_room_for_one_inside_it() {
        for word in table().strong.keys() {
            let kinds = of_query(word).expect("a kind");
            for kind in &kinds {
                assert!(
                    kinds
                        .iter()
                        .all(|other| other == kind || !other.includes(*kind)),
                    "{word}: {kinds:?}"
                );
            }
        }
    }

    #[test]
    fn a_place_is_of_a_kind_by_any_of_its_tags_and_not_only_the_first() {
        let railway = Kind::from("railway station");
        assert!(railway.is_of("public_transport:station", &["railway=station".into()]));
        assert!(railway.is_of("railway:station", &[]));
        assert!(!railway.is_of("public_transport:station", &[]));
        assert!(Kind::from("shop").is_of("shop:bakery", &[]));
        assert!(!Kind::from("shop").is_of("amenity:shop", &[]));
    }

    #[test]
    fn a_whole_word_beats_the_start_of_another() {
        let park = of_query("park").expect("park");
        assert!(park.contains(&"leisure park".into()));
        assert!(!park.contains(&"amenity parking".into()));
        assert_eq!(of_query("parking"), Some(vec!["amenity parking".into()]));
    }

    #[test]
    fn a_text_splits_into_what_and_where_at_every_word() {
        let split = |what: &str, place: &str, linked| Split {
            written: what.to_string(),
            what: what.to_string(),
            beside: format!("{}{place}", if linked { "in " } else { "" }),
            place: place.to_string(),
            linked,
        };
        let found = splits("best pizza in Georgetown");
        assert!(found.contains(&split("best pizza", "georgetown", true)));
        assert!(found.contains(&split("best", "pizza in georgetown", false)));
        assert!(splits("cheap hotels Springfield Illinois").contains(&split(
            "cheap hotels",
            "springfield illinois",
            false
        )));
        assert!(splits("Tilburg goedkope hotels").contains(&split(
            "goedkope hotels",
            "tilburg",
            false
        )));
        let found = splits("chick-fil-a capitol hill");
        let whole = |split: &Split| split.written == "chick fil a" && split.place == "capitol hill";
        assert!(found.iter().any(whole), "{found:?}");
        for words in [2, 9, 40, 128] {
            let long = vec!["b"; words].join(" ");
            assert_eq!(splits(&long).len(), 2 * (words - 1).min(8), "{words}");
        }
        assert!(splits("sushi").is_empty());
        assert!(splits("").is_empty());
    }

    #[test]
    fn a_place_is_looked_up_as_it_was_written_before_its_joining_words_are_dropped() {
        for (query, places) in [
            (
                "restaurants in de pijp",
                &["in de pijp", "de pijp", "pijp"][..],
            ),
            ("restaurants de pijp", &["de pijp", "pijp"]),
            ("restaurants pijp", &["pijp"]),
            ("restaurants", &[]),
        ] {
            let request = of_request(query, &said_anywhere).expect(query);
            let mut told = request.places();
            told.retain(|place| place != "in pijp");
            assert_eq!(told, places, "{query}");
        }
        for word in table().sought.keys().step_by(97) {
            let query = format!("restaurants {word}");
            for request in of_requests(&query, &said_anywhere) {
                let (places, place) = (request.places(), request.place);
                assert_eq!(places.last(), place.as_ref(), "{query}");
                assert!(places.is_sorted_by_key(|run| std::cmp::Reverse(run.len())));
            }
        }
    }

    #[test]
    fn an_ending_that_is_whole_is_not_read_as_half_of_a_longer_one() {
        for phrase in table().asides.phrases.keys() {
            let readings = typed(&format!("ulaanbaatar hotels {phrase}"));
            let (half, whole) = readings
                .iter()
                .filter(|reading| !reading.joined)
                .partition::<Vec<_>, _>(|reading| reading.half_typed);
            if let Some((half, whole)) = half.first().zip(whole.first()) {
                assert!(half.words.len() < whole.words.len(), "{readings:?}");
            }
        }
        let readings = typed("ulaanbaatar hotels near me");
        let plain = readings.last().expect("near me is read past");
        assert_eq!(plain.words, "ulaanbaatar hotels");
        assert!(plain.here && !plain.half_typed, "{readings:?}");
    }

    #[test]
    fn a_name_is_the_same_with_and_without_the_words_that_only_join() {
        let same = |a: &str, b: &str| without_joining_words(a) == without_joining_words(b);
        assert!(same("De Boerenschuur", "boerenschuur"));
        assert!(!same("Supermarkt de Boerenschuur", "boerenschuur"));
        for word in connectors().keys() {
            assert!(
                same(&format!("{word} boerenschuur"), "boerenschuur"),
                "{word}"
            );
            assert!(
                without_joining_words(word).is_some_and(|own| !own.is_empty()),
                "{word}"
            );
        }
        assert_eq!(without_joining_words(" "), None);
    }

    #[test]
    fn a_word_of_any_listed_phrase_is_told_from_a_name() {
        for phrase in table().sought.keys().step_by(97) {
            assert!(!is_in_no_phrase(phrase), "{phrase}");
            assert!(!is_in_no_phrase(&format!("{phrase} xqzvort")), "{phrase}");
        }
        assert!(is_in_no_phrase("xqzvort"));
        assert!(is_in_no_phrase("bethesda"));
    }

    #[test]
    fn a_split_keeps_the_words_of_both_sides_in_their_order() {
        let words = table().sought.keys().take(3000).collect::<Vec<_>>();
        for beside in words.windows(2) {
            let query = format!("{} {}", beside[0], beside[1]);
            let tokens = query.split_whitespace().collect::<Vec<_>>();
            let found = splits(&query);
            assert!(found.len() <= 2 * tokens.len(), "{query}");
            for split in found {
                for side in [&split.written, &split.what, &split.place] {
                    let side = side.split_whitespace().collect::<Vec<_>>();
                    assert!(
                        tokens.windows(side.len()).any(|window| window == side),
                        "{query}: {side:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_request_splits_the_kind_from_the_place() {
        let request = |query: &str| of_request(query, &said_anywhere).map(|request| request.place);
        assert_eq!(request("pharmacy"), Some(None));
        assert_eq!(
            request("pharmacy amsterdam"),
            Some(Some("amsterdam".to_string()))
        );
        assert_eq!(
            request("amsterdam pharmacy"),
            Some(Some("amsterdam".to_string()))
        );
        assert_eq!(
            request("hotel near pike place"),
            Some(Some("pike place".to_string()))
        );
        assert_eq!(
            request("apotheek in de buurt van dam"),
            Some(Some("dam".to_string()))
        );
        assert_eq!(request("pharmacy near me"), Some(None));
        assert_eq!(request("best pharmacy"), Some(Some("best".to_string())));
        assert_eq!(request("pharmacy best"), Some(Some("best".to_string())));
        assert_eq!(request("emergency vet"), Some(None));
        assert_eq!(request("takeaway near dam"), Some(Some("dam".to_string())));
        assert_eq!(request("takeaway"), Some(None));
        assert_eq!(request("starbucks seattle"), None);
    }

    #[test]
    fn a_category_is_titled_in_the_language_asked() {
        assert_eq!(title("amenity cafe", "de"), Some("Café"));
        assert_eq!(title("shop bakery", "fr"), Some("Boulangerie"));
        assert_eq!(title("shop bakery", "fr-CA"), Some("Boulangerie"));
        assert_eq!(title("shop bakery", "xx"), None);
        assert_eq!(title("no such", "en"), None);
    }

    #[test]
    fn a_kind_word_is_said_in_the_languages_that_name_the_kind_with_it() {
        for (word, languages, here) in [
            ("tori", ["fi", "sv"], true),
            ("tori", ["it", "en"], false),
            ("mont", ["fr", "en"], true),
            ("mont", ["en", "es"], false),
            ("Bar", ["en", "es"], true),
            ("pharmacie", ["fr-CA", "en"], true),
            ("tori", ["FI", "sv"], true),
            ("pharmacie", ["FR-CA", "en"], true),
        ] {
            let wanted = wanted(word, &said_by(&languages)).expect("a kind");
            assert_eq!(wanted.here, here, "{word} {languages:?}");
        }
        assert_eq!(wanted("no such word", &said_by(&["en"])), None);
    }

    #[test]
    fn the_compressed_catalogs_are_current() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("catalog");
        for (catalog, compressed) in [
            ("categories.json", "categories.json.zst"),
            ("licences.json", "licences.json.zst"),
            ("upstream/geofabrik-outlines.json", "outlines.json.zst"),
        ] {
            let text = std::fs::read(root.join(catalog)).expect("catalog");
            let path = root.join(compressed);
            if std::env::var_os("OG_UPDATE_CONTRACT").is_some() {
                let compressed = zstd::encode_all(&text[..], 19).expect("compress");
                std::fs::write(&path, &compressed).expect("write");
            }
            let current = std::fs::read(&path).unwrap_or_default();
            assert!(
                zstd::decode_all(&current[..]).is_ok_and(|current| current == text),
                "{} is stale; run OG_UPDATE_CONTRACT=1 cargo test the_compressed_catalogs_are_current",
                path.display()
            );
        }
    }
}
