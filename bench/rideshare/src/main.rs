use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use http_body_util::{BodyExt, Empty};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use tokio::time::{Instant, sleep_until};

use std::fs::File;
use std::io::{BufWriter, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

type Http = Client<HttpsConnector<HttpConnector>, Empty<Bytes>>;

const BASE: &str = "https://127.0.0.1:19861";
const RATES: [usize; 3] = [883, 252, 1535];
const SECOND: i64 = 1_000_000;
const CONNECTIONS: usize = 16;
const TIMEOUT: Duration = Duration::from_secs(3);
const LEAD_US: i64 = 3000;

fn client() -> Result<Http> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(CertificateDer::from_pem_file("ca.pem")?)?;
    #[expect(
        deprecated,
        reason = "Reproduce the archived benchmark with its original ring provider and TLS negotiation"
    )]
    let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_root_certificates(roots)
    .with_no_client_auth();
    let mut conn = HttpConnector::new();
    conn.enforce_http(false);
    conn.set_nodelay(true);
    let connector = HttpsConnectorBuilder::new()
        .with_tls_config(cfg)
        .https_only()
        .enable_http2()
        .wrap_connector(conn);
    Ok(Client::builder(TokioExecutor::new())
        .http2_only(true)
        .retry_canceled_requests(false)
        .pool_idle_timeout(Duration::from_secs(90))
        .build(connector))
}

#[derive(Clone, Copy)]
struct Clock {
    start: Instant,
    warmup: i64,
}
impl Clock {
    fn now(self) -> i64 {
        self.start.elapsed().as_micros() as i64 - self.warmup
    }
    fn at(self, t: i64) -> Instant {
        self.start + Duration::from_micros((t + self.warmup).max(0) as u64)
    }
}

struct Rng(u64);
impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E3779B97F4A7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
        z ^ (z >> 31)
    }
    fn f(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
    fn range(&mut self, a: f64, b: f64) -> f64 {
        a + (b - a) * self.f()
    }
    fn pick(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }
}

#[derive(Clone, Copy)]
struct Point {
    lon: f64,
    lat: f64,
}

fn offset(p: Point, dx_m: f64, dy_m: f64) -> Point {
    const METERS_PER_DEGREE: f64 = 111_320.;
    let lat = p.lat + dy_m / METERS_PER_DEGREE;
    let lon = p.lon + dx_m / (METERS_PER_DEGREE * p.lat.to_radians().cos());
    Point { lon, lat }
}

struct Case {
    rider: Point,
    dest: Option<Point>,
    typed: String,
    full: String,
    address: bool,
}

fn load() -> Result<Vec<Case>> {
    include_str!("../cases.tsv")
        .lines()
        .skip(1)
        .map(|row| {
            let f: Vec<_> = row.split('\t').collect();
            ensure!(
                f.len() == 9 && !f[7].is_empty() && !f[8].is_empty(),
                "bad case: {row}"
            );
            Ok(Case {
                rider: Point {
                    lon: f[3].parse()?,
                    lat: f[4].parse()?,
                },
                dest: match (f[5], f[6]) {
                    ("", "") => None,
                    (x, y) => Some(Point {
                        lon: x.parse()?,
                        lat: y.parse()?,
                    }),
                },
                typed: f[7].into(),
                full: f[8].into(),
                address: f[2] == "addr",
            })
        })
        .collect()
}

struct Rec {
    ep: u8,
    sched: i64,
    sent: i64,
    done: i64,
    status: Result<hyper::StatusCode, &'static str>,
    case_index: usize,
    seq: usize,
    op: &'static str,
    validation: &'static str,
    bytes: usize,
}

struct Shared {
    http: Vec<Http>,
    next: AtomicUsize,
    clock: Clock,
    recs: Mutex<Vec<Rec>>,
    inflight: AtomicUsize,
}

struct Response {
    status: hyper::StatusCode,
    body: Bytes,
}

