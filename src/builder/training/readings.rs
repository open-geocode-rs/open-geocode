use std::{collections::BTreeSet, fmt::Write as _};

use super::Row;
use crate::country::CountryCode;
use crate::{
    error::{Error, Result},
    parse::{
        lattice::{LatticeTagger, Suppression, Tokens, dictionary::Field, dictionary_key},
        types::Label,
    },
};

const GOLDEN: &str = include_str!("../../parse/lattice/data/golden_readings.tsv");
const HARD: &str = include_str!("../../parse/lattice/data/hard_readings.tsv");
const GOLDEN_PATH: &str = "src/parse/lattice/data/golden_readings.tsv";
const HARD_PATH: &str = "src/parse/lattice/data/hard_readings.tsv";
const HARD_SHARE_PER_MILLE: u64 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Reading {
    country: Option<CountryCode>,
    query: String,
    tokens: Tokens,
    labels: Vec<Label>,
}

pub(crate) struct Readings {
    golden: Vec<Reading>,
    hard: Vec<Reading>,
}

impl Readings {
    pub(crate) fn checked_in() -> Result<Self> {
        Ok(Self {
            golden: parse(GOLDEN_PATH, GOLDEN)?,
            hard: parse(HARD_PATH, HARD)?,
        })
    }

    #[cfg(test)]
    pub(crate) fn with_golden(golden: &str) -> Result<Self> {
        Ok(Self {
            golden: parse(GOLDEN_PATH, golden)?,
            hard: parse(HARD_PATH, HARD)?,
        })
    }

    pub(super) fn hard_rows(
        &self,
        tagger: &LatticeTagger,
        countries: &BTreeSet<CountryCode>,
        training_rows: u64,
        mut each: impl FnMut(Row) -> Result<()>,
    ) -> Result<usize> {
        let held = self
            .hard
            .iter()
            .filter(|reading| applies(tagger, countries, reading))
            .collect::<Vec<_>>();
        let share = training_rows * HARD_SHARE_PER_MILLE / 1000;
        let repeat = (share / u64::try_from(held.len().max(1))?).max(1);
        let mut rows = 0;
        for reading in held {
            for _ in 0..repeat {
                each(Row {
                    tokens: reading.tokens.clone(),
                    gold: reading.labels.clone(),
                    free: vec![0; reading.labels.len()],
                    country: reading.country,
                    suppression: Suppression::default(),
                    block_address: false,
                })?;
                rows += 1;
            }
        }
        Ok(rows)
    }

    pub(super) fn check_golden(
        &self,
        tagger: &LatticeTagger,
        countries: &BTreeSet<CountryCode>,
    ) -> Result<usize> {
        let mut checked = 0;
        let mut misread = String::new();
        for reading in self
            .golden
            .iter()
            .filter(|reading| applies(tagger, countries, reading))
        {
            checked += 1;
            let parses = tagger.parse(&reading.query);
            let best = parses.first();
            let labels = best.map(|best| {
                best.tokens
                    .iter()
                    .map(|tagged| tagged.label)
                    .collect::<Vec<_>>()
            });
            let country = best.and_then(|best| best.country);
            let country_right = reading.country.is_none_or(|wanted| country == Some(wanted));
            if labels.as_ref() == Some(&reading.labels) && country_right {
                continue;
            }
            write!(
                misread,
                "\n  {:?} should read {} {}, read {} {}",
                reading.query,
                code(reading.country),
                names(&reading.labels),
                code(country),
                labels.as_deref().map_or_else(|| "nothing".into(), names),
            )
            .expect("writing to a String cannot fail");
        }
        if misread.is_empty() {
            return Ok(checked);
        }
        Err(Error::GoldenReadingsMisread(format!(
            "the trained parser reads golden queries of {GOLDEN_PATH} wrong, so its weights are rejected:{misread}\nAdd each query with its right labels to {HARD_PATH} and build again"
        )))
    }
}

fn applies(tagger: &LatticeTagger, countries: &BTreeSet<CountryCode>, reading: &Reading) -> bool {
    if reading
        .country
        .is_some_and(|country| !countries.contains(&country))
    {
        return false;
    }
    let words = &reading.tokens.words;
    let mut start = 0;
    while start < words.len() {
        let label = reading.labels[start];
        let end = (start..words.len())
            .find(|&at| reading.labels[at] != label)
            .unwrap_or(words.len());
        let span = &words[start..end];
        let holds = |field: Field| {
            dictionary_key(&span.join(" "))
                .is_some_and(|key| tagger.dictionaries().contains(field, &key))
        };
        let named = match label {
            Label::Street => tagger.names_street(span) || holds(Field::StreetBare),
            Label::Locality => holds(Field::Locality),
            Label::Region => holds(Field::Region),
            Label::Country => holds(Field::Country),
            _ => true,
        };
        if !named {
            return false;
        }
        start = end;
    }
    true
}

