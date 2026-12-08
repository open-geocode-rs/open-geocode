use std::{
    fs::{self, File},
    io::{self, BufWriter},
    path::{Path, PathBuf},
    time::Duration,
};

use serde::Deserialize;

use crate::{
    builder::addresses::{AddressFile, AddressSource, Coverage, Picked},
    error::{Error, IoPathExt, Result},
    licences::{self, OPENADDRESSES_PREFIX, Stated, Terms},
};

pub const TOKEN_VARIABLE: &str = "OA_TOKEN";
const API: &str = "https://batch.openaddresses.io/api";
const RETRY_WAITS: [Duration; 3] = [
    Duration::from_secs(2),
    Duration::from_secs(8),
    Duration::from_secs(30),
];

#[derive(Clone)]
pub struct OpenAddresses {
    token: String,
    cache: PathBuf,
    coverage: Coverage,
    non_commercial: bool,
}

impl std::fmt::Debug for OpenAddresses {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OpenAddresses")
            .field("cache", &self.cache)
            .field("coverage", &self.coverage)
            .field("non_commercial", &self.non_commercial)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct Source {
    pub source: String,
    #[serde(default)]
    pub name: String,
    pub job: u64,
    #[serde(default)]
    pub size: Option<u64>,
}

impl OpenAddresses {
    pub fn from_env(cache: impl Into<PathBuf>, coverage: Coverage) -> Result<Self> {
        let token = token().ok_or_else(|| {
            Error::BadOptions(
                format!(
                    "downloading OpenAddresses data needs an account: sign up at \
                         https://batch.openaddresses.io, create an API token and set \
                         {TOKEN_VARIABLE} to it"
                )
                .into(),
            )
        })?;
        Ok(Self {
            token,
            cache: cache.into(),
            coverage,
            non_commercial: false,
        })
    }

    pub fn non_commercial(mut self, non_commercial: bool) -> Self {
        self.non_commercial = non_commercial;
        self
    }

    fn sources(&self) -> Result<Vec<(Source, String)>> {
        let url = format!("{API}/data?layer=addresses");
        let listed: Vec<Source> = agent()
            .get(&url)
            .call()
            .map_err(|error| fetch_error(&url, error))?
            .body_mut()
            .read_json()
            .map_err(|error| fetch_error(&url, error))?;
        Ok(select(listed, &self.coverage))
    }

    fn cached(&self, source: &Source, extension: &str) -> PathBuf {
        self.cache
            .join(source.source.replace('/', "_"))
            .join(format!("{}.{extension}", source.job))
    }

    fn download(&self, source: &Source) -> Result<PathBuf> {
        let path = self.cached(source, "geojson.gz");
        if path.is_file() {
            return Ok(path);
        }
        let parent = path.parent().expect("cache files have a directory");
        fs::create_dir_all(parent).at("failed to create", parent)?;
        let url = format!("{API}/job/{}/output/source.geojson.gz", source.job);
        let partial = path.with_extension("gz.part");
        let mut waits = RETRY_WAITS.iter();
        loop {
            match self.fetch(&url, &partial) {
                Ok(()) => break,
                Err(Attempt::Final(error)) => return Err(error),
                Err(Attempt::Again(error)) => match waits.next() {
                    Some(wait) => std::thread::sleep(*wait),
                    None => return Err(error),
                },
            }
        }
        fs::rename(&partial, &path).at("failed to move", &partial)?;
        Ok(path)
    }

    fn fetch(&self, url: &str, partial: &Path) -> std::result::Result<(), Attempt> {
        let mut response = agent()
            .get(url)
            .header("Authorization", &format!("Bearer {}", self.token))
            .call()
            .map_err(|error| match error {
                ureq::Error::StatusCode(401 | 403) => Attempt::Final(Error::Fetch {
                    url: url.to_string(),
                    message: format!(
                        "OpenAddresses refused the token in {TOKEN_VARIABLE}: check it on \
                         https://batch.openaddresses.io"
                    ),
                }),
                ureq::Error::StatusCode(status) if status != 429 && status < 500 => {
                    Attempt::Final(fetch_error(url, error))
                }
                error => Attempt::Again(fetch_error(url, error)),
            })?;
        let mut file =
            BufWriter::new(File::create(partial).map_err(|error| {
                Attempt::Final(Error::io_path("failed to create", partial, error))
            })?);
        io::copy(&mut response.body_mut().as_reader(), &mut file)
            .map_err(|error| Attempt::Again(fetch_error(url, error)))?;
        file.into_inner()
            .map_err(|error| {
                Attempt::Final(Error::io_path(
                    "failed to write",
                    partial,
                    error.into_error(),
                ))
            })?
            .sync_all()
            .map_err(|error| Attempt::Final(Error::io_path("failed to write", partial, error)))
    }

