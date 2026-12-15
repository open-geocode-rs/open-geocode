# Rideshare benchmark

This benchmark measures geocoding throughput and latency at 2,670 and 5,340 requests per second using a synthetic rideshare workload.
[The original 16 trials](results.csv) cover 3,043,800 timed requests on a shared 32-vCPU AMD EPYC Milan VM.

| Requests per second | Peak | Double |
| --- | ---: | ---: |
| Autocomplete | 883 | 1,766 |
| Address and place search combined | 252 | 504 |
| Reverse | 1,535 | 3,070 |
| Total | 2,670 | 5,340 |

Each stream draws uniformly with replacement from [620 cases in 20 US and Canadian metros](cases.tsv).
The client schedules arrivals randomly within each second without waiting for replies.
Autocomplete sends up to seven characters and attempts a last-key typo on 1.5% of prefixes longer than one character.
Full queries use `/geocode` for addresses and `/places` otherwise.
Reverse uses the pickup or destination with up to 50 m of jitter per axis.

## Run

Use Linux x86-64 with CPUs 0 through 31, a systemd user manager, cgroup v2 and enough space in the user runtime tmpfs for a private Pack copy.
Install stable Rust, Python 3.10+, OpenSSL, curl with HTTP/2, GNU coreutils, ss and taskset.
Supply the [Envoy 1.40.2 Linux x86-64 binary](https://github.com/envoyproxy/envoy/releases/tag/v1.40.2), a private `pack.ogp` and its adjacent `pack.ogp.places`.
The runner checks Envoy's SHA-256 and drops cached source pages as it copies the Pack.

From the repository root, run

```sh
cargo build --release --locked --bin open-geocode
export OG="$PWD/target/release/open-geocode"
export ENVOY=/path/to/envoy
cd bench/rideshare
./run.sh /path/to/pack.ogp
```

The default runs three peak trials on 15 serving vCPUs.
Append `check` for a three-second smoke test or `all` for the full matrix.
Each invocation writes raw logs, hashes and a new CSV under `results/run-*/`.
To rebuild a report, pass the trial directories to `python3 report.py`.

| Serving vCPUs | Memory cap | Trials in `all` |
| ---: | ---: | --- |
| 30 | 12 GB | Setup check, then three alternating peak and double pairs |
| 16 | 11 GB | Three peak |
| 14 | 10 GiB | Three peak |
| 13 | 10 GiB | One peak |
| 15 | 10 GiB | Three peak |

Each row starts a fresh stack with swap off.
The Rust client uses CPUs 0 and 1 with 16 HTTP/2 clients over loopback TLS.
Envoy forwards HTTP/1.1 to og without retries or response caching.
The engine keeps its caller cache.
The CPU mean covers og alone.
The memory peak includes og, Envoy and the private tmpfs copy since stack launch.

## Read the results

Seeds 101 to 103 drive peak and 201 to 203 drive double.
Each trial warms up for 35 seconds and measures 60 seconds.
Latency runs from scheduled dispatch to the last byte, including queueing.
The client times out three seconds after sending.
Per-trial p50 and p99 include errors and late completions.
Pool rates by dividing summed counts by summed durations for each endpoint.

A trial passes when every endpoint returns HTTP 200 for every request and at least 99% meet its deadline.
Allow 100 ms for autocomplete, 150 ms each for geocode and place search, and 50 ms for reverse.
The `all` row passes only if all four endpoints pass.
Empty replies count as HTTP 200.
`valid_nonempty_on_time` also requires features with properties and coordinates in range.
These checks cannot establish geographic accuracy.

The reporter checks the mix each second, full-query routing, every scheduled request against its completion, and both Envoy totals including warm-up.
An invalid run stops the report.
A missed deadline stays in the CSV.

## Original inputs

The archived trials used [og d8af9e05](https://github.com/open-geocode-rs/open-geocode/commit/d8af9e05122542d236b4debfc5ba6fb33038d385) and US and Canada Pack `dd4054b1-e4cf-4f75-8ecc-6d7d28c3ed9e` with 219,743,538 records.
The Pack is separate from this repository.
Different data can change the cost of a query.

```text
31efc3c1dcc7d514d40ad5c5de2ae48e419d84ac78d8387416bcfc818102f75a  pack.ogp
4537975d4a232027a6cd0d92dc8ea643bd228f82b4a5985f26471d02f0a87762  pack.ogp.places
```
