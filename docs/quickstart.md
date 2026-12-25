---
title: Get started
description: Install OpenGeocode, build a pack for Ontario in about a minute, serve it, and send your first forward and reverse geocoding queries.
---

Build and serve a pack for Ontario, Canada. Use it to look up an address, a place name, and a pair of coordinates.
To use another region, choose its ID from the catalog.

## 1. Install og

[Install a prebuilt binary](/docs/installation/) for Linux, macOS or Windows.
Prebuilt binaries run without Rust or Cargo.
The [Cargo option](/docs/installation/#install-with-cargo) needs Cargo and Rust 1.88 or newer.

Both options install two binaries.

- `og` builds and serves packs, and opens the interactive interface.
- `open-geocode` runs batch CSV geocoding, benchmarks and lower-level pack tools.

Check that og is installed.

```sh
og --version
```

## 2. Build a pack

To use a prebuilt pack, [download and serve the USA pack](/docs/guides/download-packs/).
The queries below use the Ontario pack.

```sh
og build --region canada/ontario
```

og downloads Ontario's OpenStreetMap extract, then builds a pack from it.
It prints a line for each step, then a `Pack ready` line with the pack's path, record count and size.

:::tip[Performance]
Ontario's 2 million addresses build in about a minute on a 24-core machine, into one 324 MB file.
:::

## 3. Serve it

Serve the pack with `og serve`.

```sh
og serve canada-ontario
```

```txt
Serving <og home>/packs/canada-ontario at http://127.0.0.1:8080
```

## 4. Query it

Forward geocode a free-form address with `/geocode`.

```sh
curl 'http://127.0.0.1:8080/geocode?q=10+King+Street+Toronto'
```

Find a place by name, such as a landmark, a shop or a town, with `/places`.

```sh
curl 'http://127.0.0.1:8080/places?q=CN+Tower'
```

Reverse geocode a point with `/reverse`.

```sh
curl 'http://127.0.0.1:8080/reverse?lon=-79.38&lat=43.65'
```

All three endpoints return GeoJSON `FeatureCollection` objects with coordinates in `[longitude, latitude]` order.
Forward and place lookups include a ranking score. A reverse lookup includes the distance in metres to the nearest address, street or place.
See [Responses](/docs/responses/) for the fields.

## Use the interactive interface

og can also do all of this from an interactive interface in the terminal.
Run `og` with no arguments.

```sh
og
```

Pick a region from the catalog to build a pack. You can also search a pack or geocode a CSV file from the interface.

## Next steps

- [Build a pack](/docs/guides/build-a-pack/) covers multiple regions, optional data sources, and memory limits.
- [Serve the API](/docs/guides/serve/) covers the bind address, health checks and deploying.
- [Batch geocode a CSV](/docs/guides/batch-csv/) geocodes a whole file of addresses offline.
- The [API reference](/docs/api/) lists every endpoint and parameter.