    fn job_licence(&self, source: &Source) -> Result<Option<Stated>> {
        let path = self.cached(source, "job.json");
        if let Some(job) = cached_job(&path) {
            return Ok(job_licence(job.license));
        }
        let url = format!("{API}/job/{}", source.job);
        let text = agent()
            .get(&url)
            .call()
            .map_err(|error| fetch_error(&url, error))?
            .body_mut()
            .read_to_string()
            .map_err(|error| fetch_error(&url, error))?;
        let job = store_job(&path, &text).map_err(|error| match error {
            Error::BadInput(detail) => Error::BadInput(format!("{url}: {detail}")),
            other => other,
        })?;
        Ok(job_licence(job.license))
    }
}

impl AddressSource for OpenAddresses {
    fn pick(&self) -> Result<Picked> {
        let sources = self.sources()?;
        let Licensed { kept, left_out } = licensed(&sources, self.non_commercial, |source| {
            self.job_licence(source)
        })?;
        let files = kept
            .into_iter()
            .map(|(source, area, dataset)| {
                let clip = self.coverage.clip(&source_code(&source.source), area);
                Ok(AddressFile {
                    dataset,
                    path: self.download(source)?,
                    entry: None,
                    excluded: clip.excluded,
                    outlines: clip.outlines,
                    area: Some(area.clone()),
                    meta: None,
                })
            })
            .collect::<Result<_>>()?;
        Ok(Picked { files, left_out })
    }
}

fn job_licence(license: Option<serde_json::Value>) -> Option<Stated> {
    let filled = |value: Option<&serde_json::Value>| {
        value
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let stated = match license? {
        serde_json::Value::Object(terms) => Stated {
            text: filled(terms.get("text")),
            url: filled(terms.get("url")),
        },
        text @ serde_json::Value::String(_) => Stated {
            text: filled(Some(&text)),
            url: None,
        },
        _ => return None,
    };
    (stated.text.is_some() || stated.url.is_some()).then_some(stated)
}

fn cached_job(path: &Path) -> Option<Job> {
    let text = fs::read_to_string(path).ok()?;
    if let Ok(job) = serde_json::from_str(&text) {
        Some(job)
    } else {
        let _ = fs::remove_file(path);
        None
    }
}

fn store_job(path: &Path, text: &str) -> Result<Job> {
    let job: Job = serde_json::from_str(text)
        .map_err(|error| Error::BadInput(format!("not an OpenAddresses job: {error}")))?;
    let parent = path.parent().expect("cache files have a directory");
    fs::create_dir_all(parent).at("failed to create", parent)?;
    let partial = path.with_extension("json.part");
    fs::write(&partial, text).at("failed to write", &partial)?;
    fs::rename(&partial, path).at("failed to write", path)?;
    Ok(job)
}

#[derive(Debug, Deserialize)]
struct Job {
    #[serde(default)]
    license: Option<serde_json::Value>,
}

fn licensed(
    sources: &[(Source, String)],
    non_commercial: bool,
    mut stated: impl FnMut(&Source) -> Result<Option<Stated>>,
) -> Result<Licensed<'_>> {
    let mut kept = Vec::new();
    let mut left_out = Vec::new();
    for (source, area) in sources {
        let dataset = dataset_of(source, sources);
        let licence =
            stated(source)?.unwrap_or_else(|| licences::pinned(&source.source, &source.name));
        let terms = licences::judge(&source.source, &licence);
        if terms.taken(non_commercial) {
            kept.push((source, area, dataset));
            continue;
        }
        let quoted: String = licence
            .text
            .as_deref()
            .or_else(|| licence.url.as_deref()?.split(['?', '#']).next())
            .unwrap_or_default()
            .chars()
            .take(80)
            .collect();
        left_out.push(match terms {
            Terms::NonCommercial => format!(
                "{dataset} left out: its licence forbids commercial use (\"{quoted}\"); \
                 --openaddresses-non-commercial takes it for a non-commercial Pack"
            ),
            _ => format!("{dataset} left out: its licence forbids serving it (\"{quoted}\")"),
        });
    }
    Ok(Licensed { kept, left_out })
}

struct Licensed<'a> {
    kept: Vec<(&'a Source, &'a String, String)>,
    left_out: Vec<String>,
}

