use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum NamedLevel {
    Street,
    Postcode,
    Neighbourhood,
    Sublocality,
    Locality,
    Subdistrict,
    District,
    Subregion,
    Region,
    Country,
}

impl NamedLevel {
    pub(crate) const AREAS: [NamedLevel; 8] = [
        NamedLevel::Neighbourhood,
        NamedLevel::Sublocality,
        NamedLevel::Locality,
        NamedLevel::Subdistrict,
        NamedLevel::District,
        NamedLevel::Subregion,
        NamedLevel::Region,
        NamedLevel::Country,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            NamedLevel::Street => "street",
            NamedLevel::Postcode => "postcode",
            NamedLevel::Neighbourhood => "neighbourhood",
            NamedLevel::Sublocality => "sublocality",
            NamedLevel::Locality => "locality",
            NamedLevel::Subdistrict => "subdistrict",
            NamedLevel::District => "district",
            NamedLevel::Subregion => "subregion",
            NamedLevel::Region => "region",
            NamedLevel::Country => "country",
        }
    }

    pub(crate) fn key(self, name: &str) -> String {
        match self {
            NamedLevel::Postcode => compact_key(name),
            _ => name_key(name),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Level {
    House,
    #[serde(untagged)]
    Named(NamedLevel),
}

impl Level {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Level::House => "house",
            Level::Named(level) => level.name(),
        }
    }
}

