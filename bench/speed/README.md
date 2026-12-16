# Netherlands speed benchmark

Run `python3 report.py` to reproduce the README table from [imports](imports.csv), [starts](starts.csv) and [timed windows](windows.csv).
The results measure HTTP speed and resource use.
They do not grade address accuracy.

## Workload

The December 1, 2026 Geofabrik Netherlands extract supplied 9,606,962 nodes with a street, house number, city and postcode.
Map data © [OpenStreetMap contributors](https://www.openstreetmap.org/copyright).
[prepare.py](prepare.py) samples 8,192 addresses and writes matching requests for each [endpoint](endpoints.json).

| Operation | Input | Requested results |
|---|---|---:|
| Forward | Street and house number, then city | 1 |
| Reverse | Exact address coordinates | 1 address |
| Autocomplete | House number and first two thirds of the street name | 5 |

[og d8af9e05](https://github.com/open-geocode-rs/open-geocode/commit/d8af9e05122542d236b4debfc5ba6fb33038d385) included Dutch administrative areas and used its default reverse radius.
Photon 1.3.0 imported the addresses in dump format and used `/api` for both text operations.
Pelias ran with Elasticsearch and libpostal, without administrative lookup.
It split some house numbers into separate documents, yielding 9,607,380 documents.

## Measurements

Imports ran in parallel on separate groups of eight vCPUs, excluding input preparation.
The recorded Pelias import time is an estimate from log timestamps.
Index size counts directory bytes.
Readiness averages two starts, polling every 400 ms after staging the index.
Peak RAM includes charged page cache and was sampled during forward and autocomplete only.

**Tested ceiling.** Each engine ran alone on 16 vCPUs with 64 GiB of RAM.
On eight other vCPUs, `oha` sent uncompressed loopback requests over 64 connections for an eight-second warm-up and a five-second sample.
The first target was about 95% of the sampled rate.
A failure reduced the target by about 6%.
Three consecutive ten-second windows had to pass at one target with 256 connections and latency correction.
The table shows median achieved throughput, median p50 and worst p99 at that rate.
Higher rates may also pass.

**Floor.** [measure.py](measure.py) tries selected CPU and memory pairs in order for each engine.
Each operation must pass at 100 req/s on three fresh starts at the same size, with no swap.
Each start uses eight seconds of warm-up and ten seconds of measurement per operation, about 1,000 timed requests.
The engines can run concurrently on separate CPUs and share disk bandwidth.
The table shows the smallest passing pair tested for each operation.

Both tests require HTTP 200 throughput of at least 99% of target, at least 99.9% HTTP success and p99 below 100 ms.

## Run

Use a dedicated Linux host with CPUs 0 through 29 available, memory for a 64 GiB server plus clients, systemd, cgroup v2 and Docker with the systemd driver.
The scripts assume the `ubuntu` user with UID and GID 1000, passwordless sudo and Docker access.
Install Python 3.10+, osmium-tool 1.19, oha 1.17.0, curl, jq and taskset.
Use the pinned [Pelias images](images.txt) and a Photon directory containing `jdk/bin/java` and `photon-1.3.0.jar`.
[run.sh](run.sh) checks the source, JAR, filtered extract and query hashes.

```sh
export O=/absolute/path/to/open-geocode
export P=/absolute/path/to/photon
export WORK=/absolute/path/to/new-directory
./run.sh build /absolute/path/to/netherlands.osm.pbf
./run.sh smoke
./run.sh run
```

Build creates the work directory.
Each run prints its results directory and keeps a private copy of the index per start.
Allow space for those copies and the input files.
Run `python3 report.py /path/to/run.directory` to regenerate a completed run's table.