fn dataset_of(source: &Source, sources: &[(Source, String)]) -> String {
    let shared = sources
        .iter()
        .filter(|(other, _)| other.source == source.source)
        .count()
        > 1;
    if shared {
        format!("{OPENADDRESSES_PREFIX}{}/{}", source.source, source.name)
    } else {
        format!("{OPENADDRESSES_PREFIX}{}", source.source)
    }
}

#[derive(Debug, Clone)]
pub struct Collection {
    path: PathBuf,
    coverage: Coverage,
    non_commercial: bool,
}

#[derive(Debug, Deserialize)]
struct EntryMeta {
    source_name: String,
    layer: String,
    #[serde(default)]
    name: String,
    id: u64,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    license: Option<serde_json::Value>,
}

impl Collection {
    pub fn new(path: impl Into<PathBuf>, coverage: Coverage) -> Self {
        Self {
            path: path.into(),
            coverage,
            non_commercial: false,
        }
    }

    pub fn non_commercial(mut self, non_commercial: bool) -> Self {
        self.non_commercial = non_commercial;
        self
    }

    fn listed(&self) -> Result<Vec<(Source, String, Option<Stated>)>> {
        let file = File::open(&self.path).at("failed to open", &self.path)?;
        let bad = |detail: String| Error::BadInput(format!("{}: {detail}", self.path.display()));
        let mut archive = zip::ZipArchive::new(io::BufReader::new(file))
            .map_err(|error| bad(format!("not a readable zip archive: {error}")))?;
        let mut metas = Vec::new();
        for name in archive.file_names() {
            let name = name.map_err(|error| bad(format!("unreadable entry name: {error}")))?;
            if name.ends_with(".geojson.meta") {
                metas.push(name.into_owned());
            }
        }
        let mut listed = Vec::new();
        for meta in metas {
            let entry = meta.trim_end_matches(".meta").to_string();
            if archive.index_for_name(&entry).is_none() {
                continue;
            }
            let read = archive
                .by_name(&meta)
                .map_err(|error| bad(format!("cannot read {meta}: {error}")))?;
            let meta: EntryMeta = serde_json::from_reader(read)
                .map_err(|error| bad(format!("{meta} is not an OpenAddresses job: {error}")))?;
            if meta.layer != "addresses" {
                continue;
            }
            listed.push((
                Source {
                    source: meta.source_name,
                    name: meta.name,
                    job: meta.id,
                    size: meta.size,
                },
                entry,
                job_licence(meta.license),
            ));
        }
        Ok(listed)
    }
}

impl AddressSource for Collection {
    fn pick(&self) -> Result<Picked> {
        let listed = self.listed()?;
        let sources = select(
            listed.iter().map(|(source, _, _)| source.clone()).collect(),
            &self.coverage,
        );
        let entries = listed
            .into_iter()
            .map(|(source, entry, licence)| {
                (
                    (source.source.clone(), source.name.clone(), source.job),
                    (entry, licence),
                )
            })
            .collect::<std::collections::HashMap<_, _>>();
        let key = |source: &Source| (source.source.clone(), source.name.clone(), source.job);
        let Licensed { kept, left_out } = licensed(&sources, self.non_commercial, |source| {
            Ok(entries
                .get(&key(source))
                .and_then(|(_, licence)| licence.clone()))
        })?;
        let files = kept
            .into_iter()
            .filter_map(|(source, area, dataset)| {
                let (entry, _) = entries.get(&key(source))?;
                let clip = self.coverage.clip(&source_code(&source.source), area);
                Some(AddressFile {
                    dataset,
                    path: self.path.clone(),
                    entry: Some(entry.clone()),
                    excluded: clip.excluded,
                    outlines: clip.outlines,
                    area: Some(area.clone()),
                    meta: None,
                })
            })
            .collect();
        Ok(Picked { files, left_out })
    }
}

