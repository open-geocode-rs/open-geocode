use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, BufRead, BufReader},
    path::Path,
};

use serde::{Deserialize, Serialize};

use super::Row;
use crate::country::CountryCode;
use crate::{
    container::Container,
    error::{Error, Result},
    parse::{
        lattice::{Suppression, Tokens},
        types::Label,
    },
    pinned::Asset,
};

pub const SECTION: &str = "parse/typed_queries";
pub const SECTION_VERSION: u32 = 1;
const VERSION: u32 = 1;
const ASSET: Asset = Asset {
    release: "typed-queries-2026-11",
    name: "typed-queries-2026-11.tsv.zst",
    bytes: 6_149_195,
    sha256: "550bdfafa01641d99d829ea6b6d20b0c0a30b844d3b3ca9ef17a51f4a9cc5804",
};
const PATH: &str = ASSET.name;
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

pub(crate) struct Corpus(Vec<u8>);

impl Corpus {
    #[cfg(not(test))]
    pub(crate) fn fetch(pack: &Path) -> Result<Self> {
        crate::pinned::read(&pack.join("typed-queries"), &ASSET).map(Self)
    }

    #[cfg(test)]
    #[expect(
        clippy::unnecessary_wraps,
        reason = "it stands in for the fetch that reads the downloaded file"
    )]
    pub(crate) fn fetch(_: &Path) -> Result<Self> {
        Ok(Self(SAMPLE.to_vec()))
    }
}

#[cfg(test)]
const SAMPLE: &[u8] = include_bytes!("../../parse/lattice/data/typed_queries.sample.tsv.zst");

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

fn row(text: &str) -> Result<(bool, Row)> {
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
        return Err(malformed(&format!("has ten columns a line: {text}")));
    };
    let tokens = Tokens {
        words: words.split(' ').map(str::to_string).collect(),
        breaks: breaks.chars().map(|flag| flag == '1').collect(),
        joiners: joiners
            .chars()
            .map(|joiner| (joiner != '_').then_some(joiner))
            .collect(),
    };
    let gold = labels
        .split(' ')
        .map(|label| Label::from_name(label).ok_or_else(|| malformed(&format!("label {label}"))))
        .collect::<Result<Vec<_>>>()?;
    let free = free
        .split(' ')
        .map(|bits| u8::from_str_radix(bits, 16).map_err(|_| malformed(&format!("bits {bits}"))))
        .collect::<Result<Vec<_>>>()?;
    let words = tokens.words.len();
    if tokens.breaks.len() != words
        || tokens.joiners.len() != words
        || gold.len() != words
        || free.len() != words
    {
        return Err(malformed(&format!(
            "gives a word no break, joiner, label or label set: {text}"
        )));
    }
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
    Ok((kind == "c", row))
}

fn malformed(what: &str) -> Error {
    Error::BadInput(format!("{PATH} {what}"))
}

pub(super) fn rows(
    corpus: &Corpus,
    countries: &Countries,
    each: impl FnMut(Row) -> Result<()>,
) -> Result<TypedQueries> {
    let bytes = &corpus.0;
    let decoder = zstd::Decoder::new(&bytes[..])
        .map_err(|error| malformed(&format!("is not zstd: {error}")))?;
    let checksum = xxhash_rust::xxh3::xxh3_64(bytes);
    rows_from(
        checksum,
        countries,
        || BufReader::new(decoder).lines(),
        each,
    )
}

fn rows_from<Lines: Iterator<Item = io::Result<String>>>(
    checksum: u64,
    countries: &Countries,
    lines: impl FnOnce() -> Lines,
    mut each: impl FnMut(Row) -> Result<()>,
) -> Result<TypedQueries> {
    let mut typed = TypedQueries {
        version: VERSION,
        path: PATH.to_string(),
        checksum: format!("{checksum:016x}"),
        ..TypedQueries::default()
    };
    if countries.codes.is_empty() && countries.names.is_empty() {
        return Ok(typed);
    }
    let mut datasets = BTreeMap::<String, usize>::new();
    for text in lines() {
        let text = text.map_err(|error| malformed(&format!("is not UTF-8 zstd: {error}")))?;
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
        let (cut, row) = row(&text)?;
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
            [("openaddresses:mc/countrywide", 206), ("osm", 50)]
        );
        assert_eq!(typed.lines, 206 + 50);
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

    #[test]
    fn a_malformed_typed_query_line_is_bad_input_naming_the_fault() {
        let monaco = Countries {
            names: BTreeSet::new(),
            codes: BTreeSet::from([CountryCode::parse("MC").expect("code")]),
        };
        let head = "q\tMC\tMonaco\tosm\t0\t4 rue grimaldi\t000\t___";
        let short = "q\tMC\tMonaco\tosm\t0".to_string();
        let label = format!("{head}\thouse_number street nonsense\t00 00 00");
        let bits = format!("{head}\thouse_number street street\t00 zz 00");
        let ragged = format!("{head}\thouse_number street\t00 00 00");
        let failures = [
            (
                Ok(short.clone()),
                format!("{PATH} has ten columns a line: {short}"),
            ),
            (Ok(label), format!("{PATH} label nonsense")),
            (Ok(bits), format!("{PATH} bits zz")),
            (
                Ok(ragged.clone()),
                format!("{PATH} gives a word no break, joiner, label or label set: {ragged}"),
            ),
            (
                Err(io::Error::other("cut short")),
                format!("{PATH} is not UTF-8 zstd: cut short"),
            ),
        ];
        for (line, expected) in failures {
            let outcome = rows_from(0, &monaco, || std::iter::once(line), |_| Ok(()));
            match outcome {
                Err(Error::BadInput(message)) => assert_eq!(message, expected),
                other => panic!("expected BadInput {expected:?}, got {other:?}"),
            }
        }
    }

    fn rows_of(countries: &Countries, rows: &mut Vec<Row>) -> TypedQueries {
        rows_with(countries, |row| {
            rows.push(row);
            Ok(())
        })
    }

    fn rows_with(countries: &Countries, each: impl FnMut(Row) -> Result<()>) -> TypedQueries {
        rows(&Corpus(SAMPLE.to_vec()), countries, each).expect("rows")
    }
}
