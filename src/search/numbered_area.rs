use std::sync::LazyLock;

use regex::Regex;

use crate::parse::lattice::is_unspaced;

const MARKERS: &str = include_str!("../parse/lattice/data/numbered_area_markers.txt");

static NUMBERED: LazyLock<Regex> = LazyLock::new(|| {
    let markers = MARKERS
        .lines()
        .map(regex::escape)
        .collect::<Vec<_>>()
        .join("|");
    Regex::new(&format!(
        "([0-9０-９]{{1,2}}|[〇一二三四五六七八九十]{{1,3}})({markers})"
    ))
    .expect("valid numbered area pattern")
});
const NUMERALS: &str = "〇一二三四五六七八九";
const MAX_MIXED_ORDINALS: usize = 3;

fn ordinal(value: &str) -> Option<u32> {
    if let Some(digits) = value
        .chars()
        .map(|c| {
            c.to_digit(10)
                .or_else(|| ((c as u32).checked_sub('０' as u32)).filter(|d| *d < 10))
        })
        .collect::<Option<Vec<_>>>()
    {
        let result = digits.into_iter().fold(0, |sum, digit| sum * 10 + digit);
        return (result > 0).then_some(result);
    }
    let digit = |c| NUMERALS.chars().position(|n| n == c).map(|n| n as u32);
    let one = |s: &str| {
        let mut chars = s.chars();
        let n = digit(chars.next()?)?;
        chars.next().is_none().then_some(n)
    };
    let result = if let Some((tens, units)) = value.split_once('十') {
        let tens = if tens.is_empty() { 1 } else { one(tens)? };
        let units = if units.is_empty() { 0 } else { one(units)? };
        tens * 10 + units
    } else {
        one(value)?
    };
    (result > 0).then_some(result)
}

fn in_numerals(value: u32) -> Option<String> {
    let digit = |n: u32| NUMERALS.chars().nth(n as usize);
    match value {
        1..=9 => digit(value).map(String::from),
        10..=99 => {
            let mut written = String::new();
            if value >= 20 {
                written.push(digit(value / 10)?);
            }
            written.push('十');
            if !value.is_multiple_of(10) {
                written.push(digit(value % 10)?);
            }
            Some(written)
        }
        _ => None,
    }
}

pub(super) fn first_marker() -> &'static str {
    MARKERS.lines().next().unwrap_or_default()
}

pub(super) fn starts_with_marker(text: &str) -> bool {
    MARKERS.lines().any(|marker| text.starts_with(marker))
}

pub(super) fn in_digits(text: &str) -> String {
    respell(text, |_| false)
}

pub(super) fn respellings(word: &str) -> Vec<String> {
    let mut found = spellings(word);
    let name = word.trim_end_matches(|c: char| c.is_ascii_digit());
    let number = &word[name.len()..];
    if (1..=2).contains(&number.len())
        && !number.starts_with('0')
        && name.ends_with(is_unspaced)
        && !name.ends_with(|c: char| NUMERALS.contains(c))
    {
        for spelling in spellings(&format!("{word}{}", first_marker())) {
            if !found.contains(&spelling) {
                found.push(spelling);
            }
        }
    }
    found.remove(0);
    found
}

fn respell(text: &str, numerals: impl Fn(usize) -> bool) -> String {
    let mut spelled = String::new();
    let mut at = 0;
    for (index, parts) in NUMBERED.captures_iter(text).enumerate() {
        let (Some(number), Some(marker)) = (parts.get(1), parts.get(2)) else {
            continue;
        };
        let continues = text[..number.start()].ends_with(|c: char| {
            c.is_numeric() || "〇零一二三四五六七八九十百千万億兆壱弐参拾".contains(c)
        });
        let value = ordinal(number.as_str()).filter(|_| !continues);
        let respelled = match (value, numerals(index)) {
            (Some(value), true) => in_numerals(value),
            (Some(value), false) => Some(value.to_string()),
            (None, _) => None,
        };
        spelled.push_str(&text[at..number.start()]);
        spelled.push_str(respelled.as_deref().unwrap_or(number.as_str()));
        spelled.push_str(marker.as_str());
        at = marker.end();
    }
    spelled.push_str(&text[at..]);
    spelled
}

pub(super) fn spellings(text: &str) -> Vec<String> {
    let mut spellings = vec![text.to_owned()];
    if !text.chars().any(is_unspaced) {
        return spellings;
    }
    let mut add = |spelled| {
        if !spellings.contains(&spelled) {
            spellings.push(spelled);
        }
    };
    add(respell(text, |_| false));
    add(respell(text, |_| true));
    let ordinals = NUMBERED.find_iter(text).count();
    if (2..=MAX_MIXED_ORDINALS).contains(&ordinals) {
        for form in 1..(1 << ordinals) - 1 {
            add(respell(text, |index| form & (1 << index) != 0));
        }
    }
    spellings
}

#[cfg(test)]
mod tests {
    use super::spellings;

    #[test]
    fn numbered_areas_are_spelled_in_digits_and_numerals() {
        for (written, readings) in [
            ("安中町九丁目", vec!["安中町九丁目", "安中町9丁目"]),
            ("安中町二十一丁目", vec!["安中町二十一丁目", "安中町21丁目"]),
            (
                "安中町９丁目",
                vec!["安中町９丁目", "安中町9丁目", "安中町九丁目"],
            ),
            (
                "篠路五条4丁目",
                vec![
                    "篠路五条4丁目",
                    "篠路5条4丁目",
                    "篠路五条四丁目",
                    "篠路5条四丁目",
                ],
            ),
            (
                "篠路五条四丁目",
                vec![
                    "篠路五条四丁目",
                    "篠路5条4丁目",
                    "篠路五条4丁目",
                    "篠路5条四丁目",
                ],
            ),
            ("安中町二百二十一丁目", vec!["安中町二百二十一丁目"]),
            ("菩提町５丁", vec!["菩提町５丁", "菩提町5丁", "菩提町五丁"]),
            ("King Street 9", vec!["King Street 9"]),
        ] {
            assert_eq!(spellings(written), readings, "{written}");
        }
    }
}