fn code(country: Option<CountryCode>) -> String {
    country.map_or_else(|| "--".into(), |code| code.to_string())
}

fn names(labels: &[Label]) -> String {
    labels
        .iter()
        .map(|label| label.name())
        .collect::<Vec<_>>()
        .join(" ")
}

fn parse(path: &str, text: &str) -> Result<Vec<Reading>> {
    text.lines()
        .enumerate()
        .filter(|(_, line)| !line.is_empty() && !line.starts_with('#'))
        .map(|(index, line)| {
            let malformed =
                |what: &str| Error::BadInput(format!("{path} line {} {what}: {line}", index + 1));
            let [country, query, labels, source] = line.split('\t').collect::<Vec<_>>()[..] else {
                return Err(malformed(
                    "needs four tab-separated columns, country, query, labels and source",
                ));
            };
            if source.trim().is_empty() {
                return Err(malformed("names no source"));
            }
            let country = match country {
                "" => None,
                code => Some(
                    CountryCode::parse(code)
                        .ok_or_else(|| malformed(&format!("has no country code {code:?}")))?,
                ),
            };
            let labels = labels
                .split(' ')
                .map(|name| {
                    Label::from_name(name)
                        .ok_or_else(|| malformed(&format!("has no label {name:?}")))
                })
                .collect::<Result<Vec<_>>>()?;
            let tokens = Tokens::new(query);
            if tokens.len() != labels.len() {
                return Err(malformed(&format!(
                    "gives {} labels to the {} words {:?}",
                    labels.len(),
                    tokens.len(),
                    tokens.words
                )));
            }
            Ok(Reading {
                country,
                query: query.to_string(),
                tokens,
                labels,
            })
        })
        .collect()
}

