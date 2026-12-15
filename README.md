<p align="center">
  <a href="https://opengeocode.com">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="assets/logo-dark.png">
      <img src="assets/logo-light.png" alt="open-geocode" width="220">
    </picture>
  </a>
</p>

<h1 align="center">open-geocode</h1>

<p align="center">Fast, lightweight, self-hosted geocoding in pure Rust.</p>

<p align="center">
  <a href="https://github.com/open-geocode-rs/open-geocode/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/open-geocode-rs/open-geocode/ci.yml?branch=main&style=flat-square&label=ci" alt="CI"></a>
  <a href="https://crates.io/crates/open-geocode"><img src="https://img.shields.io/crates/v/open-geocode.svg?style=flat-square" alt="crates.io"></a>
  <a href="https://docs.rs/open-geocode"><img src="https://img.shields.io/docsrs/open-geocode?style=flat-square" alt="docs.rs"></a>
  <a href="LICENSE"><img src="https://img.shields.io/crates/l/open-geocode.svg?style=flat-square" alt="license"></a>
</p>

<p align="center">
  <a href="https://opengeocode.com/docs/"><b>Docs</b></a> •
  <a href="https://opengeocode.com/docs/quickstart/"><b>Quickstart</b></a> •
  <a href="https://opengeocode.com/docs/api/"><b>API</b></a> •
  <a href="https://opengeocode.com/docs/benchmarks/"><b>Benchmarks</b></a>
</p>

`open-geocode` is a self-hosted address geocoding engine built entirely on open data (OpenStreetMap and OpenAddresses).
Forward, autocomplete, reverse and batch geocoding, served from one file.