pub(crate) fn name_key(name: &str) -> String {
    name.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

pub(crate) fn compact_key(text: &str) -> String {
    text.split_whitespace().collect::<String>().to_lowercase()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Group {
    InBuilding,
    Road,
    OpenLand,
    Countryside,
    Border,
}

impl Group {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Group::InBuilding => "in_building",
            Group::Road => "road",
            Group::OpenLand => "open_land",
            Group::Countryside => "countryside",
            Group::Border => "border",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Outlines {
    Official,
    Osm,
}

impl Outlines {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Outlines::Official => "official",
            Outlines::Osm => "osm",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Source {
    pub name: String,
    pub publisher: String,
    pub licence: String,
    pub attribution: String,
    pub url: String,
    pub release: String,
    pub files: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Meta {
    pub name: String,
    pub version: u32,
    pub country: String,
    pub outlines: Outlines,
    pub levels: BTreeMap<Level, String>,
    pub sources: Vec<Source>,
    pub rebuild: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct House {
    pub street: String,
    pub number: String,
}

impl House {
    pub(crate) fn matches(&self, street: &str, number: &str) -> bool {
        name_key(&self.street) == name_key(street)
            && compact_key(&self.number) == compact_key(number)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Named {
    pub id: String,
    pub names: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub(crate) struct Truth {
    #[serde(default)]
    pub house: Option<Vec<House>>,
    #[serde(flatten)]
    pub named: BTreeMap<NamedLevel, Vec<Named>>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Point {
    pub id: String,
    pub lon: f64,
    pub lat: f64,
    pub group: Group,
    pub truth: Truth,
}

impl Point {
    pub(crate) fn graded(&self) -> impl Iterator<Item = Level> + '_ {
        self.truth
            .house
            .iter()
            .map(|_| Level::House)
            .chain(self.truth.named.keys().map(|&l| Level::Named(l)))
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Fixture {
    pub meta: Meta,
    pub points: Vec<Point>,
}

pub(crate) fn load(path: &Path) -> Result<Fixture> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let fixture: Fixture =
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    fixture
        .check()
        .with_context(|| format!("checking {}", path.display()))?;
    Ok(fixture)
}

pub(crate) fn fixture_paths(dir: &Path) -> Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
    };
    let mut paths = entries
        .map(|e| Ok(e?.path()))
        .collect::<std::io::Result<Vec<PathBuf>>>()
        .with_context(|| format!("reading {}", dir.display()))?;
    paths.retain(|p| p.extension().is_some_and(|e| e == "json"));
    paths.sort();
    Ok(paths)
}

pub(crate) fn load_all(paths: &[PathBuf]) -> Result<Vec<Fixture>> {
    let fixtures = paths.iter().map(|p| load(p)).collect::<Result<Vec<_>>>()?;
    let mut seen = BTreeSet::new();
    for f in &fixtures {
        ensure!(
            seen.insert((&f.meta.name, f.meta.version)),
            "two truth fixtures are {} version {}",
            f.meta.name,
            f.meta.version
        );
    }
    Ok(fixtures)
}

fn filled(what: &str, value: &str) -> Result<()> {
    ensure!(!value.trim().is_empty(), "{what} is empty");
    Ok(())
}

fn check_fixture_name(name: &str) -> Result<()> {
    filled("meta.name", name)?;
    let base = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ');
    let base = base.to_ascii_uppercase();
    let device = matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || base
            .strip_prefix("COM")
            .or_else(|| base.strip_prefix("LPT"))
            .is_some_and(|suffix| {
                matches!(
                    suffix,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            });
    ensure!(
        !device
            && !name.ends_with(['.', ' '])
            && !name.chars().any(|c| c.is_control()
                || matches!(c, '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*')),
        "meta.name {name:?} must be a portable filename component"
    );
    Ok(())
}

impl Fixture {
    fn check(&self) -> Result<()> {
        let m = &self.meta;
        check_fixture_name(&m.name)?;
        filled("meta.rebuild", &m.rebuild)?;
        ensure!(
            m.country.len() == 2 && m.country.bytes().all(|b| b.is_ascii_uppercase()),
            "meta.country {:?} is not an ISO 3166-1 alpha-2 code such as NL",
            m.country
        );
        ensure!(
            !m.sources.is_empty(),
            "meta.sources is empty: name every data set the truth comes from"
        );
        for (i, s) in m.sources.iter().enumerate() {
            for (field, value) in [
                ("name", &s.name),
                ("publisher", &s.publisher),
                ("licence", &s.licence),
                ("attribution", &s.attribution),
                ("url", &s.url),
                ("release", &s.release),
            ] {
                filled(&format!("meta.sources[{i}].{field}"), value)?;
            }
            ensure!(
                !s.files.is_empty(),
                "meta.sources[{i}].files is empty: list each input file with its sha256"
            );
        }
        ensure!(!self.points.is_empty(), "the fixture has no points");
        let mut ids = BTreeSet::new();
        for p in &self.points {
            filled("a point id", &p.id)?;
            ensure!(ids.insert(&p.id), "point {} appears twice", p.id);
            ensure!(
                p.lon.is_finite()
                    && p.lat.is_finite()
                    && (-180.0..=180.0).contains(&p.lon)
                    && (-90.0..=90.0).contains(&p.lat),
                "point {} lies at {}, {}, off the map",
                p.id,
                p.lon,
                p.lat
            );
            for level in p.graded() {
                ensure!(
                    m.levels.contains_key(&level),
                    "point {} grades {} but meta.levels does not say where its truth comes from",
                    p.id,
                    level.name()
                );
            }
            for h in p.truth.house.iter().flatten() {
                filled(&format!("point {} house street", p.id), &h.street)?;
                filled(&format!("point {} house number", p.id), &h.number)?;
            }
            for (level, areas) in &p.truth.named {
                for a in areas {
                    filled(&format!("point {} {} id", p.id, level.name()), &a.id)?;
                    if a.names.is_empty() || a.names.iter().any(|n| n.trim().is_empty()) {
                        bail!("point {} {} {} has an empty name", p.id, level.name(), a.id);
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const FIXTURE: &str = r#"{
 "meta": {
  "name": "nl-official",
  "version": 1,
  "country": "NL",
  "outlines": "official",
  "levels": {"house": "BAG panden and verblijfsobjecten", "postcode": "PC6", "locality": "gemeenten"},
  "sources": [{"name": "BAG", "publisher": "Kadaster", "licence": "CC0 1.0",
   "attribution": "Kadaster", "url": "https://example.invalid/bag.zip", "release": "2026-11-08",
   "files": {"bag.zip": "00"}}],
  "rebuild": "python3 bench/reverse/truth/prepare_nl.py"
 },
 "points": [
  {"id": "a", "lon": 4.8926, "lat": 52.3731, "group": "in_building",
   "truth": {"house": [{"street": "Dam", "number": "1"}], "postcode": [{"id": "1012JS", "names": ["1012 JS"]}],
    "locality": [{"id": "GM0363", "names": ["Amsterdam"]}]}},
  {"id": "b", "lon": 3.3, "lat": 52.0, "group": "border", "truth": {"locality": []}}
 ]
}"#;

    fn parse(text: &str) -> Result<Fixture> {
        let f: Fixture = serde_json::from_str(text)?;
        f.check()?;
        Ok(f)
    }

    #[test]
    fn a_fixture_reads_its_levels_and_keeps_missing_apart_from_empty() {
        let f = parse(FIXTURE).unwrap();
        assert_eq!(f.meta.country, "NL");
        assert_eq!(f.meta.outlines, Outlines::Official);
        let a = &f.points[0];
        assert_eq!(
            a.graded().collect::<Vec<_>>(),
            [
                Level::House,
                Level::Named(NamedLevel::Postcode),
                Level::Named(NamedLevel::Locality)
            ]
        );
        let b = &f.points[1];
        assert_eq!(b.truth.house, None);
        assert_eq!(b.truth.named[&NamedLevel::Locality], []);
        assert!(!b.truth.named.contains_key(&NamedLevel::Postcode));
    }

    #[test]
    fn a_fixture_is_refused_with_the_field_at_fault() {
        let cases = [
            (
                FIXTURE.replace("\"NL\"", "\"nl\""),
                "meta.country \"nl\" is not an ISO 3166-1 alpha-2 code such as NL",
            ),
            (
                FIXTURE.replace("\"CC0 1.0\"", "\" \""),
                "meta.sources[0].licence is empty",
            ),
            (
                FIXTURE.replace("\"id\": \"b\"", "\"id\": \"a\""),
                "point a appears twice",
            ),
            (
                FIXTURE.replace("\"lon\": 3.3", "\"lon\": 300.0"),
                "point b lies at 300, 52, off the map",
            ),
            (
                FIXTURE.replace("\"locality\": \"gemeenten\"", "\"region\": \"provincies\""),
                "point a grades locality but meta.levels does not say where its truth comes from",
            ),
            (
                FIXTURE.replace("[\"Amsterdam\"]", "[]"),
                "point a locality GM0363 has an empty name",
            ),
        ];
        for (text, message) in cases {
            assert_eq!(parse(&text).unwrap_err().to_string(), message);
        }
        let unknown = FIXTURE.replace("\"locality\": [{", "\"localty\": [{");
        assert!(
            serde_json::from_str::<Fixture>(&unknown)
                .unwrap_err()
                .to_string()
                .starts_with("unknown variant `localty`"),
        );
    }

    #[test]
    fn fixture_names_validate_as_portable_filename_components() {
        let fixture =
            |name| FIXTURE.replace("\"nl-official\"", &serde_json::to_string(name).unwrap());
        for name in ["nl-official", "São Paulo_2026.1", "lpt10", "nl..official"] {
            assert_eq!(parse(&fixture(name)).unwrap().meta.name, name);
        }
        for name in [
            ".",
            "..",
            "../nested",
            "dir/name",
            "dir\\name",
            "C:local",
            "x:stream",
            "name\0",
            "line\nfeed",
            "name\u{0085}",
            "trailing.",
            "trailing ",
            "question?",
            "CON",
            "aux.txt",
            "lpt9",
            "COM¹.json",
        ] {
            assert_eq!(
                parse(&fixture(name)).unwrap_err().to_string(),
                format!("meta.name {name:?} must be a portable filename component")
            );
        }
        for name in ["", " "] {
            assert_eq!(
                parse(&fixture(name)).unwrap_err().to_string(),
                "meta.name is empty"
            );
        }
    }

    #[test]
    fn names_match_without_case_or_spacing_and_postcodes_without_spaces() {
        assert_eq!(NamedLevel::Locality.key("  Den   Haag "), "den haag");
        assert_eq!(NamedLevel::Postcode.key("1012 js"), "1012JS".to_lowercase());
        let h = House {
            street: "Dam".into(),
            number: "1 A".into(),
        };
        assert!(h.matches("dam", "1a"));
        assert!(!h.matches("Damrak", "1A"));
        assert!(!h.matches("Dam", "1"));
    }

    #[test]
    fn a_directory_without_fixtures_has_none() {
        let dir = crate::test_support::TempDir::new("truth-none").unwrap();
        assert_eq!(fixture_paths(dir.path()).unwrap(), Vec::<PathBuf>::new());
    }
}
