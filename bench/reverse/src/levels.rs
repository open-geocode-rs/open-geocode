use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::answer::{Answer, Format, Given};
use crate::calibrate::{self, Calibration, Doubt, Judged, PRECISION_TARGET, fold_of, wilson_lower};
use crate::engine::{Engine, get_json};
use crate::truth::{Fixture, Group, Level, Outlines, Point};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Verdict {
    Right,
    Wrong,
    Missed,
    Silent,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct Graded {
    verdict: Verdict,
    #[serde(skip_serializing_if = "Option::is_none")]
    given: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    doubt: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tier: Option<String>,
    #[serde(skip)]
    doubt_key: Doubt,
}

fn graded<T>(given: Option<&Given<T>>, shown: impl Fn(&T) -> String, verdict: Verdict) -> Graded {
    Graded {
        verdict,
        given: given.map(|g| shown(&g.value)),
        doubt: given.and_then(|g| g.doubt.value()),
        tier: given.and_then(|g| g.tier.clone()),
        doubt_key: given.map_or(Doubt::UNKNOWN, |g| g.doubt),
    }
}

fn verdict(given: bool, truths: usize, right: bool) -> Verdict {
    match (given, truths) {
        (true, _) if right => Verdict::Right,
        (true, _) => Verdict::Wrong,
        (false, 0) => Verdict::Silent,
        (false, _) => Verdict::Missed,
    }
}

fn grade(point: &Point, answer: &Answer, outlines: Outlines) -> BTreeMap<Level, Graded> {
    let mut out = BTreeMap::new();
    if let Some(houses) = &point.truth.house {
        let given = answer.house.as_ref();
        let right = given.is_some_and(|g| {
            houses
                .iter()
                .any(|h| h.matches(&g.value.street, &g.value.number))
        });
        out.insert(
            Level::House,
            graded(
                given,
                |h| format!("{} {}", h.street, h.number),
                verdict(given.is_some(), houses.len(), right),
            ),
        );
    }
    for (&level, areas) in &point.truth.named {
        let given = answer.named.get(&level);
        let right = given.is_some_and(|g| {
            if outlines == Outlines::Osm
                && let Some(id) = &g.id
            {
                return areas
                    .iter()
                    .any(|area| id.strip_prefix("osm:") == Some(area.id.as_str()));
            }
            let key = level.key(&g.value);
            areas
                .iter()
                .any(|a| a.names.iter().any(|n| level.key(n) == key))
        });
        out.insert(
            Level::Named(level),
            graded(
                given,
                String::clone,
                verdict(given.is_some(), areas.len(), right),
            ),
        );
    }
    out
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Row {
    pub level: Level,
    pub group: Group,
    pub truths: usize,
    pub given: usize,
    pub given_true: usize,
    pub right: usize,
    pub precision: Option<f64>,
    pub precision_lower: Option<f64>,
    pub recall: Option<f64>,
    pub coverage: Option<f64>,
    pub kept: usize,
    pub kept_true: usize,
    pub kept_right: usize,
    pub precision_at_target: Option<f64>,
    pub coverage_at_target: Option<f64>,
}

impl Row {
    fn new(level: Level, group: Group) -> Row {
        Row {
            level,
            group,
            truths: 0,
            given: 0,
            given_true: 0,
            right: 0,
            precision: None,
            precision_lower: None,
            recall: None,
            coverage: None,
            kept: 0,
            kept_true: 0,
            kept_right: 0,
            precision_at_target: None,
            coverage_at_target: None,
        }
    }
}

fn share(part: usize, whole: usize) -> Option<f64> {
    (whole > 0).then(|| part as f64 / whole as f64)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Stratum {
    pub level: Level,
    pub group: Group,
    pub tier: Option<String>,
    pub given: usize,
    pub right: usize,
    pub calibration: Calibration,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct FixtureScore {
    pub fixture: String,
    pub version: u32,
    pub country: String,
    pub outlines: Outlines,
    pub points: usize,
    pub failed: usize,
    pub precision_target: f64,
    pub rows: Vec<Row>,
    pub strata: Vec<Stratum>,
}

impl FixtureScore {
    pub(crate) fn label(&self) -> String {
        format!(
            "{} v{} ({}, {} outlines)",
            self.fixture,
            self.version,
            self.country,
            self.outlines.name()
        )
    }
}

struct Seen<'a> {
    point: &'a Point,
    fold: u32,
    levels: BTreeMap<Level, Graded>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Cell {
    level: Level,
    group: Group,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct StratumKey {
    cell: Cell,
    tier: Option<String>,
}

#[derive(Debug, Clone, Copy)]
struct Answered {
    judged: Judged,
    true_level: bool,
}

fn tally(fixture: &Fixture, seen: &[Seen], failed: usize) -> FixtureScore {
    let mut by_stratum: BTreeMap<StratumKey, Vec<Answered>> = BTreeMap::new();
    let mut rows: BTreeMap<Cell, Row> = BTreeMap::new();
    for s in seen {
        for (&level, g) in &s.levels {
            let cell = Cell {
                level,
                group: s.point.group,
            };
            let row = rows
                .entry(cell)
                .or_insert_with(|| Row::new(level, cell.group));
            let true_level = truth_count(s.point, level) > 0;
            row.truths += usize::from(true_level);
            if matches!(g.verdict, Verdict::Right | Verdict::Wrong) {
                let right = g.verdict == Verdict::Right;
                row.given += 1;
                row.given_true += usize::from(true_level);
                row.right += usize::from(right);
                by_stratum
                    .entry(StratumKey {
                        cell,
                        tier: g.tier.clone(),
                    })
                    .or_default()
                    .push(Answered {
                        judged: Judged {
                            fold: s.fold,
                            doubt: g.doubt_key,
                            right,
                        },
                        true_level,
                    });
            }
        }
    }
    let mut strata = Vec::new();
    for (key, answered) in by_stratum {
        let judged: Vec<Judged> = answered.iter().map(|a| a.judged).collect();
        let calibration = calibrate::calibrate(&judged, PRECISION_TARGET);
        let row = rows
            .get_mut(&key.cell)
            .expect("every stratum's level and group has a row");
        for a in &answered {
            let cutoff = calibration
                .folds
                .iter()
                .find(|f| f.fold == a.judged.fold)
                .expect("every judged answer lies in a checked fold")
                .cutoff;
            if cutoff.keeps(a.judged.doubt) {
                row.kept += 1;
                row.kept_true += usize::from(a.true_level);
                row.kept_right += usize::from(a.judged.right);
            }
        }
        strata.push(Stratum {
            level: key.cell.level,
            group: key.cell.group,
            tier: key.tier,
            given: judged.len(),
            right: judged.iter().filter(|j| j.right).count(),
            calibration,
        });
    }
    let rows = rows
        .into_values()
        .map(|r| Row {
            precision: share(r.right, r.given),
            precision_lower: wilson_lower(r.right, r.given),
            recall: share(r.right, r.truths),
            coverage: share(r.given_true, r.truths),
            precision_at_target: share(r.kept_right, r.kept),
            coverage_at_target: share(r.kept_true, r.truths),
            ..r
        })
        .collect();
    FixtureScore {
        fixture: fixture.meta.name.clone(),
        version: fixture.meta.version,
        country: fixture.meta.country.clone(),
        outlines: fixture.meta.outlines,
        points: seen.len(),
        failed,
        precision_target: PRECISION_TARGET,
        rows,
        strata,
    }
}

#[derive(Serialize)]
struct Outcome<'a> {
    id: &'a str,
    group: Group,
    fold: u32,
    status: Option<u16>,
    levels: &'a BTreeMap<Level, Graded>,
}

pub(crate) fn score(
    http: &ureq::Agent,
    engine: &Engine,
    format: Format,
    fixture: &Fixture,
    out: &Path,
) -> Result<FixtureScore> {
    let mut w = BufWriter::new(File::create(out)?);
    let mut seen = Vec::new();
    let mut failed = 0;
    for p in &fixture.points {
        let url = engine.url(p.lat, p.lon);
        let (status, body) = match get_json(http, &url) {
            Ok((status, body)) => (Some(status), body),
            Err(_) => (None, None),
        };
        let ok = body.is_some() && status.is_some_and(|s| (200..300).contains(&s));
        failed += usize::from(!ok);
        let answer = body
            .filter(|_| ok)
            .map_or_else(Answer::default, |b| format.read(&b));
        let levels = grade(p, &answer, fixture.meta.outlines);
        let fold = fold_of(p.lon, p.lat);
        writeln!(
            w,
            "{}",
            serde_json::to_string(&Outcome {
                id: &p.id,
                group: p.group,
                fold,
                status,
                levels: &levels,
            })?
        )?;
        seen.push(Seen {
            point: p,
            fold,
            levels,
        });
    }
    w.flush()?;
    Ok(tally(fixture, &seen, failed))
}

fn truth_count(p: &Point, level: Level) -> usize {
    match level {
        Level::House => p.truth.house.as_ref().map_or(0, Vec::len),
        Level::Named(l) => p.truth.named.get(&l).map_or(0, Vec::len),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    use crate::calibrate::Keep;
    use crate::test_support::TempDir;
    use crate::truth::NamedLevel;

    #[test]
    fn an_osm_area_is_graded_by_its_id_when_the_answer_names_it() {
        let point: Point = serde_json::from_value(serde_json::json!({
            "id": "probe",
            "lon": 4.9,
            "lat": 52.4,
            "group": "border",
            "truth": {"locality": [{"id": "relation:47811", "names": ["Amsterdam"]}]}
        }))
        .unwrap();
        let response = |id: &str| {
            Format::Og.read(&serde_json::json!({"features": [{"properties": {
                "layer": "locality", "name": "Amsterdam", "id": id
            }}]}))
        };
        let level = Level::Named(NamedLevel::Locality);
        let matching = response("osm:relation:47811");
        assert_eq!(
            grade(&point, &matching, Outlines::Osm)[&level].verdict,
            Verdict::Right
        );
        let namesake = response("osm:relation:271110");
        assert_eq!(
            grade(&point, &namesake, Outlines::Osm)[&level].verdict,
            Verdict::Wrong
        );
        assert_eq!(
            grade(&point, &namesake, Outlines::Official)[&level].verdict,
            Verdict::Right
        );
    }

    fn serve(answers: HashMap<String, (u16, String)>) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming().take(answers.len()) {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request = String::new();
                reader.read_line(&mut request).unwrap();
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap() > 2 {
                    line.clear();
                }
                let path = request.split_whitespace().nth(1).unwrap();
                let (status, body) = answers[path].clone();
                write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        port
    }

    const FIXTURE: &str = r#"{
 "meta": {"name": "pilot", "version": 3, "country": "NL", "outlines": "official",
  "levels": {"house": "BAG", "street": "BAG", "postcode": "PC6", "neighbourhood": "buurten",
   "locality": "gemeenten", "region": "provincies"},
  "sources": [{"name": "BAG", "publisher": "Kadaster", "licence": "CC0 1.0", "attribution": "Kadaster",
   "url": "https://example.invalid", "release": "2026-12-06", "files": {"bag.geojson": "00"}}],
  "rebuild": "python3 -I bench/reverse/truth/prepare_nl.py"},
 "points": [
  {"id": "in", "lon": 4.8926, "lat": 52.3731, "group": "in_building", "truth": {
   "house": [{"street": "Dam", "number": "1"}], "street": [{"id": "s1", "names": ["Dam"]}],
   "postcode": [{"id": "1012JS", "names": ["1012JS"]}], "locality": [{"id": "GM0363", "names": ["Amsterdam"]}],
   "region": [{"id": "PV27", "names": ["Noord-Holland"]}]}},
  {"id": "far", "lon": 5.9, "lat": 51.9, "group": "in_building", "truth": {
   "locality": [{"id": "GM0202", "names": ["Arnhem"]}]}},
  {"id": "road", "lon": 4.8930, "lat": 52.3760, "group": "road", "truth": {
   "street": [{"id": "s2", "names": ["Damrak"]}], "postcode": [{"id": "1012LG", "names": ["1012 LG"]}],
   "neighbourhood": []}},
  {"id": "down", "lon": 4.9, "lat": 52.4, "group": "road", "truth": {
   "locality": [{"id": "GM0363", "names": ["Amsterdam"]}]}}
 ]
}"#;

    fn og_answers() -> HashMap<String, (u16, String)> {
        let address = r#"{"features": [
            {"properties": {"layer": "address", "accuracy": "rooftop", "name": "Dam 1", "distance_m": 4.0,
              "address": {"street": "Dam", "housenumber": "1"},
              "context": {"locality": {"id": "osm:relation:47811", "name": "Amsterdam"},
                          "subregion": {"id": "osm:relation:47654", "name": "Noord-Holland"},
                          "region": {"id": "osm:relation:47796", "name": "Nederland"}}}},
            {"properties": {"layer": "postcode", "name": "1012JS"}}]}"#;
        let far = r#"{"features": [{"properties": {"layer": "locality", "name": "Arnhem", "context": {}}}]}"#;
        let street = r#"{"features": [
            {"properties": {"layer": "street", "accuracy": "street", "name": "Damrak", "distance_m": 20.0,
              "context": {"neighbourhood": {"id": "osm:relation:1", "name": "Amsterdam"}}}}]}"#;
        HashMap::from([
            (
                "/reverse?lat=52.3731&lon=4.8926".into(),
                (200, address.into()),
            ),
            ("/reverse?lat=51.9&lon=5.9".into(), (200, far.into())),
            ("/reverse?lat=52.376&lon=4.893".into(), (200, street.into())),
            ("/reverse?lat=52.4&lon=4.9".into(), (500, "{}".into())),
        ])
    }

    fn row(score: &FixtureScore, level: Level, group: Group) -> &Row {
        score
            .rows
            .iter()
            .find(|r| r.level == level && r.group == group)
            .unwrap()
    }

    #[test]
    fn valid_silence_and_malformed_successes_are_distinct() {
        let fixture: Fixture = serde_json::from_str(FIXTURE).unwrap();
        let mut engine = Engine::load(Format::Og).unwrap();
        let bodies = [
            r#"{"features":[]}"#,
            "invalid",
            "{}",
            r#"{"features":[null]}"#,
        ];
        let answers = fixture
            .points
            .iter()
            .zip(bodies)
            .map(|(point, body)| {
                let url = engine.url(point.lat, point.lon);
                let path = url.splitn(4, '/').nth(3).unwrap();
                (format!("/{path}"), (200, body.to_owned()))
            })
            .collect();
        engine.port = serve(answers);
        let dir = TempDir::new("malformed").unwrap();
        let score = score(
            &ureq::Agent::new_with_defaults(),
            &engine,
            Format::Og,
            &fixture,
            &dir.path().join("rows.jsonl"),
        )
        .unwrap();
        assert_eq!((score.points, score.failed), (4, 3));
    }

    #[test]
    fn a_running_engine_is_graded_level_by_level_against_the_truth() {
        let fixture: Fixture = serde_json::from_str(FIXTURE).unwrap();
        assert_ne!(fold_of(4.8926, 52.3731), fold_of(5.9, 51.9));
        let port = serve(og_answers());
        let mut engine = Engine::load(Format::Og).unwrap();
        engine.port = port;
        let http: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .into();
        let dir = TempDir::new("levels").unwrap();
        let out = dir.path().join("outcomes.jsonl");
        let score = score(&http, &engine, Format::Og, &fixture, &out).unwrap();

        assert_eq!(score.label(), "pilot v3 (NL, official outlines)");
        assert_eq!((score.points, score.failed), (4, 1));

        let locality = row(
            &score,
            Level::Named(NamedLevel::Locality),
            Group::InBuilding,
        );
        assert_eq!(
            (
                locality.truths,
                locality.given,
                locality.right,
                locality.kept,
                locality.kept_right
            ),
            (2, 2, 2, 2, 2)
        );
        assert_eq!(locality.coverage_at_target, Some(1.0));
        let region = row(&score, Level::Named(NamedLevel::Region), Group::InBuilding);
        assert_eq!((region.truths, region.given, region.right), (1, 1, 0));
        assert_eq!(region.precision, Some(0.0));
        assert_eq!(region.recall, Some(0.0));
        assert_eq!(region.coverage, Some(1.0));
        let house = row(&score, Level::House, Group::InBuilding);
        assert_eq!((house.truths, house.given, house.right), (1, 1, 1));

        let neighbourhood = row(&score, Level::Named(NamedLevel::Neighbourhood), Group::Road);
        assert_eq!(
            (
                neighbourhood.truths,
                neighbourhood.given,
                neighbourhood.given_true,
                neighbourhood.right
            ),
            (0, 1, 0, 0)
        );
        assert_eq!(neighbourhood.recall, None);
        assert_eq!(neighbourhood.precision, Some(0.0));
        let postcode = row(&score, Level::Named(NamedLevel::Postcode), Group::Road);
        assert_eq!((postcode.truths, postcode.given), (1, 0));
        assert_eq!((postcode.precision, postcode.coverage), (None, Some(0.0)));
        let down = row(&score, Level::Named(NamedLevel::Locality), Group::Road);
        assert_eq!((down.truths, down.given, down.coverage), (1, 0, Some(0.0)));

        let street = score
            .strata
            .iter()
            .find(|s| s.level == Level::Named(NamedLevel::Street) && s.group == Group::Road)
            .unwrap();
        assert_eq!(street.tier.as_deref(), Some("street"));
        assert_eq!(street.calibration.cutoff, Keep::UpTo { doubt: 20.0 });

        let lines: Vec<serde_json::Value> = std::fs::read_to_string(&out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(
            lines[0]["levels"]["region"],
            serde_json::json!({"verdict": "wrong", "given": "Nederland"})
        );
        assert_eq!(
            lines[0]["levels"]["house"],
            serde_json::json!({"verdict": "right", "given": "Dam 1", "doubt": 4.0, "tier": "rooftop"})
        );
        assert_eq!(
            lines[2]["levels"]["postcode"],
            serde_json::json!({"verdict": "missed"})
        );
        assert_eq!(lines[3]["status"], 500);
        assert_eq!(
            lines[3]["levels"]["locality"],
            serde_json::json!({"verdict": "missed"})
        );
    }
}