pub fn token() -> Option<String> {
    let found = std::env::var(TOKEN_VARIABLE)
        .ok()
        .filter(|token| !token.trim().is_empty())
        .or_else(|| {
            let text = fs::read_to_string(".env").ok()?;
            dotenv_value(&text, TOKEN_VARIABLE)
        })?;
    let token = found.trim();
    (!token.is_empty()).then(|| token.to_string())
}

fn dotenv_value(text: &str, name: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let line = line.trim();
        let line = line.strip_prefix("export ").unwrap_or(line);
        let (key, value) = line.split_once('=')?;
        if key.trim() != name {
            return None;
        }
        let value = value.trim();
        let unquoted = ['"', '\''].iter().find_map(|quote| {
            value
                .strip_prefix(*quote)
                .and_then(|value| value.strip_suffix(*quote))
        });
        Some(unquoted.unwrap_or(value).to_string())
    })
}

fn select(mut listed: Vec<Source>, coverage: &Coverage) -> Vec<(Source, String)> {
    listed.sort_by(|left, right| {
        (&left.source, &left.name)
            .cmp(&(&right.source, &right.name))
            .then(right.job.cmp(&left.job))
    });
    listed.dedup_by(|later, earlier| later.source == earlier.source && later.name == earlier.name);
    listed
        .into_iter()
        .filter_map(|source| Some((area_of(&source_code(&source.source), coverage)?, source)))
        .map(|(area, source)| (source, area))
        .collect()
}

fn area_of(code: &str, coverage: &Coverage) -> Option<String> {
    coverage.take(code)
}

pub fn source_code(source: &str) -> String {
    let mut parts = source.split('/');
    let country = parts.next().unwrap_or_default().to_ascii_uppercase();
    match (parts.next(), parts.next()) {
        (Some(region), Some(_)) => format!("{country}-{}", region.to_ascii_uppercase()),
        _ => country,
    }
}

pub(crate) fn country_of(code: &str) -> &str {
    code.split_once('-').map_or(code, |(country, _)| country)
}

pub fn inside(code: &str, named: &str) -> bool {
    code == named
        || (!named.contains('-')
            && code
                .strip_prefix(named)
                .is_some_and(|rest| rest.starts_with('-')))
}

pub fn above(code: &str, named: &str) -> bool {
    named.contains('-') && code == country_of(named)
}

enum Attempt {
    Again(Error),
    Final(Error),
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_response(Some(Duration::from_secs(60)))
        .user_agent(concat!(
            "open-geocode/",
            env!("CARGO_PKG_VERSION"),
            " (+https://github.com/open-geocode-rs/open-geocode)"
        ))
        .build()
        .into()
}