async fn fetch(sh: &Shared, url: &str) -> Result<Response, &'static str> {
    let uri = url.parse().map_err(|_| "uri")?;
    let idx = sh.next.fetch_add(1, Ordering::Relaxed) % sh.http.len();
    let response = sh.http[idx].get(uri).await.map_err(|_| "transport")?;
    if response.version() != hyper::Version::HTTP_2 {
        return Err("protocol");
    }
    let status = response.status();
    let body = response
        .into_body()
        .collect()
        .await
        .map_err(|_| "body")?
        .to_bytes();
    Ok(Response { status, body })
}

fn operation(url: &str) -> &'static str {
    if url.contains("/autocomplete?") {
        "autocomplete"
    } else if url.contains("/reverse?") {
        "reverse"
    } else if url.contains("/places?") {
        "place_search"
    } else {
        "geocode"
    }
}

fn validate(v: &serde_json::Value) -> &'static str {
    let Some(fs) = v["features"].as_array() else {
        return "invalid";
    };
    if fs.is_empty() {
        return "empty";
    }
    for f in fs {
        let pt = &f["geometry"]["coordinates"];
        if !f["properties"].is_object()
            || !pt[0].as_f64().is_some_and(|x| x.abs() <= 180.0)
            || !pt[1].as_f64().is_some_and(|y| y.abs() <= 90.0)
        {
            return "invalid";
        }
    }
    "ok"
}

async fn timed(sh: &Shared, ep: u8, url: String, sched: i64, case_index: usize, seq: usize) {
    if sched > sh.clock.now() {
        sleep_until(sh.clock.at(sched)).await;
    }
    let sent = sh.clock.now();
    let response = tokio::time::timeout(TIMEOUT, fetch(sh, &url))
        .await
        .unwrap_or(Err("timeout"));
    let done = sh.clock.now();
    let (status, body) = match response {
        Ok(response) => (Ok(response.status), response.body),
        Err(error) => (Err(error), Bytes::new()),
    };
    let op = operation(&url);
    let validation = if status == Ok(hyper::StatusCode::OK) {
        serde_json::from_slice(&body)
            .map(|v| validate(&v))
            .unwrap_or("invalid")
    } else {
        "error"
    };
    sh.recs
        .lock()
        .expect("request log mutex poisoned")
        .push(Rec {
            ep,
            sched,
            sent,
            done,
            status,
            case_index,
            seq,
            op,
            validation,
            bytes: body.len(),
        });
}

fn enc(s: &str) -> String {
    urlencoding::encode(s).into_owned()
}

const KEYROWS: [&str; 3] = ["qwertyuiop", "asdfghjkl", "zxcvbnm"];
fn neighbor(c: char, rng: &mut Rng) -> char {
    let lc = c.to_ascii_lowercase();
    for (r, row) in KEYROWS.iter().enumerate() {
        if let Some(i) = row.find(lc) {
            let mut opts: Vec<char> = vec![];
            let rb = row.as_bytes();
            if i > 0 {
                opts.push(rb[i - 1] as char);
            }
            if i + 1 < rb.len() {
                opts.push(rb[i + 1] as char);
            }
            for rr in [r.wrapping_sub(1), r + 1] {
                if let Some(row2) = KEYROWS.get(rr) {
                    let b2 = row2.as_bytes();
                    if i < b2.len() {
                        opts.push(b2[i] as char);
                    }
                }
            }
            return opts[rng.pick(opts.len())];
        }
    }
    if c.is_ascii_digit() {
        let d = c as u8 - b'0';
        return (b'0' + if d == 9 { 8 } else { d + 1 }) as char;
    }
    c
}

