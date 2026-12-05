use std::borrow::Cow;

pub(crate) const STREET_TYPE_ABBREVIATIONS: &[(&str, &str)] = &[
    ("ave", "avenue"),
    ("av", "avenue"),
    ("blvd", "boulevard"),
    ("cir", "circle"),
    ("ct", "court"),
    ("crt", "court"),
    ("cres", "crescent"),
    ("gdns", "gardens"),
    ("grv", "grove"),
    ("hts", "heights"),
    ("dr", "drive"),
    ("hwy", "highway"),
    ("ln", "lane"),
    ("pkwy", "parkway"),
    ("pl", "place"),
    ("rd", "road"),
    ("sq", "square"),
    ("st", "street"),
    ("ter", "terrace"),
    ("terr", "terrace"),
    ("trl", "trail"),
    ("tr", "trail"),
    ("wy", "way"),
];

pub(crate) fn expand_address_abbreviations(value: &str) -> String {
    let mut words = Vec::<Cow<'_, str>>::new();
    let mut previous: Option<&str> = None;
    let mut last_word: Option<&str> = None;
    for token in value.split_whitespace() {
        let replacement = match token {
            "st" if previous.is_none_or(is_numeric_token) => None,
            _ => STREET_TYPE_ABBREVIATIONS
                .iter()
                .find(|(abbreviation, _)| *abbreviation == token)
                .map(|(_, word)| *word)
                .or_else(|| {
                    last_word
                        .is_some_and(is_street_type)
                        .then(|| direction_word(token))
                        .flatten()
                }),
        };
        let word = replacement.unwrap_or(token);
        if is_street_type(word)
            && let Some(ordinal) = words.last().and_then(|last| ordinal_number(last))
        {
            words.pop();
            let tens = (ordinal < 10)
                .then(|| words.last().and_then(|last| tens_number(last)))
                .flatten();
            if tens.is_some() {
                words.pop();
            }
            words.push(numbered_ordinal(tens.unwrap_or(0) + ordinal).into());
        }
        words.push(word.into());
        previous = Some(token);
        last_word = Some(word);
    }
    words.join(" ")
}

fn ordinal_number(word: &str) -> Option<u32> {
    Some(match word {
        "first" => 1,
        "second" => 2,
        "third" => 3,
        "fourth" => 4,
        "fifth" => 5,
        "sixth" => 6,
        "seventh" => 7,
        "eighth" => 8,
        "ninth" => 9,
        "tenth" => 10,
        "eleventh" => 11,
        "twelfth" => 12,
        "thirteenth" => 13,
        "fourteenth" => 14,
        "fifteenth" => 15,
        "sixteenth" => 16,
        "seventeenth" => 17,
        "eighteenth" => 18,
        "nineteenth" => 19,
        "twentieth" => 20,
        "thirtieth" => 30,
        "fortieth" => 40,
        "fiftieth" => 50,
        "sixtieth" => 60,
        "seventieth" => 70,
        "eightieth" => 80,
        "ninetieth" => 90,
        _ => return None,
    })
}

fn tens_number(word: &str) -> Option<u32> {
    Some(match word {
        "twenty" => 20,
        "thirty" => 30,
        "forty" => 40,
        "fifty" => 50,
        "sixty" => 60,
        "seventy" => 70,
        "eighty" => 80,
        "ninety" => 90,
        _ => return None,
    })
}

fn numbered_ordinal(number: u32) -> String {
    let suffix = match (number % 100, number % 10) {
        (11..=13, _) => "th",
        (_, 1) => "st",
        (_, 2) => "nd",
        (_, 3) => "rd",
        _ => "th",
    };
    format!("{number}{suffix}")
}

pub(crate) fn expand_final_direction(words: &mut [String]) {
    if let Some(last) = words.last_mut()
        && let Some(direction) = direction_word(last)
    {
        *last = direction.to_string();
    }
}

pub(crate) fn direction_word(abbreviation: &str) -> Option<&'static str> {
    Some(match abbreviation {
        "e" => "east",
        "n" => "north",
        "s" => "south",
        "w" => "west",
        "ne" => "northeast",
        "nw" => "northwest",
        "se" => "southeast",
        "sw" => "southwest",
        _ => return None,
    })
}

pub(crate) fn is_street_type(word: &str) -> bool {
    matches!(
        word,
        "avenue"
            | "boulevard"
            | "circle"
            | "close"
            | "court"
            | "crescent"
            | "crossing"
            | "drive"
            | "esplanade"
            | "gardens"
            | "gate"
            | "grove"
            | "heights"
            | "highway"
            | "hill"
            | "lane"
            | "line"
            | "mews"
            | "parkway"
            | "path"
            | "place"
            | "promenade"
            | "quay"
            | "ridge"
            | "road"
            | "row"
            | "square"
            | "street"
            | "terrace"
            | "trail"
            | "walk"
            | "way"
    )
}

pub(crate) fn is_numeric_token(token: &str) -> bool {
    token.chars().all(|character| character.is_ascii_digit())
}
