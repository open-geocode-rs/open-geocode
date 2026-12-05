use std::{
    collections::{BTreeSet, HashMap},
    fs::File,
    io::{self, Read},
    path::Path,
    time::Duration,
};

use serde::{Deserialize, Serialize};

use crate::{
    builder::report::ReportInput,
    error::{Error, Result},
};

use super::boundary::Vertex;

const MAX_WAYS: usize = 512;
const MAX_BYTES: u64 = 8 * 1024 * 1024;
const QUERY_TIMEOUT_SECONDS: u64 = 20;
const QUERY_MEMORY_BYTES: usize = 32 * 1024 * 1024;
const REQUEST_TIMEOUT_SECONDS: u64 = 30;

#[derive(Deserialize, Serialize)]
struct Reply {
    elements: Vec<Way>,
    remark: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct Way {
    #[serde(rename = "type")]
    kind: String,
    id: i64,
    nodes: Vec<i64>,
    geometry: Vec<Coordinate>,
}

#[derive(Deserialize, Serialize)]
struct Coordinate {
    lat: f64,
    lon: f64,
}

#[derive(Deserialize, Serialize)]
struct Cache {
    key: String,
    reply: Reply,
}

pub(super) fn endpoint_key(endpoint: &str) -> String {
    format!("{:032x}", xxhash_rust::xxh3::xxh3_128(endpoint.as_bytes()))
}

pub(super) fn fetch(
    endpoint: &str,
    pack: &Path,
    inputs: &[ReportInput],
    missing: &BTreeSet<i64>,
) -> Result<HashMap<i64, Vec<Vertex>>> {
    if missing.is_empty() {
        return Ok(HashMap::new());
    }
    if missing.len() > MAX_WAYS {
        return Err(Error::BadInput(format!(
            "boundary repair needs {} missing ways, above the limit of {MAX_WAYS}; use a more complete OSM extract",
            missing.len()
        )));
    }
    let timestamp = inputs
        .first()
        .and_then(|input| input.replication_timestamp)
        .filter(|at| {
            inputs
                .iter()
                .all(|input| input.replication_timestamp == Some(*at))
        })
        .ok_or_else(|| {
            Error::BadInput(
                "boundary repair requires OSM inputs with the same replication timestamp".into(),
            )
        })?;
    let date = jiff::Timestamp::from_second(timestamp).map_err(|error| {
        Error::BadInput(format!(
            "invalid OSM replication timestamp {timestamp}: {error}"
        ))
    })?;
    let ids = missing
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let query = format!(
        "[out:json][timeout:{QUERY_TIMEOUT_SECONDS}][maxsize:{QUERY_MEMORY_BYTES}][date:\"{date}\"];way(id:{ids});out skel geom;"
    );
    let key = endpoint_key(&format!("{endpoint}\n{query}"));
    let path = pack.join("boundary-ways.json");
    match File::open(&path) {
        Ok(file) => {
            let mut bytes = Vec::new();
            file.take(MAX_BYTES + 1024)
                .read_to_end(&mut bytes)
                .map_err(|error| Error::io_path("failed to read", &path, error))?;
            let cache: Cache = serde_json::from_slice(&bytes).map_err(|error| {
                Error::BadInput(format!(
                    "cannot read boundary cache {}: {error}; remove it and retry",
                    path.display()
                ))
            })?;
            if cache.key == key {
                return decode(cache.reply, missing);
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(Error::io_path("failed to open", &path, error)),
    }
    let agent = ureq::Agent::config_builder()
        .user_agent(concat!(
            "open-geocode/",
            env!("CARGO_PKG_VERSION"),
            " (https://github.com/open-geocode-rs/open-geocode)"
        ))
        .timeout_global(Some(Duration::from_secs(REQUEST_TIMEOUT_SECONDS)))
        .build()
        .new_agent();
    let mut response = agent
        .post(endpoint)
        .send_form([("data", query.as_str())])
        .map_err(|error| {
            Error::BadInput(format!(
                "boundary repair request failed for OSM snapshot {date}: {error}"
            ))
        })?;
    let reply: Reply = response
        .body_mut()
        .with_config()
        .limit(MAX_BYTES)
        .read_json()
        .map_err(|error| {
            Error::BadInput(format!(
                "cannot read boundary repair response for OSM snapshot {date}: {error}"
            ))
        })?;
    let cache = Cache { key, reply };
    let bytes = serde_json::to_vec(&cache)?;
    let ways = decode(cache.reply, missing)?;
    let mut next = tempfile::NamedTempFile::new_in(pack)
        .map_err(|error| Error::io_path("failed to create", &path, error))?;
    io::Write::write_all(&mut next, &bytes)
        .map_err(|error| Error::io_path("failed to write", &path, error))?;
    next.persist(&path)
        .map_err(|error| Error::io_path("failed to publish", &path, error.error))?;
    Ok(ways)
}

fn decode(reply: Reply, missing: &BTreeSet<i64>) -> Result<HashMap<i64, Vec<Vertex>>> {
    if let Some(remark) = reply.remark {
        return Err(Error::BadInput(format!(
            "boundary repair provider reported: {remark}"
        )));
    }
    let mut ways = HashMap::new();
    for way in reply.elements {
        if way.kind != "way" || !missing.contains(&way.id) || ways.contains_key(&way.id) {
            return Err(Error::BadInput(format!(
                "unexpected or repeated OSM way {} in boundary repair response",
                way.id
            )));
        }
        if way.nodes.len() != way.geometry.len() || way.nodes.len() < 2 {
            return Err(Error::BadInput(format!(
                "boundary repair way {} has incomplete node geometry",
                way.id
            )));
        }
        let mut vertices = Vec::new();
        for (node_id, Coordinate { lat, lon }) in way.nodes.into_iter().zip(way.geometry) {
            if node_id <= 0 || !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
                return Err(Error::BadInput(format!(
                    "boundary repair way {} has invalid node geometry",
                    way.id
                )));
            }
            vertices.push(Vertex { node_id, lat, lon });
        }
        ways.insert(way.id, vertices);
    }
    let absent = missing
        .iter()
        .filter(|id| !ways.contains_key(id))
        .copied()
        .collect::<Vec<_>>();
    if !absent.is_empty() {
        return Err(Error::BadInput(format!(
            "boundary repair provider did not return OSM ways {absent:?}"
        )));
    }
    Ok(ways)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_request_needs_neither_a_provider_nor_a_timestamp() {
        let dir = crate::test_support::TempDir::new("boundary-repair-none");
        let ways = fetch("http://127.0.0.1:0", &dir, &[], &BTreeSet::new()).expect("no gaps");
        assert_eq!(ways.len(), 0);
        assert!(!dir.join("boundary-ways.json").exists());
    }

    #[test]
    fn mixed_osm_snapshots_cannot_share_a_boundary_request() {
        let dir = crate::test_support::TempDir::new("boundary-repair-snapshots");
        let inputs = [1, 2].map(|at| ReportInput {
            replication_timestamp: Some(at),
            ..ReportInput::default()
        });
        let error = fetch("http://127.0.0.1:0", &dir, &inputs, &BTreeSet::from([3]))
            .expect_err("mixed dates rejected before network");
        assert_eq!(
            error.to_string(),
            "boundary repair requires OSM inputs with the same replication timestamp"
        );
    }

    #[test]
    fn rejects_missing_duplicate_and_invalid_provider_ways() {
        let requested = BTreeSet::from([42]);
        let way = r#"{"type":"way","id":42,"nodes":[1,2],"geometry":[{"lat":4,"lon":5},{"lat":6,"lon":7}]}"#;
        for (body, error) in [
            (
                r#"{"elements":[]}"#.into(),
                "boundary repair provider did not return OSM ways [42]",
            ),
            (
                format!(r#"{{"elements":[{way},{way}]}}"#),
                "unexpected or repeated OSM way 42 in boundary repair response",
            ),
            (
                format!(r#"{{"elements":[{way}]}}"#).replace("\"lat\":6", "\"lat\":91"),
                "boundary repair way 42 has invalid node geometry",
            ),
            (
                format!(r#"{{"elements":[{way}]}}"#).replace("[1,2]", "[1]"),
                "boundary repair way 42 has incomplete node geometry",
            ),
        ] {
            let reply = serde_json::from_str(&body).expect("fixture");
            assert_eq!(
                decode(reply, &requested)
                    .expect_err("invalid reply")
                    .to_string(),
                error
            );
        }
    }
}