fn query(case: &Case, ep: u8, rng: &mut Rng) -> String {
    let Point { lon: x, lat: y } = case.rider;
    match ep {
        0 => {
            let mut chars: Vec<_> = case.typed.chars().take(7).collect();
            let n = 1 + rng.pick(chars.len());
            chars.truncate(n);
            if n > 1 && rng.f() < 0.015 {
                chars[n - 1] = neighbor(chars[n - 1], rng);
            }
            format!(
                "/autocomplete?q={}&focus={x:.5},{y:.5}&limit=5",
                enc(&chars.into_iter().collect::<String>())
            )
        }
        1 => {
            let route = if case.address { "geocode" } else { "places" };
            format!("/{route}?q={}&focus={x:.5},{y:.5}&limit=5", enc(&case.full))
        }
        _ => {
            let center = if rng.f() < 0.5 {
                case.rider
            } else {
                case.dest.unwrap_or(case.rider)
            };
            let Point { lon, lat } = offset(center, rng.range(-50., 50.), rng.range(-50., 50.));
            format!("/reverse?lon={lon:.6}&lat={lat:.6}")
        }
    }
}

struct Call {
    delta: i64,
    ep: u8,
    case_index: usize,
    path: String,
}

fn plan(suite: &[Case], rng: &mut Rng, m: usize) -> Vec<Call> {
    let mut calls = Vec::with_capacity(RATES.iter().sum::<usize>() * m);
    for (ep, count) in [0u8, 1, 2].into_iter().zip(RATES) {
        for _ in 0..count * m {
            let delta = rng.pick(SECOND as usize) as i64;
            let case_index = rng.pick(suite.len());
            calls.push(Call {
                delta,
                ep,
                case_index,
                path: query(&suite[case_index], ep, rng),
            });
        }
    }
    calls.sort_by_key(|call| call.delta);
    calls
}

fn proc_ticks(pid: u32) -> Option<u64> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = &s[s.rfind(')')? + 2..];
    let f: Vec<&str> = rest.split_whitespace().collect();
    Some(f[11].parse::<u64>().ok()? + f[12].parse::<u64>().ok()?)
}

