use bytes::Bytes;
use http_body_util::{BodyExt, Empty};
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use serde_json::Value;
use std::{
    hash::{DefaultHasher, Hash, Hasher},
    io::Write,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::time::timeout;

#[tokio::main(worker_threads = 3)]
async fn main() {
    let args: Vec<_> = std::env::args().collect();
    let [rate, seconds, id, workers, epoch]: [usize; 5] = args[2..]
        .iter()
        .map(|x| x.parse().unwrap())
        .collect::<Vec<_>>()
        .try_into()
        .unwrap();
    let urls = Arc::new(
        std::fs::read_to_string(&args[1])
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect::<Vec<_>>(),
    );
    let http = Client::builder(TokioExecutor::new())
        .retry_canceled_requests(false)
        .build_http::<Empty<Bytes>>();
    let mut set = tokio::task::JoinSet::new();
    let start = Instant::now()
        + (UNIX_EPOCH + Duration::from_nanos(epoch as u64))
            .duration_since(SystemTime::now())
            .unwrap();
    let mut out = Vec::new();
    for i in (id..rate * seconds).step_by(workers) {
        let due = start + Duration::from_nanos((i * 1_000_000_000 / rate) as u64);
        if let Some(t) = due
            .checked_duration_since(Instant::now())
            .and_then(|d| d.checked_sub(Duration::from_micros(120)))
        {
            std::thread::sleep(t)
        }
        while Instant::now() < due {
            std::hint::spin_loop()
        }
        let client = http.clone();
        let urls = urls.clone();
        set.spawn(async move {
            let lag = due.elapsed().as_micros() as u64;
            let req = async {
                let r = client
                    .get(urls[i % urls.len()].parse().unwrap())
                    .await
                    .ok()?;
                let status = r.status().as_u16();
                let b = r.into_body().collect().await.ok()?.to_bytes();
                Some((status, b))
            };
            let (status, body) = match timeout(Duration::from_secs(2), req).await {
                Ok(Some((status, b))) => (status, (200..300).contains(&status).then_some(b)),
                Ok(None) => (0, None),
                Err(_) => (1, None),
            };
            let us = due.elapsed().as_micros() as u64;
            let hash = body.as_ref().and_then(|b| {
                let json: Value = serde_json::from_slice(b).ok()?;
                let fs = json["features"].as_array()?;
                let mut h = DefaultHasher::new();
                fs.len().hash(&mut h);
                for f in fs {
                    let p = &f["properties"];
                    if let Some(id) = p["id"].as_str() {
                        id.hash(&mut h)
                    } else {
                        p["osm_type"].as_str()?.hash(&mut h);
                        p["osm_id"].as_i64()?.hash(&mut h)
                    }
                }
                Some(h.finish())
            });
            [i as u64, lag, us, status as u64, hash.unwrap_or(0)]
        });
        while let Some(row) = set.try_join_next() {
            out.push(row.unwrap())
        }
    }
    while let Some(row) = set.join_next().await {
        out.push(row.unwrap())
    }
    let mut w = std::io::BufWriter::new(std::io::stdout());
    for row in out {
        for x in row {
            w.write_all(&x.to_le_bytes()).unwrap()
        }
    }
}
