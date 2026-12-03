use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::host;

pub(crate) const P99_LIMIT_MS: f64 = 100.0;
pub(crate) const ACHIEVED_SHARE: f64 = 0.99;
pub(crate) const ANSWERED_SHARE: f64 = 0.999;
pub(crate) const RATE_CONNECTIONS: u32 = 256;
pub(crate) const WARM_CONNECTIONS: u32 = 16;
const REQUEST_TIMEOUT: &str = "10s";

#[derive(Debug, Clone, Copy)]
pub(crate) enum Shape {
    Sequential { n: usize },
    Warm { n: usize, limit: Duration },
    Rate { rps: f64, duration: Duration },
}

pub(crate) struct Oha {
    pub bin: PathBuf,
    run_dir: PathBuf,
    seq: AtomicU32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct OhaRun {
    pub raw: String,
    pub requests: u64,
    pub ok: u64,
    pub non_2xx: u64,
    pub errors: u64,
    pub status: BTreeMap<String, u64>,
    pub error_kinds: BTreeMap<String, u64>,
    pub elapsed_s: f64,
    pub achieved_rps: f64,
    pub p50_ms: Option<f64>,
    pub p90_ms: Option<f64>,
    pub p99_ms: Option<f64>,
    pub p999_ms: Option<f64>,
    pub max_ms: Option<f64>,
}

#[derive(Deserialize)]
struct Raw {
    summary: RawSummary,
    #[serde(rename = "latencyPercentiles")]
    latency: BTreeMap<String, Option<f64>>,
    #[serde(rename = "statusCodeDistribution", default)]
    status: BTreeMap<String, u64>,
    #[serde(rename = "errorDistribution", default)]
    errors: BTreeMap<String, u64>,
}

#[derive(Deserialize)]
struct RawSummary {
    total: f64,
    slowest: Option<f64>,
}

impl OhaRun {
    pub(crate) fn parse(json: &str, raw: String) -> Result<OhaRun> {
        let r: Raw = serde_json::from_str(json).context("parsing oha JSON")?;
        let ok: u64 = r
            .status
            .iter()
            .filter(|(c, _)| c.starts_with('2'))
            .map(|(_, n)| n)
            .sum();
        let all: u64 = r.status.values().sum();
        let errors: u64 = r.errors.values().sum();
        let ms = |k: &str| r.latency.get(k).copied().flatten().map(|s| s * 1000.0);
        Ok(OhaRun {
            raw,
            requests: all + errors,
            ok,
            non_2xx: all - ok,
            errors,
            elapsed_s: r.summary.total,
            achieved_rps: if r.summary.total > 0.0 {
                ok as f64 / r.summary.total
            } else {
                0.0
            },
            p50_ms: ms("p50"),
            p90_ms: ms("p90"),
            p99_ms: ms("p99"),
            p999_ms: ms("p99.9"),
            max_ms: r.summary.slowest.map(|s| s * 1000.0),
            status: r.status,
            error_kinds: r.errors,
        })
    }

    pub(crate) fn judge(&self, rate: f64) -> (bool, String) {
        let p99 = self.p99_ms.unwrap_or(f64::INFINITY);
        let share = self.achieved_rps / rate;
        let unanswered = self.errors + self.non_2xx;
        let answered =
            self.requests > 0 && unanswered as f64 <= (1.0 - ANSWERED_SHARE) * self.requests as f64;
        let pass = p99 < P99_LIMIT_MS && answered && share >= ACHIEVED_SHARE;
        let why = format!(
            "p99 {p99:.1} ms, {} errors, {} non-2xx, achieved {:.1} of {rate} req/s ({:.1}%)",
            self.errors,
            self.non_2xx,
            self.achieved_rps,
            share * 100.0
        );
        (pass, why)
    }
}

fn oha_args(shape: Shape, raw: &Path, urls: &Path) -> Vec<OsString> {
    let mut args: Vec<OsString> = [
        "--no-tui",
        "--output-format",
        "json",
        "--worker-threads",
        &host::LOAD_CORES.to_string(),
        "-t",
        REQUEST_TIMEOUT,
        "-o",
    ]
    .map(OsString::from)
    .into();
    args.push(raw.into());
    let shape_args: Vec<String> = match shape {
        Shape::Sequential { n } => vec!["-c".into(), "1".into(), "-n".into(), n.to_string()],
        Shape::Warm { n, .. } => vec![
            "-c".into(),
            WARM_CONNECTIONS.to_string(),
            "-n".into(),
            n.to_string(),
        ],
        Shape::Rate { rps, duration } => vec![
            "-q".into(),
            format!("{rps}"),
            "-z".into(),
            format!("{}s", duration.as_secs()),
            "-c".into(),
            RATE_CONNECTIONS.to_string(),
            "--latency-correction".into(),
            "-w".into(),
        ],
    };
    args.extend(shape_args.into_iter().map(OsString::from));
    args.push("--urls-from-file".into());
    args.push(urls.into());
    args
}

impl Oha {
    pub(crate) fn new(bin: PathBuf, run_dir: PathBuf) -> Oha {
        Oha {
            bin,
            run_dir,
            seq: AtomicU32::new(0),
        }
    }