fn sample(pid: u32, clock: Clock, stop: std::sync::mpsc::Receiver<()>) -> Result<()> {
    let mut w = BufWriter::new(File::create_new("cpu.csv")?);
    writeln!(w, "t_us,server_ticks")?;
    let mut finished = false;
    loop {
        let t = clock.now();
        writeln!(
            w,
            "{t},{}",
            proc_ticks(pid).context("cannot read og CPU ticks")?
        )?;
        if finished {
            break;
        }
        finished = !matches!(
            stop.recv_timeout(Duration::from_millis(250)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        );
    }
    w.flush()?;
    Ok(())
}

#[tokio::main(worker_threads = 2)]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let [pid, m, seed, mode] = args.as_slice() else {
        anyhow::bail!("usage: ridegen PID MULTIPLE SEED trial|check")
    };
    let pid: u32 = pid.parse()?;
    let m: usize = m.parse()?;
    let seed: u64 = seed.parse()?;
    ensure!(matches!(m, 1 | 2), "expected 1x or 2x");
    let (pre, window) = match mode.as_str() {
        "check" => (2, 3),
        "trial" => (35, 60),
        _ => anyhow::bail!("expected trial or check"),
    };
    let rate = RATES.iter().sum::<usize>() * m;
    let suite = load()?;
    let http = (0..CONNECTIONS)
        .map(|_| client())
        .collect::<Result<Vec<_>>>()?;
    let clock = Clock {
        start: Instant::now() + Duration::from_millis(500),
        warmup: pre * SECOND,
    };
    let sh = Arc::new(Shared {
        http,
        clock,
        next: AtomicUsize::new(0),
        recs: Mutex::new(Vec::with_capacity(rate * (pre + window) as usize)),
        inflight: AtomicUsize::new(0),
    });
    let (stop, rx) = std::sync::mpsc::channel::<()>();
    let sampler = std::thread::spawn(move || sample(pid, clock, rx));
    let mut rng = Rng(seed);
    let mut trace = BufWriter::new(File::create_new("schedule.tsv")?);
    writeln!(trace, "seq\tsched_us\tcase_index\tpath")?;
    let mut seq = 0;
    for sec in -pre..window {
        for Call {
            delta,
            ep,
            case_index,
            path,
        } in plan(&suite, &mut rng, m)
        {
            let t = sec * SECOND + delta;
            sleep_until(clock.at(t - LEAD_US)).await;
            writeln!(trace, "{seq}\t{t}\t{case_index}\t{path}")?;
            let url = format!("{BASE}{path}");
            let state = sh.clone();
            state.inflight.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                timed(&state, ep, url, t, case_index, seq).await;
                state.inflight.fetch_sub(1, Ordering::SeqCst);
            });
            seq += 1;
        }
    }
    trace.flush()?;
    sleep_until(clock.at(window * SECOND)).await;
    tokio::time::timeout(Duration::from_secs(90), async {
        while sh.inflight.load(Ordering::SeqCst) > 0 {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .context("incomplete drain")?;
    drop(stop);
    sampler
        .join()
        .map_err(|_| anyhow::anyhow!("CPU sampler panicked"))??;
    let recs = sh.recs.lock().expect("request log mutex poisoned");
    ensure!(recs.len() == seq, "requests unaccounted for");
    let mut w = BufWriter::new(File::create_new("requests.csv")?);
    writeln!(
        w,
        "ep,sched_us,sent_us,done_us,status,case_index,seq,op,validation,bytes"
    )?;
    for r in recs.iter() {
        writeln!(
            w,
            "{},{},{},{},{},{},{},{},{},{}",
            r.ep,
            r.sched,
            r.sent,
            r.done,
            match &r.status {
                Ok(code) => code.as_str(),
                Err(error) => error,
            },
            r.case_index,
            r.seq,
            r.op,
            r.validation,
            r.bytes
        )?;
    }

    w.flush()?;
    let meta = serde_json::json!({
        "pre_s": pre, "window_s": window, "seed": seed, "target_qps": rate,
        "tick_hz": std::env::var("TICK_HZ")?.parse::<u32>()?
    });
    serde_json::to_writer(File::create_new("meta.json")?, &meta)?;
    Ok(())
}

#[test]
fn stream_counts() {
    let cases = load().unwrap();
    assert_eq!(cases.len(), 620);
    assert!(
        cases
            .iter()
            .all(|c| !c.typed.is_empty() && !c.full.is_empty())
    );
    for m in [1, 2] {
        let plan = plan(&cases, &mut Rng(101), m);
        assert!(plan.windows(2).all(|p| p[0].delta <= p[1].delta));
        for (ep, n) in [883, 252, 1535].into_iter().enumerate() {
            assert_eq!(plan.iter().filter(|x| x.ep == ep as u8).count(), n * m);
        }
    }
}

#[test]
fn full_queries() {
    let cases = load().unwrap();
    let mut rng = Rng(10);
    for c in &cases {
        let q = query(c, 1, &mut rng);
        assert!(q.contains(&enc(&c.full)));
        assert_eq!(
            operation(&q),
            if c.address { "geocode" } else { "place_search" }
        );
    }
}

#[test]
fn first_peak_arrivals() {
    let cases = load().unwrap();
    let calls = plan(&cases, &mut Rng(101), 1);
    assert_eq!(calls[0].delta, 1_017);
    assert_eq!(calls[0].case_index, 534);
    assert_eq!(calls[0].path, "/reverse?lon=-77.007619&lat=38.873289");
    assert_eq!(
        calls[2].path,
        "/autocomplete?q=jfk%20ter&focus=-73.97799,40.67212&limit=5"
    );
}

#[test]
fn empty_and_invalid_results_are_distinct() {
    use serde_json::json;
    assert_eq!(validate(&json!({})), "invalid");
    assert_eq!(validate(&json!({"features": []})), "empty");
    let mut body = json!({"features":[{"properties":{},"geometry":{"coordinates":[-180,90]}}]});
    assert_eq!(validate(&body), "ok");
    body["features"][0]["geometry"]["coordinates"][1] = json!(91);
    assert_eq!(validate(&body), "invalid");
}
