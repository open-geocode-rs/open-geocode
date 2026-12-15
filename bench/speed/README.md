# Utrecht speed benchmark

Compare forward, reverse and autocomplete over loopback HTTP.
Run `python3 report.py` here to summarize the [recorded windows](windows.csv), including the three passes behind each published rate.
The CSV retains the failed probes and client timing misses.
[Startup records](starts.csv) give the CPU and memory limits and OOM kills.

## What the numbers mean

Each engine serves the same 4,096 cases in the same order, cycling through the list.
Forward uses street and number, reverse uses the address point, and autocomplete uses the number and the first two thirds of the street name.
Forward and reverse request one result and autocomplete requests five.
Photon uses its search endpoint for autocomplete.

The client schedules requests independently of replies.
Latency runs from scheduled arrival through receipt of the response body.
Achieved throughput counts HTTP 2xx responses through the last completion, including any time beyond the scheduled window.
Report the median achieved rate and worst p99 across three consecutive 10-second passes at one offered rate.

- p99 latency below 100 ms and p99 dispatch lag below 2 ms.
- At least 99% of the offered rate achieved and at least 99.9% valid responses.
- At most 0.1% of requests return a different ordered list of candidate IDs from the same engine at low load.

An empty list is valid.
This checks stability under load.
See [reverse correctness](../README.md#reverse-correctness) for geographic accuracy.

After 12 seconds of warm-up, an 8-second reference run at 512 req/s covers all cases.
Five-second probes double from 1,000 up to 40,000 req/s, then narrow the interval before confirmation.
A late client gets one retry.
Repeated timing misses during probing can lower the selected rate.
The packaged runner stops if the client is still late during confirmation.
A rejected window cannot establish a server limit.
og passed the highest reverse rate tried.
The fixed-response control checks client timing with a 1,200-byte body.

## Recorded run

The 32-vCPU AMD EPYC Milan VM gave each engine 8 vCPUs and 12 GiB including charged page cache, with swap disabled.
Three client processes used six other vCPUs.
For og reverse, six clients used the other 24 vCPUs after the smaller client allocation missed the 42,000 req/s control.
The other wide tests shared the host with a rideshare run on separate CPUs.
The small configurations ran concurrently on disjoint CPUs.
The runner below runs engines sequentially to reduce interference.

For the small tests, each of three fresh starts warms both operations for five seconds each, then serves 100 req/s for six seconds per operation.
The third start also tests higher rates in three 10-second windows.
These checks establish working configurations for this extract only.

## Reproduce

Use a disposable Linux VM with CPUs 0 to 31, systemd, cgroup v2, Docker with the systemd driver and passwordless sudo for user ubuntu (UID 1000).
Reserve ports 4400, 9200, 17100, 17200, 17300 and 17105 and the utog, utphoton and utrechtbench slices.
Run one benchmark at a time.
Install stable Rust, Python 3 with NumPy 1.22 or newer, osmium, curl, jq and taskset.
NumPy calculates percentiles over the combined request timings from all client processes.
Set O to the absolute path of the release open-geocode executable and P to a directory containing photon-1.3.0.jar and jdk/bin/java (Java 21).
The run used og engine code matching commit 1d0d2654 and the [pinned Pelias images](images.txt).

```sh
export O=/path/to/open-geocode P=/path/to/photon
bash engine.sh build
./run.sh smoke
./run.sh
```

Build once in a fresh checkout.
`build.csv` records import time and bytes in each index directory.
Times exclude the shared input preparation and include Elasticsearch startup for Pelias.
Disk counts exclude images and external services.
`starts.csv` in a new run records milliseconds from launch setup to the first successful address probe, including private index copying.
The archived startup measurements used whole seconds.
Smoke checks that all nine workloads return parseable responses.
Each invocation writes a new directory under results and leaves index copies and stopped containers on the VM.
Run `python3 report.py results/run-XXXXXXXX/*/windows.csv` to summarize a complete run.

## Additional measurements

- `./run.sh scale` measures og at 1, 2, 4 and 8 serving vCPUs with 12 GiB.
- `./run.sh floor og` checks 1 through 8 vCPUs at 12 GiB, then bisects memory in 32 MiB increments at the first passing CPU count.
  Substitute `photon` or `pelias` for `og`.
  A size must pass 100 req/s separately for both directions on three fresh starts.
  A missed dispatch target or setup error stops the search.
  A performance miss or an OOM kill rejects the size.
  The search assumes that more resources help and can miss a smaller working size when timings vary.

These modes write their own windows and startup records.
The published table uses the recorded three-engine run.

## Data

[OpenStreetMap contributors](https://www.openstreetmap.org/copyright) supply the [address extract](addresses.osm.pbf) under the [Open Database License](https://opendatacommons.org/licenses/odbl/1-0/).
The Netherlands snapshot is dated 2026-12-01 20:58 UTC.
The clip spans 5.085 to 5.15 east and 52.07 to 52.11 north.
It retains 97,734 Utrecht nodes with street, house number, city and postcode.
Seed 42 selects points without another address in the same or an adjacent roughly one-metre cell.

og builds with Netherlands area context.
Photon imports the nodes as a Nominatim-format stream.
Pelias uses the OSM importer, Elasticsearch, libpostal and API without administrative lookup, Placeholder or point-in-polygon services.
The small warm index and repeated address queries limit how far these rates generalize.
