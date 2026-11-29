use std::sync::OnceLock;

use super::{
    Tokens,
    dictionary::{Dictionaries, Field},
    dictionary_key, is_unspaced,
};

const MARKERS: &str = include_str!("data/glue_markers.txt");
const ADMIN_TYPES: &str = include_str!("data/admin_types.txt");
const MAX_NAME_CHARS: usize = 10;
const MIN_NAME_CHARS: usize = 2;
const NAME_FIELDS: [Field; 4] = [
    Field::Country,
    Field::Region,
    Field::Locality,
    Field::Street,
];

#[derive(Default)]
struct Markers {
    own: Vec<Vec<char>>,
    ends: Vec<Vec<char>>,
    begins: Vec<Vec<char>>,
}

fn markers() -> &'static Markers {
    static MARKERS_BY_KIND: OnceLock<Markers> = OnceLock::new();
    MARKERS_BY_KIND.get_or_init(|| {
        let mut markers = Markers::default();
        let lines = MARKERS.lines().map(|line| (line, true)).chain(
            ADMIN_TYPES
                .lines()
                .map(|line| (line.split('\t').next().unwrap_or(line), false)),
        );
        for (line, bare) in lines {
            let line = line.trim();
            if line.starts_with('#') || !line.chars().any(is_unspaced) {
                continue;
            }
            let (list, phrase) = match (line.strip_prefix('-'), line.strip_suffix('-')) {
                (Some(phrase), _) => (&mut markers.ends, phrase),
                (_, Some(phrase)) => (&mut markers.begins, phrase),
                _ if bare => (&mut markers.own, line),
                _ => continue,
            };
            let phrase = phrase.chars().collect::<Vec<_>>();
            if !phrase.is_empty() && !list.contains(&phrase) {
                list.push(phrase);
            }
        }
        for list in [&mut markers.own, &mut markers.ends, &mut markers.begins] {
            list.sort_by_key(|phrase| std::cmp::Reverse(phrase.len()));
        }
        markers
    })
}

fn starts(list: &[Vec<char>], text: &[char]) -> Option<usize> {
    list.iter()
        .find(|phrase| text.starts_with(phrase))
        .map(Vec::len)
}

fn name(text: &[char], dictionaries: &Dictionaries) -> Option<usize> {
    (MIN_NAME_CHARS..=MAX_NAME_CHARS.min(text.len()))
        .rev()
        .find(|len| {
            dictionary_key(&text[..*len].iter().collect::<String>()).is_some_and(|key| {
                NAME_FIELDS
                    .iter()
                    .any(|field| dictionaries.contains(*field, &key))
            })
        })
}

fn cut_run(text: &[char], dictionaries: &Dictionaries, parts: &mut Vec<String>) {
    let markers = markers();
    let mut open = String::new();
    let mut at = 0;
    while at < text.len() {
        let rest = &text[at..];
        let (len, begins) = if let Some(len) = starts(&markers.own, rest) {
            (len, false)
        } else if let Some(len) = starts(&markers.begins, rest) {
            (len, true)
        } else if let Some(len) = name(rest, dictionaries) {
            (len, false)
        } else {
            open.push(text[at]);
            at += 1;
            let chars = open.chars().collect::<Vec<_>>();
            let ended = markers
                .ends
                .iter()
                .any(|phrase| chars.len() > phrase.len() && chars.ends_with(phrase));
            if ended {
                parts.push(std::mem::take(&mut open));
            }
            continue;
        };
        if !open.is_empty() {
            parts.push(std::mem::take(&mut open));
        }
        let part = rest[..len].iter().collect::<String>();
        if begins {
            open = part;
        } else {
            parts.push(part);
        }
        at += len;
    }
    if !open.is_empty() {
        parts.push(open);
    }
}

pub(super) fn cut(tokens: &Tokens, dictionaries: &Dictionaries) -> Tokens {
    let mut cut = Tokens::default();
    for (index, word) in tokens.words.iter().enumerate() {
        if !word.chars().any(is_unspaced) {
            cut.words.push(word.clone());
            cut.breaks.push(tokens.breaks[index]);
            cut.joiners.push(tokens.joiners[index]);
            continue;
        }
        let mut parts = Vec::new();
        let mut run = Vec::new();
        let mut other = String::new();
        for character in word.chars() {
            if is_unspaced(character) {
                if !other.is_empty() {
                    parts.push(std::mem::take(&mut other));
                }
                run.push(character);
            } else {
                if !run.is_empty() {
                    cut_run(&run, dictionaries, &mut parts);
                    run.clear();
                }
                other.push(character);
            }
        }
        if !run.is_empty() {
            cut_run(&run, dictionaries, &mut parts);
        }
        if !other.is_empty() {
            parts.push(other);
        }
        for (part, text) in parts.into_iter().enumerate() {
            cut.words.push(text);
            cut.breaks.push(part == 0 && tokens.breaks[index]);
            cut.joiners
                .push(tokens.joiners[index].filter(|_| part == 0));
        }
    }
    cut
}