    pub(crate) fn version(&self) -> Result<String> {
        let out = Command::new(&self.bin).arg("--version").output()?;
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    pub(crate) fn run(&self, label: &str, urls: &Path, shape: Shape) -> Result<OhaRun> {
        let n = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let rel = format!("raw/{n:04}-{label}.json");
        let raw = self.run_dir.join(&rel);
        std::fs::create_dir_all(self.run_dir.join("raw"))?;
        let mut cmd = host::load_command(&self.bin);
        cmd.args(oha_args(shape, &raw, urls))
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        let limit = match shape {
            Shape::Warm { limit, .. } => Some(limit),
            _ => None,
        };
        let mut child = cmd.spawn().context("starting oha")?;
        host::register_child(child.id());
        let t0 = std::time::Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break Ok(st),
                Ok(None) if limit.is_some_and(|l| t0.elapsed() > l) => {
                    // SAFETY: kill(2) reads only its two integer arguments, so any pid is sound.
                    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
                    let _ = child.wait();
                    host::unregister_child(child.id());
                    anyhow::bail!(
                        "oha {label} did not finish within {}s",
                        limit.unwrap_or_default().as_secs()
                    );
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(100)),
                Err(e) => break Err(e),
            }
        };
        host::unregister_child(child.id());
        let status = status?;
        ensure!(status.success(), "oha {label} exited with {status}");
        let json =
            std::fs::read_to_string(&raw).with_context(|| format!("reading {}", raw.display()))?;
        OhaRun::parse(&json, rel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mixed() -> OhaRun {
        OhaRun::parse(include_str!("testdata/oha-mixed.json"), "x".into()).unwrap()
    }

    fn args(shape: Shape) -> Vec<String> {
        oha_args(shape, Path::new("raw/0001-x.json"), Path::new("urls.txt"))
            .into_iter()
            .map(|a| a.into_string().unwrap())
            .collect()
    }

    #[test]
    fn sequential_runs_one_connection_back_to_back() {
        assert_eq!(
            args(Shape::Sequential { n: 50 }).join(" "),
            "--no-tui --output-format json --worker-threads 8 -t 10s -o raw/0001-x.json \
             -c 1 -n 50 --urls-from-file urls.txt"
        );
    }

    #[test]
    fn warm_runs_use_the_warm_connections() {
        assert_eq!(
            args(Shape::Warm {
                n: 900,
                limit: Duration::from_secs(60)
            })
            .join(" "),
            "--no-tui --output-format json --worker-threads 8 -t 10s -o raw/0001-x.json \
             -c 16 -n 900 --urls-from-file urls.txt"
        );
    }

    #[test]
    fn rate_runs_hold_a_fixed_arrival_rate_for_whole_seconds() {
        assert_eq!(
            args(Shape::Rate {
                rps: 12.5,
                duration: Duration::from_millis(30_900)
            })
            .join(" "),
            "--no-tui --output-format json --worker-threads 8 -t 10s -o raw/0001-x.json \
             -q 12.5 -z 30s -c 256 --latency-correction -w --urls-from-file urls.txt"
        );
    }

    #[test]
    fn rate_runs_measure_latency_from_when_each_request_was_due() {
        let a = args(Shape::Rate {
            rps: 100.0,
            duration: Duration::from_secs(30),
        });
        assert!(a.iter().any(|f| f == "--latency-correction"), "{a:?}");
    }

    #[test]
    fn rate_runs_wait_for_requests_in_flight_at_the_deadline() {
        let a = args(Shape::Rate {
            rps: 100.0,
            duration: Duration::from_secs(30),
        });
        assert!(a.iter().any(|f| f == "-w"), "{a:?}");
    }

    #[test]
    fn worker_threads_match_the_load_generator_cores() {
        let a = args(Shape::Sequential { n: 1 });
        let i = a.iter().position(|f| f == "--worker-threads").unwrap();
        assert_eq!(a[i + 1], host::LOAD_CORES.to_string());
    }

    #[test]
    fn parses_percentiles_and_status_codes() {
        let r = mixed();
        assert_eq!((r.requests, r.ok, r.non_2xx, r.errors), (200, 104, 96, 0));
        assert!((r.p50_ms.unwrap() - 342.533615).abs() < 1e-9);
        assert!((r.p90_ms.unwrap() - 564.571869).abs() < 1e-9);
        assert!((r.p99_ms.unwrap() - 664.450589).abs() < 1e-9);
        assert!((r.p999_ms.unwrap() - 674.979917).abs() < 1e-9);
        assert!((r.max_ms.unwrap() - 674.979917).abs() < 1e-9);
        assert!((r.achieved_rps - 104.0 / 12.784117963).abs() < 1e-9);
        let (pass, why) = r.judge(10.0);
        assert!(!pass, "{why}");
    }

    #[test]
    fn parses_a_run_with_no_responses() {
        let r = OhaRun::parse(include_str!("testdata/oha-refused.json"), "x".into()).unwrap();
        assert_eq!((r.ok, r.errors), (0, 20));
        assert_eq!(r.p50_ms, None);
        assert_eq!(r.max_ms, None);
        assert_eq!(
            r.error_kinds.get("Connection refused (os error 111)"),
            Some(&20)
        );
        assert!(!r.judge(1.0).0);
    }

    #[test]
    fn judge_each_criterion() {
        let mut r = mixed();
        r.non_2xx = 0;
        r.status.clear();
        r.p99_ms = Some(99.9);
        r.achieved_rps = 99.0;
        assert!(r.judge(100.0).0);
        r.achieved_rps = 98.9;
        assert!(!r.judge(100.0).0);
        r.achieved_rps = 100.0;
        r.p99_ms = Some(100.0);
        assert!(!r.judge(100.0).0);
        r.p99_ms = Some(5.0);
        r.errors = 1;
        assert!(!r.judge(100.0).0);
        r.errors = 0;
        r.non_2xx = 1;
        assert!(!r.judge(100.0).0);
        r.requests = 1000;
        assert!(
            r.judge(100.0).0,
            "one refusal in a thousand is shed traffic"
        );
        r.non_2xx = 2;
        assert!(!r.judge(100.0).0);
        r.non_2xx = 0;
        r.errors = 2;
        assert!(!r.judge(100.0).0);
    }
}