On [97,734 addresses in Utrecht](#speed), og sustained 11,500 forward, 40,000 reverse and 18,400 autocomplete requests per second in separate tests on 8 vCPUs.
og is an alternative to commercial API quotas and to the days-long builds of Pelias and Nominatim, whether for a single region or for global geocoding.

**Features**

- **Parser:** semi-Markov CRF trained at index build time from sampled map records and labelled queries for the countries covered.
  The index embeds the trained weights.
- **Search:** free-form and structured addresses, places and landmarks.
  Tantivy, FST dictionaries and Levenshtein automata handle partial queries and typos.
  Results favour the geographic areas named in the query.
- **Autocomplete:** addresses and places in one list, with abbreviation expansion, proximity ranking and matched text highlights.
- **Reverse:** Hilbert-packed R-trees and point-in-polygon lookups return nearby addresses, streets and containing administrative areas.
- **Results:** field-level match reporting, explicit fallbacks, five positional accuracy tiers and calibrated confidence for eligible address queries.
- **Batch:** forward and reverse geocoding over JSON, CSV and JSONL, with streaming file uploads and results.
- **Compatibility:** endpoints for Google, HERE, Mapbox and Precisely clients.

## Why open-geocode?

Geocoding your address data through a commercial API means per-lookup fees after the free tier, rate limits, and every address sent to a third party.

Nominatim and Pelias, the open-source options, have no batch endpoint and are hard to self-host.
Nominatim needs PostgreSQL with PostGIS, and a planet import takes days on a machine with 64 GB of RAM.

open-geocode runs on your own hardware: drop in a CSV, get it back with coordinates, and no address leaves your network.

There is no PostgreSQL or Elasticsearch to keep running, and an update is a new file swapped in.
Because the file is memory-mapped, og runs on scale-to-zero platforms like Cloud Run or Fly Machines and costs next to nothing between batches.

## Benchmarks

### Accuracy

[MESSY STREETS](https://arxiv.org/abs/2609.01612) (Gaere and von Wangenheim, SIGSPATIAL 2026) is a benchmark of verbatim addresses taken from the web, each verified to exist.
The paper ranked 12 geocoders by Candidate Return Rate (CRR).
og ran the same [gold queries](bench/data/messy-streets/) against the December 2026 planet Pack.
Values are percentages, shown as mean ± standard deviation across 10 sets of 100 queries per resolution.

| Geocoder | CRR (%) | GH1 (%) ±2500 km | GH4 (%) ±20 km | GH6 (%) ±0.6 km |
| --- | ---: | ---: | ---: | ---: |
| Google Maps v3 | 100.0±0.0 | 100.0±0.0 | 98.6±0.7 | 88.3±2.0 |
| MapQuest v1 | 100.0±0.0 | 98.5±0.5 | 97.1±0.5 | 84.0±1.5 |
| **open-geocode** † | **100.0±0.0** | **99.4±0.5** | **95.3±2.2** | **79.6±2.9** |
| ArcGIS | 99.8±0.3 | 99.8±0.3 | 97.9±1.3 | 85.3±2.8 |
| Geoapify v1 | 99.7±0.4 | 99.2±0.5 | 96.3±1.2 | 79.1±3.7 |
| Here v7 | 99.1±0.6 | 99.0±0.5 | 97.6±0.5 | 85.1±2.0 |
| Mapbox v5 | 99.1±0.5 | 98.6±0.7 | 95.1±1.5 | 81.0±2.9 |
| OpenCage v1 | 98.4±1.0 | 97.4±1.0 | 90.2±1.8 | 68.2±2.9 |
| Azure Maps | 97.2±0.8 | 97.1±0.9 | 94.8±1.5 | 81.3±3.7 |
| Pelias v1 † | 96.6±1.8 | 94.1±2.5 | 85.9±3.3 | 67.8±4.4 |
| TomTom v2 | 94.0±1.3 | 93.9±1.4 | 91.8±1.7 | 79.4±3.6 |
| Photon † | 88.1±1.0 | 88.0±1.1 | 84.9±1.1 | 62.8±2.5 |
| Nominatim † | 68.2±4.3 | 68.2±4.3 | 66.6±4.7 | 55.6±3.6 |

CRR is the percentage of queries that return at least one candidate, including area fallbacks.
GH1, GH4 and GH6 are the percentages whose first result falls in the target geohash cell.
The distance labels follow the paper's notation.
† marks an open-source geocoder.
The other rows come from the paper's June 2026 evaluation.

<details>
<summary>How og was scored</summary>

[og d8af9e05](https://github.com/open-geocode-rs/open-geocode/commit/d8af9e05122542d236b4debfc5ba6fb33038d385) used a 33.74 GB planet Pack with 715.6 million records and a 0.93 GB place table.
After warm-up, each of the 959 distinct inputs went to `/geocode` as free text.
Two inputs exceeded the default one-second lookup limit and were retried with `--lookup-timeout-ms 20000`.
Each response counted wherever its input appeared in the 3,000 gold rows.
The first result was an area fallback for 101 distinct inputs.
Excluding fallbacks, og returned coordinates for 2,688 of 3,000 rows (89.6%).

</details>

### Speed

Each geocoder served the same 4,096 queries per operation from a warm index of 97,734 OpenStreetMap addresses in Utrecht.
Each had 8 vCPUs and 12 GiB of RAM.
The load generator used 6 separate vCPUs, or 24 for og reverse.

| Operation | **open-geocode** | Photon | Pelias |
| --- | ---: | ---: | ---: |
| Forward | **11,500 req/s** | 3,750 req/s | 4,250 req/s |
| Reverse | **40,000 req/s** | 1,850 req/s | 1,950 req/s |
| Autocomplete | **18,400 req/s** | 3,750 req/s | 5,300 req/s |
| Forward p99 | 20.72 ms | 17.80 ms | 96.27 ms |
| Reverse p99 | 16.67 ms | 12.76 ms | 63.24 ms |
| Autocomplete p99 | 27.34 ms | 10.56 ms | 58.83 ms |

Each rate passed three 10-second runs without errors.
Latency is the worst p99 at each engine's listed rate.
The highest reverse rate tested was 40,000 req/s.
Reverse queries used known address points.
Some tests shared the host with the rideshare benchmark on separate CPUs.

At 100 req/s, these configurations passed forward and reverse separately on three fresh starts.

| | **open-geocode** | Photon | Pelias |
| --- | ---: | ---: | ---: |
| Tested configuration | **1 vCPU / 160 MiB** | 2 vCPUs / 448 MiB | 1 vCPU / 3,584 MiB |

See the [speed benchmark and raw results](bench/speed/).

The [reverse benchmark](bench/README.md#reverse-correctness) grades levels separately against official Dutch data and OSM areas.

## Quick links

- Get started
  - [Quickstart](https://opengeocode.com/docs/quickstart/)
  - [Installation](https://opengeocode.com/docs/installation/)

- Guides
  - [Build a Pack](https://opengeocode.com/docs/guides/build-a-pack/)
  - [Download Packs](https://opengeocode.com/docs/guides/download-packs/)
  - [Serve the API](https://opengeocode.com/docs/guides/serve/)
  - [Batch geocode a CSV](https://opengeocode.com/docs/guides/batch-csv/)
  - [TypeScript client](https://opengeocode.com/docs/guides/typescript/)

- Data sources
  - [Add OpenAddresses](https://opengeocode.com/docs/guides/build-a-pack/#add-openaddresses)
  - [Add U.S. TIGER data](https://opengeocode.com/docs/guides/build-a-pack/#add-us-tiger-data)
  - [Add Japan chiban (地番)](https://opengeocode.com/docs/guides/build-a-pack/#add-japan-chiban-%E5%9C%B0%E7%95%AA)
  - [Add Overture Maps Places](https://opengeocode.com/docs/guides/build-a-pack/#add-overture-maps-places)
  - [Add timezones](https://opengeocode.com/docs/guides/build-a-pack/#add-local-files)

- Reference
  - [API reference](https://opengeocode.com/docs/api/)
  - [Responses](https://opengeocode.com/docs/responses/)
  - [Pack compatibility](https://opengeocode.com/docs/pack-compatibility/)
  - [Changelog](https://opengeocode.com/docs/changelog/)

- Migrate
  - [Compatibility overview](https://opengeocode.com/docs/compatibility/)
  - [Google](https://opengeocode.com/docs/compatibility/google/)
  - [HERE](https://opengeocode.com/docs/compatibility/here/)
  - [Mapbox](https://opengeocode.com/docs/compatibility/mapbox/)
  - [Precisely](https://opengeocode.com/docs/compatibility/precisely/)

## Use Cases

| Capability | Example use case |
|---|---|
| Forward geocoding | Turn customer, store, vendor, or service addresses into coordinates |
| Reverse geocoding | Convert fleet, delivery, device, or field-work GPS pings into readable locations using H3 candidate lookup and address-first gates |
| Autocomplete | Power address forms, checkout flows, internal tools, and store locators with Tantivy-native prefix queries |
| POI lookup | Find named businesses, schools, parks, and stations by name and town |
| Batch geocoding | Enrich CSVs, database tables, and large address lists without per-row API pricing |
| Search optimization | Handle messy addresses, abbreviations, partial queries, field-aware matches, interpolation ranges, and ranked candidates |
| Private data | Geocode internal addresses, custom places, service zones, or proprietary datasets |

## License

`open-geocode` is licensed under the [Apache License 2.0](LICENSE).
Versions up to and including 0.1.0 were released under the MIT License, and stay under it.

Third-party code dependencies remain under their own OSS licenses. Generated
Packs preserve source metadata needed for attribution and auditability; users are
responsible for following the license terms of the geospatial data they build
from.