fn fetch_error(url: &str, error: impl std::fmt::Display) -> Error {
    Error::Fetch {
        url: url.to_string(),
        message: error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use crate::test_support::TempDir;

    use super::*;
    use crate::builder::addresses::Clip;

    fn source(name: &str, job: u64) -> Source {
        Source {
            source: name.to_string(),
            name: "addresses".to_string(),
            job,
            size: None,
        }
    }

    #[test]
    fn reads_the_token_line_of_a_dotenv_file() {
        let text = "# OA_TOKEN=commented\nOTHER=1\nexport OA_TOKEN = \"oa.abc\"\n";
        assert_eq!(
            dotenv_value(text, TOKEN_VARIABLE).as_deref(),
            Some("oa.abc")
        );
        assert_eq!(
            dotenv_value("OA_TOKEN='oa.x'", TOKEN_VARIABLE).as_deref(),
            Some("oa.x")
        );
        assert_eq!(dotenv_value("OA_TOKENS=1", TOKEN_VARIABLE), None);
    }

    fn listed() -> Vec<Source> {
        vec![
            source("au/countrywide", 7),
            source("au/nsw/statewide", 3),
            source("ca/countrywide", 4),
            source("ca/on/city_of_toronto", 5),
            source("ca/on/city_of_ottawa", 6),
            source("ca/on/city_of_ottawa", 9),
            source("ca/qc/montreal", 2),
            source("cat/x", 1),
            source("nz/countrywide", 2),
            source("us/ny/nyc", 8),
        ]
    }

    fn within(area: &str, sources: &[(&str, u64)]) -> Vec<(Source, String)> {
        sources
            .iter()
            .map(|(name, job)| (source(name, *job), area.to_string()))
            .collect()
    }

    fn codes(codes: &[&str]) -> Coverage {
        Coverage::named(codes.iter().map(ToString::to_string))
    }

    #[test]
    fn takes_every_source_of_a_country_covered_whole_countrywide_or_not() {
        let coverage = codes(&["AU", "US"]);
        let mut expected = within("AU", &[("au/countrywide", 7), ("au/nsw/statewide", 3)]);
        expected.extend(within("US", &[("us/ny/nyc", 8)]));
        assert_eq!(select(listed(), &coverage), expected);
    }

    #[test]
    fn a_region_takes_its_own_sources_and_its_countrys_clipped_to_the_region() {
        assert_eq!(
            select(listed(), &codes(&["CA-ON"])),
            within(
                "CA-ON",
                &[
                    ("ca/countrywide", 4),
                    ("ca/on/city_of_ottawa", 9),
                    ("ca/on/city_of_toronto", 5)
                ]
            ),
            "not ca/qc/montreal"
        );
    }

    #[test]
    fn a_source_two_named_regions_take_is_clipped_to_their_country() {
        let mut expected = within("CA", &[("ca/countrywide", 4)]);
        expected.extend(within(
            "CA-ON",
            &[("ca/on/city_of_ottawa", 9), ("ca/on/city_of_toronto", 5)],
        ));
        expected.extend(within("CA-QC", &[("ca/qc/montreal", 2)]));
        assert_eq!(select(listed(), &codes(&["CA-ON", "CA-QC"])), expected);
    }

    #[test]
    fn the_world_takes_every_source_clipped_to_its_country() {
        let selected = select(listed(), &Coverage::World)
            .into_iter()
            .map(|(source, area)| (source.source, area))
            .collect::<Vec<_>>();
        assert_eq!(
            selected,
            [
                ("au/countrywide", "AU"),
                ("au/nsw/statewide", "AU"),
                ("ca/countrywide", "CA"),
                ("ca/on/city_of_ottawa", "CA"),
                ("ca/on/city_of_toronto", "CA"),
                ("ca/qc/montreal", "CA"),
                ("cat/x", "CAT"),
                ("nz/countrywide", "NZ"),
                ("us/ny/nyc", "US"),
            ]
            .map(|(source, area)| (source.to_string(), area.to_string()))
        );
    }

    #[test]
    fn each_catalog_region_takes_the_sources_the_catalog_counts_for_it() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("catalog");
        let read = |name: &str| -> serde_json::Value {
            serde_json::from_slice(&fs::read(root.join(name)).expect("catalog file"))
                .expect("catalog json")
        };
        let listed = read("upstream/openaddresses.json")["datasets"]
            .as_array()
            .expect("datasets")
            .iter()
            .map(|dataset| Source {
                name: dataset["name"].as_str().expect("name").to_string(),
                ..source(dataset["source"].as_str().expect("source"), 0)
            })
            .collect::<Vec<_>>();
        let codes = select(listed, &Coverage::World)
            .into_iter()
            .map(|(listed, _)| source_code(&listed.source))
            .collect::<Vec<_>>();
        let counted = |block: &serde_json::Value, field: &str| block[field].as_u64().unwrap_or(0);
        let tree = crate::regions::tree();
        let catalog = read("regions.json");
        let regions = catalog["regions"].as_array().expect("regions");
        assert_eq!(regions.len(), 555);
        for region in regions {
            let id = region["id"].as_str().expect("id");
            let block = &region["openaddresses"];
            let coverage = tree.coverage(tree.get(id).expect("region"));
            assert_eq!(
                codes
                    .iter()
                    .filter(|code| area_of(code, &coverage).is_some())
                    .count() as u64,
                counted(block, "sources") + counted(block, "partial_sources"),
                "{id}"
            );
        }
    }

    fn territories() -> Vec<Source> {
        [
            "ca/countrywide",
            "fr/countrywide",
            "fr/pm/statewide",
            "us/ca/san_francisco",
            "us/il/cook",
            "us/pr/statewide",
            "us/tx/harris",
            "vi/statewide",
        ]
        .into_iter()
        .map(|name| source(name, 1))
        .collect()
    }

    fn selected_by(coverage: &Coverage) -> Vec<(String, String)> {
        select(territories(), coverage)
            .into_iter()
            .map(|(source, area)| (source.source, area))
            .collect()
    }

    fn pairs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(source, area)| (source.to_string(), area.to_string()))
            .collect()
    }

    #[test]
    fn a_catalog_region_takes_the_territories_its_extract_holds_and_none_it_lacks() {
        let tree = crate::regions::tree();
        let region = |id: &str| tree.coverage(tree.get(id).expect("region"));
        assert_eq!(
            selected_by(&region("us")),
            pairs(&[
                ("us/ca/san_francisco", "US"),
                ("us/il/cook", "US"),
                ("us/tx/harris", "US")
            ]),
            "the us extract holds no Puerto Rico"
        );
        assert_eq!(
            selected_by(&region("us/california/norcal")),
            pairs(&[("us/ca/san_francisco", "US")]),
            "a cut through California takes California, not Texas"
        );
        assert_eq!(
            region("us/california/norcal").clip("US-CA", "US"),
            Clip {
                excluded: Vec::new(),
                outlines: vec!["norcal".to_owned()],
            },
            "and keeps its rows inside its own outline"
        );
        assert_eq!(
            selected_by(&region("canada")),
            pairs(&[
                ("ca/countrywide", "CA"),
                ("fr/countrywide", "FR-PM"),
                ("fr/pm/statewide", "FR-PM")
            ]),
            "the canada extract holds Saint Pierre and Miquelon"
        );
        assert_eq!(
            selected_by(&region("us").join(region("us/puerto-rico"))),
            pairs(&[
                ("us/ca/san_francisco", "US"),
                ("us/il/cook", "US"),
                ("us/pr/statewide", "US-PR"),
                ("us/tx/harris", "US")
            ]),
            "naming Puerto Rico takes it back"
        );
    }

    fn us() -> Coverage {
        codes(&["US"])
    }

    fn judged(
        sources: &[(Source, String)],
        non_commercial: bool,
        stated: impl Fn(&Source) -> Option<Stated>,
    ) -> (Vec<String>, Vec<String>) {
        let Licensed { kept, left_out } =
            licensed(sources, non_commercial, |source| Ok(stated(source))).expect("judged");
        (
            kept.into_iter().map(|(_, _, dataset)| dataset).collect(),
            left_out,
        )
    }

    #[test]
    fn a_renamed_data_set_is_judged_by_its_sources_licence() {
        let sources = select(
            vec![
                Source {
                    name: "renamed".to_string(),
                    ..source("us/wa/spokane", 4)
                },
                source("us/ny/nyc", 8),
            ],
            &us(),
        );
        let (kept, left_out) = judged(&sources, false, |_| None);
        assert_eq!(kept, ["openaddresses:us/ny/nyc"]);
        assert_eq!(
            left_out,
            [
                "openaddresses:us/wa/spokane left out: its licence forbids commercial use (\"CC BY-NC-SA 4.0\"); --openaddresses-non-commercial takes it for a non-commercial Pack"
            ]
        );
        let (kept, left_out) = judged(&sources, true, |_| None);
        assert_eq!(
            kept,
            ["openaddresses:us/ny/nyc", "openaddresses:us/wa/spokane"],
            "a non-commercial Pack takes Spokane"
        );
        assert_eq!(left_out, Vec::<String>::new());
    }

    #[test]
    fn the_licence_a_job_states_now_decides_over_the_pinned_one() {
        let sources = select(
            vec![source("us/wa/spokane", 4), source("us/ny/nyc", 8)],
            &us(),
        );
        let (kept, left_out) = judged(&sources, false, |source| match source.source.as_str() {
            "us/wa/spokane" => Some(Stated {
                text: Some("CC0 1.0".to_string()),
                url: None,
            }),
            _ => Some(Stated {
                text: Some("All rights reserved".to_string()),
                url: None,
            }),
        });
        assert_eq!(kept, ["openaddresses:us/wa/spokane"], "now CC0");
        assert_eq!(
            left_out,
            [
                "openaddresses:us/ny/nyc left out: its licence forbids serving it (\"All rights reserved\")"
            ]
        );
        let (kept, _) = judged(&sources, true, |source| {
            (source.source == "us/ny/nyc").then(|| Stated {
                text: Some("All rights reserved".to_string()),
                url: None,
            })
        });
        assert_eq!(
            kept,
            ["openaddresses:us/wa/spokane"],
            "a restricted data set stays out of a non-commercial Pack"
        );
    }

    fn collection(dir: &Path) -> PathBuf {
        collection_with(dir, &[])
    }

    fn collection_with(dir: &Path, licensed: &[(&str, u64, &str)]) -> PathBuf {
        use std::io::Write;
        let path = dir.join("collection.zip");
        let mut zip = zip::ZipWriter::new(File::create(&path).expect("zip"));
        let deflated = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        let feature = |number: &str, street: &str, lon: f64| {
            format!(
                "{{\"type\":\"Feature\",\"properties\":{{\"number\":\"{number}\",\"street\":\"{street}\",\"city\":\"Wellington\"}},\"geometry\":{{\"type\":\"Point\",\"coordinates\":[{lon},-41.29]}}}}\n"
            )
        };
        let entries = [
            (
                "nz/countrywide-addresses-country",
                "nz/countrywide",
                "addresses",
                7,
                feature("1", "Lambton Quay", 174.77) + &feature("3", "Lambton Quay", 174.771),
            ),
            (
                "nz/countrywide-parcels-country",
                "nz/countrywide",
                "parcels",
                8,
                feature("9", "Parcel", 174.7),
            ),
            (
                "au/countrywide-addresses-country",
                "au/countrywide",
                "addresses",
                9,
                feature("5", "George Street", 151.2),
            ),
        ];
        for (name, source, layer, job, body) in entries {
            zip.start_file(format!("{name}.geojson"), deflated)
                .expect("entry");
            zip.write_all(body.as_bytes()).expect("write");
            zip.start_file(format!("{name}.geojson.meta"), deflated)
                .expect("meta");
            write!(
                zip,
                "{{\"id\":{job},\"source_name\":\"{source}\",\"layer\":\"{layer}\",\"name\":\"country\"}}"
            )
            .expect("write");
        }
        for (source, job, license) in licensed {
            let name = format!("{}-addresses-county", source.replace('/', "-"));
            zip.start_file(format!("{name}.geojson"), deflated)
                .expect("entry");
            zip.write_all(feature("2", "Main Street", -117.4).as_bytes())
                .expect("write");
            zip.start_file(format!("{name}.geojson.meta"), deflated)
                .expect("meta");
            write!(
                zip,
                "{{\"id\":{job},\"source_name\":\"{source}\",\"layer\":\"addresses\",\"name\":\"county\",\"license\":{license}}}"
            )
            .expect("write");
        }
        zip.finish().expect("finish");
        path
    }

    #[test]
    fn reads_the_address_entries_of_the_covered_countries_from_a_collection() {
        let dir = TempDir::new("collection");
        let files = Collection::new(collection(&dir), codes(&["NZ"]))
            .pick()
            .expect("files")
            .files;
        assert_eq!(
            files.len(),
            1,
            "only New Zealand's address layer: {files:?}"
        );
        assert_eq!(files[0].dataset, "openaddresses:nz/countrywide");
        assert_eq!(files[0].area.as_deref(), Some("NZ"));
        assert_eq!(
            files[0].entry.as_deref(),
            Some("nz/countrywide-addresses-country.geojson")
        );
        let mut streets = Vec::new();
        let report = crate::builder::addresses::read_file(&files[0], |record| {
            streets.push((record.address.number, record.address.street));
            Ok(None)
        })
        .expect("read");
        assert_eq!(report.rows, 2);
        assert!(
            report.bytes > 0
                && report
                    .path
                    .ends_with("!nz/countrywide-addresses-country.geojson")
        );
        assert_eq!(
            streets,
            [
                ("1".to_string(), Some("Lambton Quay".to_string())),
                ("3".to_string(), Some("Lambton Quay".to_string())),
            ]
        );
    }

    #[test]
    fn a_collection_leaves_out_the_entries_whose_job_licence_a_build_does_not_take() {
        let dir = TempDir::new("collection");
        let archive = collection_with(
            &dir,
            &[
                (
                    "us/wa/spokane",
                    11,
                    r#"{"text":"CC BY-NC-SA 4.0","url":"https://creativecommons.org/licenses/by-nc-sa/4.0/"}"#,
                ),
                (
                    "us/ia/linn",
                    12,
                    r#""No person shall sell, give, reproduce""#,
                ),
                ("us/ia/polk", 13, "false"),
            ],
        );
        let datasets = |picked: &Picked| {
            picked
                .files
                .iter()
                .map(|file| file.dataset.clone())
                .collect::<Vec<_>>()
        };
        let picked = Collection::new(&archive, us()).pick();
        let picked = picked.expect("picked");
        assert_eq!(datasets(&picked), ["openaddresses:us/ia/polk"]);
        assert_eq!(
            picked.left_out,
            [
                "openaddresses:us/ia/linn left out: its licence forbids serving it (\"No person shall sell, give, reproduce\")",
                "openaddresses:us/wa/spokane left out: its licence forbids commercial use (\"CC BY-NC-SA 4.0\"); --openaddresses-non-commercial takes it for a non-commercial Pack"
            ]
        );
        let dir = TempDir::new("collection");
        let archive = collection_with(
            &dir,
            &[
                ("us/wa/spokane", 11, r#"{"text":"CC BY-NC-SA 4.0"}"#),
                (
                    "us/ia/linn",
                    12,
                    r#""No person shall sell, give, reproduce""#,
                ),
            ],
        );
        let picked = Collection::new(&archive, us()).non_commercial(true).pick();
        let picked = picked.expect("picked");
        assert_eq!(datasets(&picked), ["openaddresses:us/wa/spokane"]);
        assert_eq!(
            picked.left_out,
            [
                "openaddresses:us/ia/linn left out: its licence forbids serving it (\"No person shall sell, give, reproduce\")"
            ]
        );
    }

    #[test]
    fn reads_a_job_licence_in_every_shape_openaddresses_writes() {
        let read = |json: &str| job_licence(serde_json::from_str(json).expect("json"));
        assert_eq!(
            read(
                r#"{"text":"CC BY-NC-SA 4.0","url":"https://creativecommons.org/licenses/by-nc-sa/4.0/","attribution":true}"#
            ),
            Some(Stated {
                text: Some("CC BY-NC-SA 4.0".to_string()),
                url: Some("https://creativecommons.org/licenses/by-nc-sa/4.0/".to_string()),
            })
        );
        assert_eq!(
            read(r#""Public Domain""#),
            Some(Stated {
                text: Some("Public Domain".to_string()),
                url: None,
            })
        );
        assert_eq!(read("false"), None, "a job of a source that states none");
        assert_eq!(read(r#"{"text":" ","attribution":false}"#), None);
        assert_eq!(job_licence(None), None);
    }

    #[test]
    fn a_job_record_is_cached_only_once_it_reads_as_one() {
        let dir = TempDir::new("job");
        let path = dir.join("us_wa_spokane").join("42.job.json");
        let cut_off = store_job(&path, r#"{"license":"#);
        let missing = path.exists();
        let stored = store_job(&path, r#"{"id":42,"license":{"text":"CC BY-NC-SA 4.0"}}"#);
        let reread = cached_job(&path).map(|job| job_licence(job.license));
        fs::write(&path, r#"{"license":"#).expect("garble the cache");
        let garbled = cached_job(&path).is_none();
        let removed = !path.exists();
        assert_eq!(
            cut_off.err().map(|error| error.to_string()),
            Some(
                "not an OpenAddresses job: EOF while parsing a value at line 1 column 11"
                    .to_string()
            )
        );
        assert!(!missing, "a cut-off reply is never cached");
        let spokane = Some(Some(Stated {
            text: Some("CC BY-NC-SA 4.0".to_string()),
            url: None,
        }));
        assert_eq!(stored.ok().map(|job| job_licence(job.license)), spokane);
        assert_eq!(reread, spokane);
        assert!(
            garbled && removed,
            "a garbled cache is dropped and asked again"
        );
    }
}
