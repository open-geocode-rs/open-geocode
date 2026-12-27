use std::{collections::HashSet, sync::LazyLock};

use super::test_corpus::{
    address_record, corpus, geocode, hit_ids, street_at, top_ids, write_located,
};
use super::*;
use crate::{
    parse::lattice::{ABBREVIATIONS_OFF, Tokens},
    test_support::TempDir,
    util::random::SplitMix64,
};

const SEED: u64 = 195;
const NAMES_PER_SCRIPT: usize = 2;
const CUT_NAMES_PER_SCRIPT: usize = 200;
const JOINERS: [char; 7] = ['-', '.', '/', '\'', '\u{2019}', '\u{2011}', '\u{2013}'];
const SCRIPTS: [&str; 5] = [
    "abcdefghiklmnoprstuvz",
    "абвгдезиклмнопрстуцш",
    "αβγδεζηικλμνοπρστυφω",
    "აბგდევზთიკლმნოპრსტუ",
    "ابتجحدرسصطعفقكلمن",
];

struct Named {
    id: String,
    way: String,
    street: String,
    number: String,
}

fn word(random: &mut SplitMix64, letters: &[char], shortest: usize, longest: usize) -> String {
    (0..shortest + random.below(longest - shortest + 1))
        .map(|_| letters[random.below(letters.len())])
        .collect()
}

fn joined(random: &mut SplitMix64, letters: &[char]) -> String {
    let mut text = word(random, letters, 1, 4);
    for _ in 0..=random.below(2) {
        text.push(JOINERS[random.below(JOINERS.len())]);
        text.push_str(&word(random, letters, 1, 6));
    }
    text
}

fn names(per_script: usize) -> Vec<Named> {
    let mut random = SplitMix64(SEED);
    let mut names = Vec::new();
    for script in SCRIPTS {
        let letters = script.chars().collect::<Vec<_>>();
        for _ in 0..per_script {
            let mut words = [
                joined(&mut random, &letters),
                word(&mut random, &letters, 7, 10),
            ];
            if random.coin() {
                words.reverse();
            }
            let at = names.len();
            names.push(Named {
                id: format!("osm:node:{}", 50_000 + at),
                way: format!("osm:way:{}", 60_000 + at),
                street: words.join(" "),
                number: (11 + at).to_string(),
            });
        }
    }
    names
}

static NAMES: LazyLock<Vec<Named>> = LazyLock::new(|| names(NAMES_PER_SCRIPT));

static PUNCTUATED: LazyLock<TempDir> = LazyLock::new(|| {
    corpus("search-punctuated", |writer| {
        for (at, name) in NAMES.iter().enumerate() {
            let point = [at as f64 * 0.1, 45.0];
            let record = address_record(&name.id, &name.number, &name.street, None, None);
            write_located(writer, record, point, None);
            writer
                .add(&street_at(&name.way, &name.street, point).into(), None)
                .expect("street");
        }
    })
});

fn respelt(text: &str) -> Vec<String> {
    let swapped = JOINERS.iter().copied().chain([' ']).map(|joiner| {
        text.chars()
            .map(|character| {
                if JOINERS.contains(&character) {
                    joiner
                } else {
                    character
                }
            })
            .collect::<String>()
    });
    std::iter::once(text.to_string()).chain(swapped).collect()
}

#[test]
fn a_name_is_cut_into_the_same_words_however_it_is_punctuated() {
    for name in names(CUT_NAMES_PER_SCRIPT) {
        let stored = search_key(&name.street).expect("a key");
        for text in respelt(&name.street) {
            assert_eq!(
                search_key(&text).as_deref(),
                Some(stored.as_str()),
                "{text}"
            );
            assert_eq!(Tokens::new(&text).words.join(" "), stored, "{text}");
        }
    }
}

#[test]
fn a_stored_street_is_found_however_its_punctuation_is_written() {
    let searcher = TextSearcher::open(&*PUNCTUATED).expect("searcher");
    for name in &*NAMES {
        let field = |street: &str| {
            let address = format!("{street} {}", name.number);
            geocode(&searcher, &address, None, None)
        };
        let answer = field(&name.street);
        assert!(answer.is_some(), "{}", name.street);
        for street in respelt(&name.street) {
            for query in [
                format!("{street} {}", name.number),
                format!("{} {street}", name.number),
            ] {
                assert_eq!(
                    top_ids(&searcher, &query).first(),
                    Some(&name.id),
                    "{query}"
                );
            }
            assert_eq!(field(&street), answer, "{street}");
            let hits = searcher
                .search(&TextSearchOptions {
                    layer: Some(Layer::Street.as_str().to_string()),
                    ..TextSearchOptions::new(street.as_str(), 5)
                })
                .expect("search");
            assert_eq!(hit_ids(&hits).first(), Some(&name.way.as_str()), "{street}");
        }
    }
}

const TWINS: usize = 12;

struct Twin {
    abbreviated: String,
    full: String,
}

static TWIN_NAMES: LazyLock<Vec<Twin>> = LazyLock::new(|| {
    let mut random = SplitMix64(SEED);
    let letters = SCRIPTS[0].chars().collect::<Vec<_>>();
    let mut pairs = crate::parse::lattice::abbreviations_written_apart();
    random.shuffle(&mut pairs);
    pairs
        .into_iter()
        .take(TWINS)
        .map(|(short, full)| {
            let name = word(&mut random, &letters, 7, 10);
            Twin {
                abbreviated: format!("{} {name}", short.replace(' ', "-")),
                full: format!("{full} {name}"),
            }
        })
        .collect()
});

static TWIN_STREETS: LazyLock<TempDir> = LazyLock::new(|| {
    corpus("search-abbreviated-twins", |writer| {
        for (at, twin) in TWIN_NAMES.iter().enumerate() {
            let lon = at as f64 * 0.1;
            let mut add = |id: usize, street: &str, lon: f64| {
                let record = address_record(&format!("osm:node:{id}"), "7", street, None, None);
                write_located(writer, record, [lon, 45.0], None);
            };
            add(70_000 + at, &twin.full, lon);
            if at % 2 == 0 {
                add(80_000 + at, &twin.abbreviated, lon + 0.05);
            }
        }
    })
});

#[test]
fn a_listed_abbreviation_adds_answers_and_takes_none_away() {
    let searcher = TextSearcher::open(&*TWIN_STREETS).expect("searcher");
    let ask = |query: &str, off: bool| {
        ABBREVIATIONS_OFF.set(off);
        let hits = searcher
            .search(&TextSearchOptions::new(query, 20))
            .expect("search");
        ABBREVIATIONS_OFF.set(false);
        hits.into_iter()
            .filter(|hit| !hit.fallback)
            .map(|hit| hit.record.id)
            .collect::<Vec<_>>()
    };
    let mut added = 0;
    for (at, twin) in TWIN_NAMES.iter().enumerate() {
        for query in [
            format!("{} 7", twin.abbreviated),
            format!("{} 7", twin.full),
        ] {
            let without = ask(&query, true);
            let with = ask(&query, false);
            let held = with.iter().collect::<HashSet<_>>();
            assert!(
                without.iter().all(|id| held.contains(id)),
                "{query}: {without:?} {with:?}"
            );
            added += usize::from(with.len() > without.len());
        }
        let stored = if at % 2 == 0 { 80_000 } else { 70_000 } + at;
        assert_eq!(
            ask(&format!("{} 7", twin.abbreviated), false).first(),
            Some(&format!("osm:node:{stored}")),
            "{}",
            twin.abbreviated
        );
    }
    assert!(added > 0);
}
