use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, BufRead, BufReader},
};

use serde::{Deserialize, Serialize};

use super::Row;
use crate::{
    container::Container,
    error::{Error, Result},
    parse::{
        lattice::{CountryCode, Suppression, Tokens},
        types::Label,
    },
};

pub const SECTION: &str = "parse/typed_queries";
pub const SECTION_VERSION: u32 = 1;
const VERSION: u32 = 1;
const PATH: &str = "src/parse/lattice/data/typed_queries.tsv.zst";
const BYTES: &[u8] = include_bytes!("../data/typed_queries.tsv.zst");
const QUERY_REPEAT: usize = 10;
const CUT_REPEAT: usize = 4;
const STATED_SHARE: usize = 10;
const REPEAT_SHARE_PER_MILLE: usize = 545;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TypedQueries {
    pub version: u32,
    pub path: String,
    pub checksum: String,
    pub lines: usize,
    pub rows: usize,
    pub credits: Vec<Credit>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Credit {
    pub dataset: String,
    pub lines: usize,
    pub licence: Option<String>,
    pub url: Option<String>,
    pub attribution: Option<String>,
}

#[derive(Debug, Default)]
pub(super) struct Countries {
    pub names: BTreeSet<String>,
    pub codes: BTreeSet<CountryCode>,
}

impl TypedQueries {
    pub fn to_bytes(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("typed query credits serialize")
    }

    pub fn from_container(container: &Container) -> Result<Option<Self>> {
        if !container.sections().contains_key(SECTION) {
            return Ok(None);
        }
        let bytes = container.section(SECTION, SECTION_VERSION)?;
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| Error::Decode("parse/typed_queries is not JSON"))
    }
}

fn checksum() -> u64 {
    xxhash_rust::xxh3::xxh3_64(BYTES)
}

pub(super) fn stated_countries(
    read_in: &BTreeMap<Option<CountryCode>, usize>,
    rendered: usize,
) -> impl Iterator<Item = CountryCode> + '_ {
    read_in
        .iter()
        .filter(move |(_, rows)| **rows * STATED_SHARE >= rendered)
        .filter_map(|(country, _)| *country)
}

fn held(countries: &Countries, country: &str, territory: &str) -> bool {
    CountryCode::parse(country).is_some_and(|code| countries.codes.contains(&code))
        || countries.names.contains(territory)
}

fn row(text: &str) -> (bool, Row) {
    let columns: Vec<&str> = text.split('\t').collect();
    let [
        kind,
        country,
        _,
        _,
        address_line,
        words,
        breaks,
        joiners,
        labels,
        free,
    ] = columns[..]
    else {
        panic!("{PATH} has ten columns a line: {text}");
    };
    let tokens = Tokens {
        words: words.split(' ').map(str::to_string).collect(),
        breaks: breaks.chars().map(|flag| flag == '1').collect(),
        joiners: joiners
            .chars()
            .map(|joiner| (joiner != '_').then_some(joiner))
            .collect(),
    };
    let gold: Vec<Label> = labels
        .split(' ')
        .map(|label| Label::from_name(label).unwrap_or_else(|| panic!("{PATH} label {label}")))
        .collect();
    let free: Vec<u8> = free
        .split(' ')
        .map(|bits| u8::from_str_radix(bits, 16).unwrap_or_else(|_| panic!("{PATH} bits {bits}")))
        .collect();
    let words = tokens.words.len();
    assert!(
        tokens.breaks.len() == words
            && tokens.joiners.len() == words
            && gold.len() == words
            && free.len() == words,
        "{PATH} gives every word one break, joiner, label and label set: {text}"
    );
    let row = Row {
        tokens,
        gold,
        free,
        country: CountryCode::parse(country),
        suppression: if address_line == "1" {
            Suppression::address_line()
        } else {
            Suppression::default()
        },
        block_address: false,
    };
    (kind == "c", row)
}

pub(super) fn rows(
    countries: &Countries,
    each: impl FnMut(Row) -> Result<()>,
) -> Result<TypedQueries> {
    #[cfg(test)]
    if !FULL_CORPUS.get() {
        return rows_from(
            countries,
            || fixture().lines().map(|line| Ok(line.to_owned())),
            each,
        );
    }
    rows_from(countries, corpus, each)
}

fn corpus() -> impl Iterator<Item = io::Result<String>> {
    let decoder = zstd::Decoder::new(BYTES).unwrap_or_else(|_| panic!("{PATH} is zstd"));
    BufReader::new(decoder).lines()
}

#[cfg(test)]
thread_local! {
    static FULL_CORPUS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(crate) fn with_full_corpus<T>(build: impl FnOnce() -> T) -> T {
    struct Restore(bool);

    impl Drop for Restore {
        fn drop(&mut self) {
            FULL_CORPUS.set(self.0);
        }
    }

    let _restore = Restore(FULL_CORPUS.replace(true));
    build()
}

#[cfg(test)]
fn fixture() -> &'static str {
    use std::sync::OnceLock;

    // Tiny Packs exercise the trainer without tying unrelated tests to its full corpus cost.
    static FIXTURE: OnceLock<String> = OnceLock::new();
    const LINES_PER_COUNTRY: usize = 256;
    FIXTURE.get_or_init(|| {
        let mut counts = BTreeMap::<String, usize>::new();
        let mut fixture = String::new();
        for line in corpus() {
            let line = line.unwrap_or_else(|_| panic!("{PATH} is UTF-8 zstd"));
            let mut columns = line.splitn(4, '\t');
            let (Some(kind), Some(country), Some(territory)) =
                (columns.next(), columns.next(), columns.next())
            else {
                continue;
            };
            if kind.starts_with('#') {
                continue;
            }
            let key = if country.is_empty() {
                territory
            } else {
                country
            };
            let count = counts.entry(key.to_owned()).or_default();
            if *count < LINES_PER_COUNTRY {
                *count += 1;
                fixture.push_str(&line);
                fixture.push('\n');
            }
        }
        fixture
    })
}

