use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::engine::probe;
use crate::geo::{LonLat, haversine_m};

pub(crate) const CORRECT_M: f64 = 100.0;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct Score {
    pub queries: usize,
    #[serde(rename = "within_100m")]
    pub within_correct_m: usize,
    pub any_result: usize,
    #[serde(rename = "failed")]
    pub transport_or_non_2xx: usize,
    #[serde(rename = "share_within_100m")]
    pub share_within_correct_m: f64,
    pub share_any_result: f64,
    pub median_error_m: Option<f64>,
}

#[derive(Serialize)]
struct Outcome {
    i: usize,
    status: Option<u16>,
    dist_m: Option<f64>,
}

pub(crate) fn score(
    http: &ureq::Agent,
    pointer: &str,
    urls: &[String],
    truths: &[LonLat],
    out: &Path,
) -> Result<Score> {
    let mut w = BufWriter::new(File::create(out)?);
    let mut s = Score {
        queries: urls.len(),
        ..Score::default()
    };
    let mut dists = Vec::with_capacity(urls.len());
    for (i, (url, truth)) in urls.iter().zip(truths).enumerate() {
        let (status, coords) = match probe(http, url, pointer) {
            Ok((st, c)) => (Some(st), c),
            Err(_) => (None, None),
        };
        if !status.is_some_and(|s| (200..300).contains(&s)) {
            s.transport_or_non_2xx += 1;
        }
        let dist = coords.map(|(lon, lat)| haversine_m(lon, lat, truth.lon, truth.lat));
        if let Some(d) = dist {
            s.any_result += 1;
            if d <= CORRECT_M {
                s.within_correct_m += 1;
            }
            dists.push(d);
        }
        writeln!(
            w,
            "{}",
            serde_json::to_string(&Outcome {
                i,
                status,
                dist_m: dist
            })?
        )?;
    }
    w.flush()?;
    let n = s.queries.max(1) as f64;
    s.share_within_correct_m = s.within_correct_m as f64 / n;
    s.share_any_result = s.any_result as f64 / n;
    dists.sort_by(f64::total_cmp);
    s.median_error_m = (!dists.is_empty()).then(|| dists[dists.len() / 2]);
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn score_keeps_its_results_jsonl_keys() {
        let json = serde_json::to_value(Score::default()).unwrap();
        let keys: Vec<&str> = json
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            [
                "any_result",
                "failed",
                "median_error_m",
                "queries",
                "share_any_result",
                "share_within_100m",
                "within_100m",
            ]
        );
    }
}
