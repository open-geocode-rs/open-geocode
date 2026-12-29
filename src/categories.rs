use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::OnceLock,
};

use serde::{Deserialize, de::IgnoredAny};

use crate::util::fold::search_key;

#[derive(Deserialize)]
struct Catalog {
    presets: Vec<(String, String, Vec<usize>)>,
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

struct Table {
    categories: Vec<String>,
    strong: HashMap<String, Box<[usize]>>,
    named: HashMap<String, Box<[usize]>>,
    strong_sorted: Box<[String]>,
    name_words: HashMap<String, Box<[usize]>>,
    prefixed: Vec<Prefixed>,
    languages: HashMap<String, BTreeSet<String>>,
    titles: HashMap<String, BTreeMap<String, String>>,
}

struct Prefixed {
    word: String,
    min_chars: usize,
    categories: Box<[usize]>,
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
    let categories: Vec<String> = catalog
        .presets
        .iter()
        .map(|(_, category, _)| category.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let position = |category: &str| {
        categories
            .binary_search_by(|known| known.as_str().cmp(category))
            .expect("every preset category is in the list")
    };
    let of_preset: Vec<usize> = catalog
        .presets
        .iter()
        .map(|(_, category, _)| position(category))
        .collect();
    let mut members = vec![BTreeSet::new(); catalog.groups.len()];
    for (preset, (_, _, groups)) in catalog.presets.iter().enumerate() {
        for &group in groups {
            members[group].insert(of_preset[preset]);
        }
    }

    let mut strong = HashMap::<String, BTreeSet<usize>>::new();
    let mut named = HashMap::<String, BTreeSet<usize>>::new();
    let mut name_words = HashMap::<String, BTreeSet<usize>>::new();
    let add = |table: &mut HashMap<String, BTreeSet<usize>>, key: &str, presets: &[usize]| {
        table
            .entry(key.to_string())
            .or_default()
            .extend(presets.iter().map(|&preset| of_preset[preset]));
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
                    categories: members.iter().copied().collect(),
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
    for ((id, category, _), named) in catalog.presets.iter().zip(&catalog.titles) {
        let own = id.replace('/', " ") == *category;
        if own || !titles.contains_key(category) {
            titles.insert(category.clone(), named.clone());
        }
    }
    let mut languages = HashMap::<String, BTreeSet<String>>::new();
    for (word, spoken) in &catalog.languages {
        if let Some(key) = search_key(word) {
            languages
                .entry(key)
                .or_default()
                .extend(spoken.iter().cloned());
        }
    }
    let mut strong_sorted = strong.keys().cloned().collect::<Vec<_>>();
    strong_sorted.sort_unstable();
    Table {
        categories,
        strong_sorted: strong_sorted.into_boxed_slice(),
        strong: frozen(strong),
        named: frozen(named),
        name_words: frozen(name_words),
        prefixed,
        languages,
        titles,
    }
}

pub fn said_in(query: &str, languages: &[&str]) -> bool {
    let Some(key) = search_key(query) else {
        return false;
    };
    table().languages.get(&key).is_some_and(|spoken| {
        languages.iter().any(|language| {
            language
                .split(['-', '_', '@'])
                .next()
                .is_some_and(|base| spoken.contains(&base.to_ascii_lowercase()))
        })
    })
}

pub fn title(category: &str, language: &str) -> Option<&'static str> {
    let named = table().titles.get(category)?;
    named
        .get(language)
        .or_else(|| named.get(language.split('-').next()?))
        .map(String::as_str)
}

pub fn presets_for_word(word: &str) -> Vec<&'static str> {
    search_key(word).map_or_else(Vec::new, |key| for_key(&key, false))
}

pub fn presets_for_prefix(prefix: &str) -> Vec<&'static str> {
    search_key(prefix).map_or_else(Vec::new, |key| for_key(&key, true))
}

pub fn of_query(query: &str) -> Option<Vec<&'static str>> {
    let table = table();
    let key = search_key(query)?;
    let found = names(table, table.strong.get(&key).into_iter().flatten().copied());
    (!found.is_empty()).then_some(found)
}

pub fn named_by(query: &str) -> Vec<&'static str> {
    let table = table();
    search_key(query).map_or_else(Vec::new, |key| {
        names(table, table.named.get(&key).into_iter().flatten().copied())
    })
}

