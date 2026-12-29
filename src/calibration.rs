use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

use rayon::prelude::*;
use serde::Serialize;
use xxhash_rust::xxh3::xxh3_64_with_seed;

use crate::util::random::SplitMix64;
use crate::{
    builder::addresses::{AddressFile, read_file},
    confidence::{Example, Model},
    error::{Error, Result},
    pack,
    rank::{self, Ranker},
    record::{AddressRecord, Layer},
    search::{
        TextAutocompleteOptions, TextSearchHit, TextSearchOptions, TextSearcher,
        confidence_eligible,
    },
    text_index::street_search_text,
    util::geo::{haversine_m, quantize},
    util::{fold::search_key, geo::point_lon_lat},
};

mod variant;

use variant::{abbreviation, typo};

const ANSWERS_PER_QUERY: usize = 3;
const NO_COUNTRY: &str = "--";
const BUSINESS_NAMES: usize = 64;
const DRAWS_PER_NAME: usize = 64;
const MAX_UNIT: usize = 30;
const MIN_TYPO_CHARS: usize = 5;
const MIN_PREFIX_STREET_CHARS: usize = 3;

#[derive(Debug, Clone)]
pub struct Options {
    pub pack: PathBuf,
    pub files: Vec<AddressFile>,
    pub rows: usize,
    pub variants: usize,
    pub seed: u64,
    pub radius_m: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub model: PathBuf,
    pub fitted: SampleReport,
    pub held_out: SampleReport,
    pub held_out_brier: f64,
    pub held_out_countries: BTreeMap<String, CountryReport>,
    pub ranker: RankerReport,
}

