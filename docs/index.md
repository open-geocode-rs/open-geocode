---
title: What is OpenGeocode?
description: OpenGeocode (open-geocode, or og) is a free, open-source, self-hosted address geocoder in pure Rust. It answers forward, autocomplete, reverse and batch queries from one file built from open data.
---

OpenGeocode (open-geocode, or og) is a self-hosted geocoding engine written in Rust.

It answers forward, autocomplete, reverse and batch queries from one memory-mapped file called a **pack**.
A pack holds the records and the indexes og uses to search them.

og builds packs from [OpenStreetMap](https://www.openstreetmap.org/) and [OpenAddresses](/docs/guides/build-a-pack/#add-openaddresses), the address points governments publish, for areas from a city to the whole planet.
Build a pack with `og build` or [download the USA pack](/docs/guides/download-packs/), then serve it with `og serve`.

```sh
export OA_TOKEN=...                                # your OpenAddresses API token
og build --region canada/ontario --openaddresses   # OpenStreetMap plus OpenAddresses
og serve canada-ontario                            # serve its HTTP API on port 8080
og                                                 # or do both from the interactive interface
```

The server reads directly from the pack.
To update the data, replace the pack and restart the server.

## What's inside

- [`/geocode`](/docs/api/operations/geocode/) turns an address into coordinates, from free-form text or from fields already split apart.
- [`/places`](/docs/api/operations/places/) finds a landmark, shop or town by name, or a place by its stable id.
- [`/autocomplete`](/docs/api/operations/autocomplete/) suggests addresses as someone types.
- [`/reverse`](/docs/api/operations/reverse/) finds the nearest address to a point, with its locality, region and country.
  Pass `layer=` to get only the nearest street, or only the town the point lies in.
- For batches, send up to 1,000 lookups in one request to `/geocode`, `/places` or `/reverse`, upload a CSV to [`/jobs`](/docs/api/operations/create/), or geocode a whole CSV offline with [`open-geocode geocode batch`](/docs/guides/batch-csv/).
- og also answers supported Google, Mapbox, HERE and Precisely requests from your pack. See [Compatibility](/docs/compatibility/).
- Run `og` to pick a region, build it, search it and geocode CSV files from the terminal.

[Get started](/docs/quickstart/) with an Ontario pack and your first query.

## What is geocoding?

Geocoding turns an address written as text, such as `10 King Street, Toronto`, into coordinates on a map.
Reverse geocoding goes the other way, from a point, such as one from a phone's GPS, to the address at that spot.

Optional sources include OpenAddresses, U.S. TIGER, Overture Maps Places, and Japan chiban (地番).
See [Build a pack](/docs/guides/build-a-pack/) for what each source adds and how to include it.

## Design goals

- **Speed.** On 16 vCPUs and 64 GiB, og answered a Netherlands forward query in 0.72 ms at the median, against 2.0 ms and 4.7 ms for the two open-source geocoders in the benchmark, and reached about 6× their peak forward throughput.
  On 1 vCPU and 1 GiB, og sustained 100 forward requests per second.
  See [Benchmarks](/docs/benchmarks/).
- **One file.** A pack holds the records, their text index and their spatial index.
  To deploy og, copy the binary and the pack.
  Ontario's pack is 324 MB.
- **Fast builds.** Ontario's 2 million addresses build in about a minute on a 24-core machine.
  The whole planet builds in under 3 hours on a 32 GB desktop.
- **Accuracy.** [MESSY STREETS](https://arxiv.org/abs/2609.01612) is a benchmark of real addresses copied verbatim from the web.
  og returned a full answer for 94.4% of queries and a fallback area for the rest. Its first answer was in the same four-character geohash cell as the target for 93.9% of queries. See [Benchmarks](/docs/benchmarks/) for the test setup.
- **Privacy.** og runs on your own hardware.
  No address leaves your network, and there is no per-lookup fee.
- **Scale to zero.** The server memory-maps the pack at startup and reads its pages as needed.
  See [Serve the API](/docs/guides/serve/#deploying) for deployment options.

## How it works

- A semi-Markov CRF labels the parts of an address.
  og trains it on every build, from the addresses that pack serves.
- A Tantivy text index and FST dictionaries find candidates.
  Levenshtein automata tolerate typos, and Unicode transliteration matches across scripts.
- For reverse lookups, Hilbert-packed R-trees find nearby records, and point-in-polygon tests on real admin boundaries name their locality, region and country.
- Every forward answer carries an accuracy tier (`rooftop`, `interpolated`, `street`, `centroid` or `approximate`) and a score.
  A calibrated pack also returns a `confidence` between 0 and 1.
  See [Responses](/docs/responses/).