#[derive(Debug, PartialEq, Eq)]
pub struct Request {
    pub kind: String,
    pub categories: Vec<&'static str>,
    pub place: Option<String>,
    pub whole: bool,
}

pub fn of_request(query: &str) -> Option<Request> {
    of_request_with(query, of_query)
}

pub fn of_request_with(
    query: &str,
    kind: impl Fn(&str) -> Option<Vec<&'static str>>,
) -> Option<Request> {
    let key = search_key(query)?;
    if let Some(categories) = kind(&key) {
        return Some(Request {
            kind: key,
            categories,
            place: None,
            whole: true,
        });
    }
    let tokens = key.split_whitespace().collect::<Vec<_>>();
    for size in (1..tokens.len()).rev() {
        let splits = [
            (&tokens[..size], &tokens[size..]),
            (
                &tokens[tokens.len() - size..],
                &tokens[..tokens.len() - size],
            ),
        ];
        for (words, rest) in splits {
            let words = words.join(" ");
            if words.chars().count() < crate::util::text::MIN_TYPO_CHARS {
                continue;
            }
            let Some(categories) = kind(&words) else {
                continue;
            };
            let place = without_connectors(rest);
            return Some(Request {
                kind: words,
                categories,
                place: (!place.is_empty()).then(|| place.join(" ")),
                whole: false,
            });
        }
    }
    None
}

fn without_connectors<'a>(mut words: &'a [&'a str]) -> &'a [&'a str] {
    let connectors = connectors();
    let longest = connectors
        .iter()
        .map(|connector| connector.split(' ').count())
        .max();
    let longest = longest.unwrap_or(0);
    let mut cut = true;
    while cut {
        cut = false;
        for size in (1..=longest.min(words.len())).rev() {
            if connectors.contains(&words[..size].join(" ")) {
                words = &words[size..];
                cut = true;
                break;
            }
            if connectors.contains(&words[words.len() - size..].join(" ")) {
                words = &words[..words.len() - size];
                cut = true;
                break;
            }
        }
    }
    words
}

fn connectors() -> &'static HashSet<String> {
    static CONNECTORS: OnceLock<HashSet<String>> = OnceLock::new();
    CONNECTORS.get_or_init(|| {
        include_str!("parse/lattice/data/near.txt")
            .lines()
            .filter(|line| !line.starts_with('#'))
            .flat_map(|line| line.split('|'))
            .filter_map(search_key)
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

const ACCESS_POINTS: [&str; 9] = [
    "amenity:bicycle_parking",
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
            .flat_map(|entry| entry.categories.iter().copied())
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

fn names(table: &'static Table, indexes: impl Iterator<Item = usize>) -> Vec<&'static str> {
    indexes
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|index| table.categories[index].as_str())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_kind_name_names_no_more_kinds_than_the_group_word_it_also_is() {
        for word in ["supermarkt", "ziekenhuis", "hospital", "coffee"] {
            let narrow = named_by(word);
            let wide = of_query(word).unwrap_or_default();
            assert!(narrow.iter().all(|kind| wide.contains(kind)), "{word}");
        }
        assert!(named_by("hospital").contains(&"amenity hospital"));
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
        assert_eq!(of_query("Pharmacy"), Some(vec!["amenity pharmacy"]));
        assert_eq!(of_query("phar"), None);
        assert_eq!(of_query("for"), None);
        assert_eq!(
            of_query("gas station"),
            Some(presets_for_word("gas station"))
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
    fn a_whole_word_beats_the_start_of_another() {
        let park = of_query("park").expect("park");
        assert!(park.contains(&"leisure park"));
        assert!(!park.contains(&"amenity parking"));
        assert_eq!(of_query("parking"), Some(vec!["amenity parking"]));
    }

    #[test]
    fn a_request_splits_the_kind_from_the_place() {
        let request = |query: &str| of_request(query).map(|request| request.place);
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
        assert!(said_in("tori", &["fi"]));
        assert!(!said_in("tori", &["it", "en"]));
        assert!(said_in("mont", &["fr"]));
        assert!(!said_in("mont", &["en"]));
        assert!(said_in("Bar", &["en"]));
        assert!(said_in("pharmacie", &["fr-CA"]));
        assert!(said_in("tori", &["FI"]));
        assert!(said_in("pharmacie", &["FR-CA"]));
        assert!(!said_in("no such word", &["en"]));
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