#[derive(Debug, Clone, Serialize)]
pub struct SampleReport {
    pub rows: usize,
    pub queries: usize,
    pub examples: usize,
    pub correct: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct RankerReport {
    pub model: PathBuf,
    pub fitted: usize,
    pub held_out: usize,
    pub first_by_evidence: f64,
    pub first_ranked: f64,
    pub in_pool: f64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct CountryReport {
    pub examples: usize,
    pub correct: usize,
    pub mean_confidence: f64,
}

const HELD_OUT_EVERY: usize = 5;
const POOL_LIMIT: usize = 10;

fn holdout(rows: &[AddressRecord], seed: u64) -> Result<Vec<bool>> {
    let mut locations = BTreeMap::<_, Vec<usize>>::new();
    for (index, row) in rows.iter().enumerate() {
        let [lon, lat] = point_lon_lat(&row.geometry)
            .ok_or_else(|| Error::BadOptions("calibration requires address points".into()))?;
        locations
            .entry([quantize(lon)?, quantize(lat)?])
            .or_default()
            .push(index);
    }
    if locations.len() < 2 {
        return Err(Error::BadOptions(
            "calibration requires at least two distinct locations".into(),
        ));
    }
    let mut groups: Vec<_> = locations.into_values().collect();
    SplitMix64(seed).shuffle(&mut groups);
    let mut held = vec![false; rows.len()];
    for index in groups.into_iter().step_by(HELD_OUT_EVERY).flatten() {
        held[index] = true;
    }
    Ok(held)
}

fn split<T>(held: &[bool], rows: impl IntoIterator<Item = Vec<T>>) -> (Vec<T>, Vec<T>) {
    let (mut fit, mut test) = (Vec::new(), Vec::new());
    for (&reserved, row) in held.iter().zip(rows) {
        if reserved {
            test.extend(row);
        } else {
            fit.extend(row);
        }
    }
    (fit, test)
}

pub fn run(options: &Options) -> Result<Report> {
    if options.files.is_empty() || options.rows == 0 {
        return Err(Error::BadOptions(
            "calibration needs held-out address rows: give --addresses and a --rows above 0".into(),
        ));
    }
    if options.variants == 0 {
        return Err(Error::BadOptions(
            "calibration needs at least one query variant".into(),
        ));
    }
    let pack = Arc::new(pack::Reader::open(&options.pack)?);
    let mut searcher =
        TextSearcher::unfitted(Arc::clone(&pack))?.with_budget(crate::search::Budget::UNLIMITED);
    let mut rng = SplitMix64(options.seed);
    let names = business_names(&pack, &mut rng)?;
    let mut rows = Vec::new();
    for file in &options.files {
        rows.extend(draw_rows(file, options.rows, options.seed)?);
    }
    let reserved = holdout(&rows, options.seed)?;
    let written = rows
        .iter()
        .enumerate()
        .map(|(index, row)| {
            let mut rng = SplitMix64(xxh3_64_with_seed(&index.to_le_bytes(), options.seed));
            row_queries(
                row,
                options,
                &names,
                |word| searcher.describes_street(word),
                &mut rng,
            )
        })
        .collect::<Vec<_>>();

    let pools = rows
        .par_iter()
        .zip(&written)
        .map(|(row, (queries, _))| {
            queries
                .iter()
                .map(|query| {
                    let (chosen, pool) =
                        searcher.search_pool(&TextSearchOptions::new(query.clone(), POOL_LIMIT))?;
                    let first = chosen
                        .first()
                        .is_some_and(|hit| is_row(hit, row, options.radius_m));
                    let hits: Vec<_> = pool
                        .iter()
                        .map(|hit| (rank::inputs(hit), is_row(hit, row, options.radius_m)))
                        .collect();
                    Ok((rank::Query { hits }, first))
                })
                .collect::<Result<Vec<_>>>()
        })
        .collect::<Result<Vec<_>>>()?;
    let (fit, held) = split(&reserved, pools);
    let fit = fit.into_iter().map(|(query, _)| query).collect::<Vec<_>>();
    let ranker = Ranker::fit(&fit);
    let share = |count: usize| count as f64 / held.len() as f64;
    let first_ranked = held
        .iter()
        .filter(|(query, _)| {
            query
                .hits
                .iter()
                .max_by(|left, right| {
                    ranker
                        .score_inputs(&left.0)
                        .total_cmp(&ranker.score_inputs(&right.0))
                })
                .is_some_and(|(_, right)| *right)
        })
        .count();
    searcher.set_ranker(Some(ranker));

    let per_row = rows
        .par_iter()
        .zip(&written)
        .map(|(row, (queries, prefix))| {
            row_examples(&searcher, row, queries, prefix.as_deref(), options)
        })
        .collect::<Result<Vec<_>>>()?;
    let asked = per_row
        .iter()
        .map(|(queries, _)| *queries)
        .collect::<Vec<_>>();
    let (examples, validation) = split(&reserved, per_row.into_iter().map(|(_, answers)| answers));
    for (name, sample) in [("fitting", &examples), ("validation", &validation)] {
        if !sample.iter().any(|e| e.correct) || !sample.iter().any(|e| !e.correct) {
            return Err(Error::BadOptions(format!(
                "calibration needs both correct and incorrect eligible answers for {name}, supply more address points"
            ).into()));
        }
    }
    let ranker_report = RankerReport {
        model: searcher
            .take_ranker()
            .expect("the fitted ranker was installed")
            .save(&pack)?,
        fitted: fit
            .iter()
            .filter(|query| {
                query.hits.iter().any(|(_, right)| *right)
                    && query.hits.iter().any(|(_, right)| !*right)
            })
            .count(),
        held_out: held.len(),
        first_by_evidence: share(held.iter().filter(|(_, first)| *first).count()),
        first_ranked: share(first_ranked),
        in_pool: share(
            held.iter()
                .filter(|(query, _)| query.hits.iter().any(|(_, right)| *right))
                .count(),
        ),
    };
    let model = Model::fit(&examples);
    let path = model.save(&pack)?;

    let mut countries = BTreeMap::<String, CountryReport>::new();
    let mut squared = 0.0;
    for example in &validation {
        let rated = f64::from(model.rate(&example.features));
        let outcome = f64::from(u8::from(example.correct));
        squared += (rated - outcome).powi(2);
        let country = example
            .features
            .country
            .map_or_else(|| NO_COUNTRY.to_string(), |country| country.to_string());
        let report = countries.entry(country).or_default();
        report.examples += 1;
        report.correct += usize::from(example.correct);
        report.mean_confidence += rated;
    }
    for report in countries.values_mut() {
        report.mean_confidence /= report.examples as f64;
    }
    let sample = |held_out: bool, answers: &[Example]| {
        let asked = reserved
            .iter()
            .zip(&asked)
            .filter(|&(&held, _)| held == held_out)
            .map(|(_, asked)| asked);
        SampleReport {
            rows: asked.clone().count(),
            queries: asked.sum(),
            examples: answers.len(),
            correct: answers.iter().filter(|example| example.correct).count(),
        }
    };
    Ok(Report {
        model: path,
        fitted: sample(false, &examples),
        held_out: sample(true, &validation),
        held_out_brier: squared / validation.len() as f64,
        held_out_countries: countries,
        ranker: ranker_report,
    })
}

fn draw_rows(file: &AddressFile, count: usize, seed: u64) -> Result<Vec<AddressRecord>> {
    let mut rng = SplitMix64(xxh3_64_with_seed(file.dataset.as_bytes(), seed));
    let mut drawn = Vec::with_capacity(count);
    let mut seen = 0usize;
    read_file(file, |record| {
        if drawn.len() < count {
            drawn.push(record);
        } else {
            let at = rng.below(seen + 1);
            if at < count {
                drawn[at] = record;
            }
        }
        seen += 1;
        Ok(None)
    })?;
    Ok(drawn)
}

fn business_names(pack: &pack::Reader, rng: &mut SplitMix64) -> Result<Vec<String>> {
    let records = pack.records();
    let total = usize::try_from(records.record_count())?;
    let mut names = Vec::new();
    if total == 0 {
        return Ok(names);
    }
    for _ in 0..BUSINESS_NAMES * DRAWS_PER_NAME {
        if names.len() == BUSINESS_NAMES {
            break;
        }
        let id = rng.below(total) as u64;
        if records.header(id)?.layer == Layer::Poi
            && let Some(name) = records.names(id)?.into_iter().next()
        {
            names.push(name);
        }
    }
    Ok(names)
}

fn row_queries(
    row: &AddressRecord,
    options: &Options,
    names: &[String],
    describes_street: impl Fn(&str) -> bool + Copy,
    rng: &mut SplitMix64,
) -> (Vec<String>, Option<String>) {
    let queries = (0..options.variants)
        .map(|_| messy_query(row, names, describes_street, rng))
        .collect();
    (queries, typed_prefix(row, rng))
}

fn row_examples(
    searcher: &TextSearcher,
    row: &AddressRecord,
    queries: &[String],
    prefix: Option<&str>,
    options: &Options,
) -> Result<(usize, Vec<Example>)> {
    let mut examples = Vec::new();
    let mut take = |hits: Vec<TextSearchHit>| {
        for hit in hits
            .into_iter()
            .take(ANSWERS_PER_QUERY)
            .filter(confidence_eligible)
        {
            examples.push(Example {
                correct: is_row(&hit, row, options.radius_m),
                features: hit.features,
            });
        }
    };
    for query in queries {
        take(searcher.search(&TextSearchOptions::new(query.clone(), ANSWERS_PER_QUERY))?);
    }
    if let Some(prefix) = prefix {
        let options = TextAutocompleteOptions::new(prefix, ANSWERS_PER_QUERY);
        let request = searcher.request();
        let typed = searcher.typed_places(&options.query, &options.countries, &request)?;
        take(searcher.autocomplete(&options, &typed)?);
    }
    Ok((queries.len() + usize::from(prefix.is_some()), examples))
}

fn is_row(hit: &TextSearchHit, row: &AddressRecord, radius_m: f64) -> bool {
    let (Some(point), Some([lon, lat])) = (hit.record.point, point_lon_lat(&row.geometry)) else {
        return false;
    };
    let street = |street: Option<&str>| street.and_then(street_search_text);
    haversine_m(point.lon, point.lat, lon, lat) <= radius_m
        && hit
            .record
            .address
            .housenumber
            .as_deref()
            .and_then(search_key)
            == search_key(&row.address.number)
        && street(hit.record.address.street.as_deref()) == street(row.address.street.as_deref())
}

fn messy_query(
    row: &AddressRecord,
    names: &[String],
    describes_street: impl Fn(&str) -> bool,
    rng: &mut SplitMix64,
) -> String {
    let address = &row.address;
    let mut street = address
        .street
        .iter()
        .flat_map(|street| street.split_whitespace())
        .map(str::to_string)
        .collect::<Vec<_>>();
    let typed = |word: &String| search_key(word).unwrap_or_default();
    if rng.coin()
        && street.iter().any(|word| !describes_street(&typed(word)))
        && let Some(at) = street
            .iter()
            .rposition(|word| describes_street(&typed(word)))
    {
        match abbreviation(&typed(&street[at])).filter(|_| rng.coin()) {
            Some(short) => street[at] = short.to_string(),
            None => {
                street.remove(at);
            }
        }
    }
    let mut first = std::iter::once(address.number.clone())
        .chain(street)
        .collect::<Vec<_>>()
        .join(" ");
    let mut parts = Vec::new();
    if rng.coin() {
        if rng.coin() || names.is_empty() {
            let unit = address
                .unit
                .clone()
                .unwrap_or_else(|| (rng.below(MAX_UNIT) + 1).to_string());
            first = format!("#{unit} {first}");
        } else {
            parts.push(names[rng.below(names.len())].clone());
        }
    }
    parts.push(first);
    parts.extend(address.locality.clone());
    parts.extend(address.region.clone());
    if !rng.coin() {
        parts.extend(address.postcode.clone());
    }
    if rng.coin() {
        typo_in_a_long_word(&mut parts, rng);
    }
    if rng.coin() {
        rng.shuffle(&mut parts);
    }
    parts.join(", ")
}

fn typo_in_a_long_word(parts: &mut [String], rng: &mut SplitMix64) {
    let long = |word: &str| {
        word.chars().count() >= MIN_TYPO_CHARS && word.chars().all(char::is_alphabetic)
    };
    let words = parts
        .iter()
        .enumerate()
        .flat_map(|(part, text)| {
            text.split_whitespace()
                .enumerate()
                .filter(|(_, word)| long(word))
                .map(move |(word, _)| (part, word))
        })
        .collect::<Vec<_>>();
    if words.is_empty() {
        return;
    }
    let (part, at) = words[rng.below(words.len())];
    let mut words = parts[part]
        .split_whitespace()
        .map(str::to_string)
        .collect::<Vec<_>>();
    let mut word = words[at].to_lowercase();
    typo(&mut word, rng);
    words[at] = word;
    parts[part] = words.join(" ");
}

fn typed_prefix(row: &AddressRecord, rng: &mut SplitMix64) -> Option<String> {
    let street = row.address.street.as_deref()?;
    let typed = format!("{} {street}", row.address.number);
    let least = row.address.number.chars().count() + 1 + MIN_PREFIX_STREET_CHARS;
    let total = typed.chars().count();
    if total < least {
        return Some(typed);
    }
    let keep = least + rng.below(total - least + 1);
    Some(
        typed
            .chars()
            .take(keep)
            .collect::<String>()
            .trim_end()
            .to_string(),
    )
}

#[cfg(test)]
mod tests {
    use crate::geo::point_geometry;
    use crate::record::{AddressComponents, LocationPrecision, SourceProvenance};

    use super::*;

    fn row() -> AddressRecord {
        AddressRecord {
            building: None,
            access: Vec::new(),
            disputed: false,
            street_postcodes: Vec::new(),
            address: AddressComponents {
                block_number_len: None,
                number: "10".into(),
                street: Some("King Street West".into()),
                place: None,
                unit: None,
                locality: Some("Toronto".into()),
                areas: Vec::new(),
                region: Some("ON".into()),
                postcode: Some("M5V 1A1".into()),
                country: None,
            },
            geometry: point_geometry(-79.0, 43.0),
            location_precision: LocationPrecision::Point,
            source: SourceProvenance::imported("held-out", 1),
        }
    }

    #[test]
    fn messy_queries_keep_the_number_and_vary_the_rest() {
        let names = vec!["Queen Bakery".to_string()];
        let describes = |word: &str| matches!(word, "street" | "west");
        let mut rng = SplitMix64(3);
        let queries = (0..200)
            .map(|_| messy_query(&row(), &names, describes, &mut rng))
            .collect::<std::collections::BTreeSet<_>>();
        assert!(queries.len() > 40, "{queries:?}");
        assert!(queries.iter().all(|query| query.contains("10")));
        assert!(queries.contains("10 King Street West, Toronto, ON, M5V 1A1"));
        assert!(
            queries
                .iter()
                .any(|query| query.contains("King Street") && !query.contains("West")),
            "the street type is dropped or shortened"
        );
        assert!(queries.iter().any(|query| query.contains("Queen Bakery")));
        assert!(queries.iter().any(|query| query.contains('#')));
        assert!(queries.iter().any(|query| !query.contains("M5V")));
        assert!(queries.iter().any(|query| query.starts_with("Toronto")));
    }

    #[test]
    fn variants_of_repeated_locations_share_the_same_holdout() {
        let mut rows = Vec::new();
        for i in 0..10 {
            let mut point = row();
            point.geometry = point_geometry(-79.0 + f64::from(i), 43.0);
            rows.push(point.clone());
            point.address.street = Some("King St W".into());
            rows.push(point);
        }
        for seed in 0..10 {
            let reserved = holdout(&rows, seed).expect("locations");
            let (fit, held) = split(&reserved, (0..rows.len()).map(|i| vec![i / 2; 3]));
            assert_eq!(held.len(), 2 * 2 * 3);
            assert_eq!(held.len() + fit.len(), rows.len() * 3);
            assert!(held.iter().all(|location| !fit.contains(location)));
        }
    }

    fn held_out_rows(name: &str) -> (crate::test_support::TempDir, Options, Vec<String>) {
        let dir = crate::test_support::TempDir::new(name);
        let mut writer =
            crate::pack::fixture::PackFixture::create(dir.join("pack")).expect("writer");
        let mut lines = vec!["LON,LAT,NUMBER,STREET,CITY,POSTCODE".to_string()];
        for (index, street) in [
            "King Street West",
            "Queen Street East",
            "King Street East",
            "Queen Street West",
        ]
        .iter()
        .enumerate()
        {
            for number in 1..=20 {
                let lon = -79.0 + index as f64 * 0.01 + f64::from(number) * 0.0001;
                let mut record = row();
                record.address.number = number.to_string();
                record.address.street = Some(street.to_string());
                record.geometry = point_geometry(lon, 43.0);
                record.source = SourceProvenance::osm(
                    crate::record::ObjectType::Node,
                    i64::from(number) + 100 * index as i64,
                );
                writer.add(&record.into(), None).expect("address");
                if index < 2 && number % 2 == 0 {
                    lines.push(format!("{lon},43.0,{number},{street},Toronto,M5V 1A1"));
                }
            }
        }
        writer.finish().expect("finish");
        let csv = dir.join("held-out.csv");
        std::fs::write(&csv, lines.join("\n") + "\n").expect("csv");

        let options = Options {
            pack: dir.join("pack"),
            files: vec![AddressFile {
                dataset: "held-out".into(),
                path: csv,
                entry: None,
                area: None,
                excluded: Vec::new(),
                outlines: Vec::new(),
                meta: None,
            }],
            rows: 15,
            variants: 2,
            seed: 1,
            radius_m: 100.0,
        };
        (dir, options, lines)
    }

    #[test]
    fn fits_a_model_the_pack_then_rates_answers_with() {
        let (dir, options, lines) = held_out_rows("calibration");
        let report = run(&options).expect("calibrate");
        let json = serde_json::to_value(&report).expect("json");
        let keys = |value: &serde_json::Value| {
            let mut keys = value
                .as_object()
                .expect("object")
                .keys()
                .cloned()
                .collect::<Vec<_>>();
            keys.sort();
            keys
        };
        assert_eq!(
            keys(&json),
            [
                "fitted",
                "held_out",
                "held_out_brier",
                "held_out_countries",
                "model",
                "ranker"
            ]
        );
        for sample in ["fitted", "held_out"] {
            assert_eq!(
                keys(&json[sample]),
                ["correct", "examples", "queries", "rows"],
                "{sample}"
            );
        }
        let (fitted, held_out) = (&report.fitted, &report.held_out);
        assert_eq!((fitted.rows, held_out.rows), (12, 3));
        assert_eq!(report.ranker.held_out, options.variants * held_out.rows);
        assert_eq!((fitted.queries, held_out.queries), (12 * 3, 3 * 3));
        assert!(fitted.examples > 0);
        assert!(held_out.correct > 0 && held_out.correct < held_out.examples);
        assert!(fitted.correct > 0 && fitted.correct < fitted.examples);
        let countries = report.held_out_countries.values();
        assert_eq!(
            countries.fold((0, 0), |(examples, correct), country| {
                (examples + country.examples, correct + country.correct)
            }),
            (held_out.examples, held_out.correct)
        );
        assert!(report.model.is_file());
        assert!((0.0..=0.25).contains(&report.held_out_brier), "{report:?}");

        let searcher = TextSearcher::open(dir.join("pack")).expect("searcher");
        assert!(searcher.confidence_model().is_some());
        let hits = searcher
            .search(&TextSearchOptions::new("4 King Street West", 3))
            .expect("search");
        assert!(hits.iter().all(|hit| {
            hit.confidence
                .is_some_and(|confidence| (0.0..=1.0).contains(&confidence))
        }));
        let saved =
            [&report.ranker.model, &report.model].map(|path| std::fs::read(path).expect("model"));
        let misplaced = lines.join("\n").replace(",43.0,", ",44.0,");
        std::fs::write(&options.files[0].path, misplaced).expect("wrong coordinates");
        assert!(matches!(run(&options), Err(Error::BadOptions(_))));
        let repeated = std::iter::once(&lines[0])
            .chain(std::iter::repeat_n(&lines[1], options.rows))
            .cloned()
            .collect::<Vec<_>>();
        std::fs::write(&options.files[0].path, repeated.join("\n")).expect("repeated location");
        assert!(matches!(run(&options), Err(Error::BadOptions(_))));
        std::fs::write(&options.files[0].path, format!("{}\n", lines[0])).expect("empty csv");
        assert!(matches!(run(&options), Err(Error::BadOptions(_))));
        assert_eq!(
            saved,
            [&report.ranker.model, &report.model]
                .map(|path| std::fs::read(path).expect("unchanged model"))
        );
    }

    #[test]
    fn a_refused_model_is_replaced_by_a_new_fit() {
        let (dir, options, _) = held_out_rows("calibration-refused");
        let pack = pack::Reader::open(&options.pack).expect("pack");
        let path = Model::path(pack.path());
        let version_1 = serde_json::json!({
            "version": 1,
            "pack": format!("{:016x}", pack.container().fingerprint()),
            "features": [],
            "pooled": [],
            "countries": {},
        });
        std::fs::write(&path, version_1.to_string()).expect("version 1 model");
        assert_eq!(
            TextSearcher::open(dir.join("pack"))
                .expect_err("refused")
                .to_string(),
            format!(
                "Pack is inconsistent: {} is of another format version; run `geocode calibrate` on the Pack again",
                path.display()
            )
        );

        let report = run(&options).expect("calibrate");
        assert_eq!(report.model, path);
        let searcher = TextSearcher::open(dir.join("pack")).expect("searcher");
        assert!(searcher.confidence_model().is_some());
    }

    #[test]
    fn a_prefix_keeps_the_number_and_some_of_the_street() {
        let mut rng = SplitMix64(5);
        for _ in 0..50 {
            let prefix = typed_prefix(&row(), &mut rng).expect("prefix");
            assert!(prefix.starts_with("10 Kin"), "{prefix}");
            assert!("10 King Street West".starts_with(&prefix));
        }
    }
}
