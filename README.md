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

Country-scale indexes build in minutes.
In the [speed benchmark](#speed), og handled 38% more forward queries, 11.1× as many reverse queries and 2.27× as many autocomplete queries per second as Pelias, the faster of the two competitors.
og is an alternative to commercial API quotas and to the days-long builds of Pelias and Nominatim, whether for a single region or for global geocoding.

**Features**

- **Parser:** semi-Markov CRF trained at index build time from sampled map records and labelled queries for the countries covered.
  The index embeds the trained weights.
- **Search:** free-form and structured addresses, places and landmarks.
  Tantivy, FST dictionaries and Levenshtein automata handle partial queries and typos.
  Results favour the geographic areas named in the query.
- **Autocomplete:** addresses and places in one list, with abbreviation expansion, proximity ranking and matched text highlights.
- **Reverse:** Hilbert-packed R-trees and point-in-polygon lookups return nearby addresses, streets and containing administrative areas.
- **Results:** field-level match reporting, five positional accuracy tiers and calibrated confidence for eligible address queries.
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
og ran the same [gold queries](bench/data/messy-streets/gold.jsonl) against the December 2026 planet index of 715.6 million records.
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

CRR is the percentage of queries that return at least one candidate.
GH1, GH4 and GH6 are the percentages whose first result falls in the target geohash cell.
The distance labels follow the paper's notation.
† marks an open-source geocoder.
The other rows come from the paper's June 2026 evaluation.

[Methodology](bench/data/messy-streets/)

### Speed

Each geocoder indexed the same 9.6 million OpenStreetMap addresses in the Netherlands.
Each operation used the same list of 8,192 inputs across all three engines.

| | **open-geocode** | Photon | Pelias |
|---|---:|---:|---:|
| **Build and startup** | | | |
| Index size | **0.275 GB** | 1.899 GB | 1.689 GB |
| Import time (8 vCPUs) | **1 min 17 s** | 3 min 05 s | 7 min 39 s |
| Ready after start | **0.45 s** | 4.95 s | 11.57 s |
| **Tested ceiling · 16 vCPUs, 64 GiB RAM** | | | |
| Peak RAM (forward and autocomplete) | **1.36 GiB** | 6.79 GiB | 17.42 GiB |
| Forward | **5,843 req/s** | 2,445 req/s | 4,245 req/s |
| Reverse | **41,440 req/s** | 2,898 req/s | 3,746 req/s |
| Autocomplete | **12,484 req/s** | 2,449 req/s | 5,489 req/s |
| Forward p50 / p99 | **4.09 / 11.15 ms** | 3.90 / 25.71 ms | 8.10 / 47.65 ms |
| Reverse p50 / p99 | **1.73 / 9.53 ms** | 3.81 / 39.64 ms | 7.33 / 48.09 ms |
| Autocomplete p50 / p99 | **2.58 / 12.56 ms** | 5.15 / 21.05 ms | 13.29 / 72.77 ms |
| **Floor at 100 req/s** | | | |
| Forward | **1 vCPU / 768 MiB** | 4 vCPUs / 4 GiB | 8 vCPUs / 8 GiB |
| Reverse | **1 vCPU / 512 MiB** | 2 vCPUs / 4 GiB | 2 vCPUs / 6 GiB |
| Autocomplete | **1 vCPU / 768 MiB** | 6 vCPUs / 6 GiB | 2 vCPUs / 6 GiB |

The ceiling rows show median throughput, median p50 and worst p99 across three 10-second runs.
The floor is the smallest configuration tested that passed on three fresh starts.
Each floor test ran one operation at 100 req/s for 10 seconds after 8 seconds of warm-up.
Each run required p99 below 100 ms and at least 99.9% HTTP success.
Reverse queries used known address points.

See the [speed benchmark and raw results](bench/speed/).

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