fn rows_from<Lines: Iterator<Item = io::Result<String>>>(
    countries: &Countries,
    lines: impl FnOnce() -> Lines,
    mut each: impl FnMut(Row) -> Result<()>,
) -> Result<TypedQueries> {
    let mut typed = TypedQueries {
        version: VERSION,
        path: PATH.to_string(),
        checksum: format!("{:016x}", checksum()),
        ..TypedQueries::default()
    };
    if countries.codes.is_empty() && countries.names.is_empty() {
        return Ok(typed);
    }
    let mut datasets = BTreeMap::<String, usize>::new();
    for text in lines() {
        let text = text.unwrap_or_else(|_| panic!("{PATH} is UTF-8 zstd"));
        let mut columns = text.splitn(5, '\t');
        let (Some(_), Some(country), Some(territory), Some(dataset)) = (
            columns.next(),
            columns.next(),
            columns.next(),
            columns.next(),
        ) else {
            continue;
        };
        if text.starts_with('#') || !held(countries, country, territory) {
            continue;
        }
        typed.lines += 1;
        *datasets.entry(dataset.to_string()).or_default() += 1;
        let (cut, row) = row(&text);
        let full_repeat = if cut { CUT_REPEAT } else { QUERY_REPEAT };
        let scaled = full_repeat * REPEAT_SHARE_PER_MILLE;
        let draw = xxhash_rust::xxh3::xxh3_64_with_seed(text.as_bytes(), 1) % 1000;
        let repeat = scaled / 1000 + usize::from(draw < (scaled % 1000) as u64);
        for _ in 1..repeat {
            each(row.clone())?;
        }
        each(row)?;
        typed.rows += repeat;
    }
    typed.credits = datasets
        .into_iter()
        .map(|(dataset, lines)| {
            let licence = crate::licences::of(&dataset);
            Credit {
                dataset,
                lines,
                licence: licence.as_ref().map(|licence| licence.name.clone()),
                url: licence.as_ref().and_then(|licence| licence.url.clone()),
                attribution: licence.and_then(|licence| licence.attribution),
            }
        })
        .collect();
    Ok(typed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_typed_queries_file_is_the_pinned_version() {
        assert_eq!((VERSION, checksum()), (1, 0x2483_1a1b_3f16_d35b));
    }

    #[test]
    fn a_pack_trains_only_the_typed_queries_of_its_own_countries() {
        let monaco = Countries {
            names: BTreeSet::new(),
            codes: BTreeSet::from([CountryCode::parse("MC").expect("code")]),
        };
        let mut rows = Vec::new();
        let typed = rows_of(&monaco, &mut rows);
        assert!(typed.lines > 0 && typed.rows == rows.len());
        assert!(
            rows.iter()
                .all(|row| row.country == CountryCode::parse("MC"))
        );
        let credited = typed
            .credits
            .iter()
            .map(|credit| (credit.dataset.as_str(), credit.lines))
            .collect::<Vec<_>>();
        assert_eq!(
            credited,
            [("openaddresses:mc/countrywide", 1903), ("osm", 2549)]
        );
        assert_eq!(typed.lines, 1903 + 2549);
        assert_eq!(typed.credits[1].licence.as_deref(), Some("ODbL 1.0"));
        let none = rows_of(&Countries::default(), &mut Vec::new());
        assert_eq!((none.lines, none.rows), (0, 0));
    }

    #[test]
    fn a_territory_without_a_code_is_taken_by_its_country_record_name() {
        let named = Countries {
            names: BTreeSet::from(["Akrotiri and Dhekelia".to_string()]),
            codes: BTreeSet::new(),
        };
        let mut rows = Vec::new();
        let typed = rows_of(&named, &mut rows);
        assert!(typed.lines > 0);
        assert!(rows.iter().all(|row| row.country.is_none()));
    }

    #[test]
    fn a_pack_without_country_records_takes_the_countries_its_rows_are_read_in() {
        let japan = CountryCode::parse("JP");
        let korea = CountryCode::parse("KR");
        let read_in = BTreeMap::from([(japan, 950), (korea, 40), (None, 10)]);
        assert_eq!(
            stated_countries(&read_in, 1000).collect::<Vec<_>>(),
            [japan.expect("code")]
        );
    }

    fn rows_of(countries: &Countries, rows: &mut Vec<Row>) -> TypedQueries {
        rows_with(countries, |row| {
            rows.push(row);
            Ok(())
        })
    }

    fn rows_with(countries: &Countries, each: impl FnMut(Row) -> Result<()>) -> TypedQueries {
        rows_from(countries, corpus, each).expect("rows")
    }
}