#[cfg(test)]
pub(super) fn readings(golden: &str, hard: &str) -> Readings {
    Readings {
        golden: parse("golden", golden).expect("golden readings"),
        hard: parse("hard", hard).expect("hard readings"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::lattice::{
        dictionary::{Dictionaries, Entry},
        training::{Model, TrainingLattice},
        weights::Weights,
    };

    const HERTEN: &str = "NL\tHoofdstraat 37, 6049 EA Herten, Netherlands\tstreet house_number postcode postcode locality country\t#92";
    const HERTEN_EA_OTHER: &str = "NL\tHoofdstraat 37, 6049 EA Herten, Netherlands\tstreet house_number postcode other locality country\t#92";
    const VENLO: &str = "NL\tHoofdstraat 37, Venlo\tstreet house_number locality\tnot in the Pack";

    fn tagger() -> LatticeTagger {
        let entry = Entry {
            country: CountryCode::parse("NL"),
            ..Entry::counted(10)
        };
        LatticeTagger::new(
            Dictionaries::from_entries([
                (Field::Street, "hoofdstraat", entry),
                (Field::Locality, "herten", entry),
                (Field::Country, "netherlands", entry),
            ]),
            Weights::built_in(),
        )
    }

    fn netherlands() -> BTreeSet<CountryCode> {
        CountryCode::parse("NL").into_iter().collect()
    }

    fn learn(tagger: &mut LatticeTagger, readings: &Readings, training_rows: u64) -> usize {
        let mut model = Model::from_weights(tagger.weights().clone());
        let rows = readings
            .hard_rows(tagger, &netherlands(), training_rows, |row| {
                model.learn(
                    &TrainingLattice::for_training(tagger, &row.tokens, &row.suppression),
                    &row.gold,
                    &row.free,
                    row.country,
                );
                Ok(())
            })
            .expect("hard rows");
        tagger.set_weights(model.averaged());
        rows
    }

    fn misread(readings: &Readings, tagger: &LatticeTagger) -> String {
        match readings.check_golden(tagger, &netherlands()) {
            Err(Error::GoldenReadingsMisread(message)) => message,
            other => panic!("expected a misread golden query, got {other:?}"),
        }
    }

    #[test]
    fn hard_queries_teach_the_parser_the_reading_a_golden_query_needs() {
        let mut tagger = tagger();
        let readings = readings(HERTEN, HERTEN);
        assert_eq!(
            misread(&readings, &tagger),
            "the trained parser reads golden queries of src/parse/lattice/data/golden_readings.tsv wrong, so its weights are rejected:\n  \"Hoofdstraat 37, 6049 EA Herten, Netherlands\" should read NL street house_number postcode postcode locality country, read NL street unit house_number street locality country\nAdd each query with its right labels to src/parse/lattice/data/hard_readings.tsv and build again"
        );
        assert_eq!(learn(&mut tagger, &readings, 32_000), 32);
        assert_eq!(
            readings
                .check_golden(&tagger, &netherlands())
                .expect("golden"),
            1
        );
    }

    #[test]
    fn hard_queries_share_a_fixed_part_of_the_training_rows_and_each_trains_once_at_least() {
        let tagger = tagger();
        let two = readings(
            "",
            &format!("{HERTEN}\nNL\tHoofdstraat 1, Herten\tstreet house_number locality\t#92"),
        );
        let rows = |training_rows| {
            let mut queries = Vec::new();
            two.hard_rows(&tagger, &netherlands(), training_rows, |row| {
                queries.push(row.tokens.words.len());
                Ok(())
            })
            .expect("hard rows");
            queries
        };
        assert_eq!(rows(0), [6, 3]);
        assert_eq!(rows(1_999), [6, 3]);
        assert_eq!(rows(10_000), [6, 6, 6, 6, 6, 3, 3, 3, 3, 3]);
    }

    #[test]
    fn a_golden_query_read_otherwise_rejects_the_weights() {
        let mut tagger = tagger();
        learn(&mut tagger, &readings("", HERTEN), 32_000);
        let flipped = readings(HERTEN_EA_OTHER, "");
        assert_eq!(
            misread(&flipped, &tagger),
            "the trained parser reads golden queries of src/parse/lattice/data/golden_readings.tsv wrong, so its weights are rejected:\n  \"Hoofdstraat 37, 6049 EA Herten, Netherlands\" should read NL street house_number postcode other locality country, read NL street house_number postcode postcode locality country\nAdd each query with its right labels to src/parse/lattice/data/hard_readings.tsv and build again"
        );
    }

    #[test]
    fn a_query_naming_a_place_or_country_the_pack_lacks_is_neither_checked_nor_trained() {
        let mut tagger = tagger();
        let venlo = readings(VENLO, VENLO);
        assert_eq!(learn(&mut tagger, &venlo, 32_000), 0);
        assert_eq!(
            venlo.check_golden(&tagger, &netherlands()).expect("golden"),
            0
        );
        let herten = readings(HERTEN_EA_OTHER, HERTEN);
        let germany = CountryCode::parse("DE").into_iter().collect();
        let mut rows = 0;
        herten
            .hard_rows(&tagger, &germany, 32_000, |_| {
                rows += 1;
                Ok(())
            })
            .expect("hard rows");
        assert_eq!(rows, 0);
        assert_eq!(herten.check_golden(&tagger, &germany).expect("golden"), 0);
    }

    #[test]
    fn the_checked_in_readings_hold_the_herten_query_both_ways() {
        let checked_in = Readings::checked_in().expect("checked-in readings");
        let herten = |readings: &[Reading]| {
            readings
                .iter()
                .find(|reading| reading.query.starts_with("Hoofdstraat 37"))
                .cloned()
        };
        let row = |line| readings(line, "").golden.pop();
        assert_eq!(herten(&checked_in.golden), row(HERTEN));
        assert_eq!(
            herten(&checked_in.hard),
            row(
                "NL\tHoofdstraat 37, 6049 EA Herten\tstreet house_number postcode postcode locality\t#92"
            )
        );
    }

    #[test]
    fn a_malformed_line_names_its_file_line_and_fault() {
        let fault = |text: &str| match parse("golden", text) {
            Err(Error::BadInput(message)) => message,
            other => panic!("expected a malformed line, got {other:?}"),
        };
        assert_eq!(
            fault("# header\nNL\tHerten\tlocality country\t#92"),
            "golden line 2 gives 2 labels to the 1 words [\"herten\"]: NL\tHerten\tlocality country\t#92"
        );
        assert_eq!(
            fault("NL\tHerten\ttown\t#92"),
            "golden line 1 has no label \"town\": NL\tHerten\ttown\t#92"
        );
        assert_eq!(
            fault("NL\tHerten\tlocality\t "),
            "golden line 1 names no source: NL\tHerten\tlocality\t "
        );
        assert_eq!(
            fault("NL\tHerten\tlocality"),
            "golden line 1 needs four tab-separated columns, country, query, labels and source: NL\tHerten\tlocality"
        );
    }
}
