---
title: Build a pack
description: Build an OpenGeocode pack from OpenStreetMap, add address points and places from other sources, set memory and disk limits, and resume a stopped build.
---

Use `og build` to download a region's OpenStreetMap extract and build a pack from it.
A pack holds the records and the indexes og uses to search them.

```sh
og build --region canada/ontario
```

## Pick a region

`--region` takes a catalog id, such as `canada/ontario` or `germany`.
To browse the catalog, run `og` with no arguments.

### Several regions

To build one pack that covers several regions and is served by one process, repeat `--region`.

```sh
og build --region canada/ontario --region canada/quebec --name canada-east
```

`--name` sets what the pack is called.
It defaults to the region ids joined together.

:::note
og refuses two regions where one contains the other, such as `canada` and `canada/ontario`, because the pack would index the same places twice.
Build the wider one alone.
:::

## Add OpenAddresses

Add `--openaddresses` to include address points missing from OpenStreetMap in the countries the pack covers.
Set `OA_TOKEN` to your OpenAddresses API token.

```sh
export OA_TOKEN=...
og build --region canada/ontario --openaddresses
```

If you already have the OpenAddresses collection ZIP, pass `--openaddresses-zip collection-global.zip` to `open-geocode pack build`.
The build reads the archive directly without a token.

## Add U.S. TIGER data

Add `--tiger` to include Census geography and street address ranges for the U.S. area your pack covers.
The ranges give an estimated coordinate for a house number that has no mapped address point.

```sh
og build --region us/california --tiger
```

og caches the county and state Census archives under `<pack>/tiger` and reuses them in later builds.
In vendor-compatible responses, a Census ZIP Code Tabulation Area fills a missing ZIP code when neither the address source nor the street has one.

Use `--openaddresses --tiger` for both sources, or [download the USA pack](/docs/guides/download-packs/), which has both.

## Add Overture Maps Places

Add `--overture` to include named places such as shops and venues in a regional or planet pack.
The import requires og 1.1.0 or newer and [DuckDB CLI](https://duckdb.org/install/) 2.0 or newer on `PATH`.

```sh
og build --region canada/ontario --overture
```

og checks the source licences and keeps the OpenStreetMap record when it confirms a duplicate.
To find an imported place by ID, pass `overture:places:<GERS UUID>` in the `ids` parameter of [`/places`](/docs/api/operations/places/).

## Add Japan chiban (地番)

Add `--japan-chiban` to include land registry lot points from selected municipalities in Japan.
Use og 1.1.0 or newer.

```sh
og build --region japan --japan-chiban
```

The [November 2026 release](https://github.com/open-geocode-rs/open-geocode/releases/tag/japan-chiban-2026-11) contains about 37.3 million lot points.
og verifies and caches the download under `<pack>/japan-chiban`. The compressed CSV is about 400 MB.
og keeps lot numbers separate from house numbers.

## Add local files

Use `open-geocode pack build --addresses [DATASET=]PATH` to add address points from a local file.
Use a CSV with `LON`, `LAT`, `NUMBER` and `STREET` columns or an OpenAddresses GeoJSON file with one feature per line.
Prefix a path with `DATASET=` to set the source name. Repeat `--addresses` to add several files.

To include time zones in results, pass `--timezones` to `open-geocode pack build` with the unpacked `timezones.geojson` from [timezone-boundary-builder](https://github.com/evansiroky/timezone-boundary-builder/releases).

## Memory and disk

Before it starts, og checks that the machine has enough memory and disk for the build.
These flags change what it may use.

### `--memory-budget-mb`

Sets the memory, in MiB, for the build's buffers.
When it is not set, og sizes the budget to what the machine can spare.

```sh
og build --region germany --memory-budget-mb 8192
```

### `--scratch-budget-mb`

Sets the most scratch disk, in MiB, the build may hold at once.
As the build nears the cap, it compresses its spill harder.
If it still can't fit, it stops early.

### `--force`

Builds even when the pre-flight check finds too little memory or disk.

:::tip[Performance]
The whole planet, from OpenStreetMap alone, built in 2 h 51 min on a 24-core, 32 GB desktop with a 9 GB memory budget.
The result was one 17.9 GB file with 233.7 million records.
:::

## Stopped builds

Press Ctrl-C to stop a build.
og keeps its last checkpoint, so you can pick it up again.
Press Ctrl-C twice to quit at once.

### `--resume`

Continues a stopped build of this pack from its last checkpoint.
If there is no checkpoint, it starts over.

```sh
og build --region canada/ontario --resume
```

### `--fresh`

Clears what a stopped build left behind, and starts over.

### `--download`

Downloads the extract again, even if one is already on disk.

## Offline builds

Every build trains its address parser on a [versioned set of typed queries](https://github.com/open-geocode-rs/open-geocode/releases/tag/typed-queries-2026-11).
The first build verifies and caches it under `<pack>/typed-queries`, a download of about 6 MB.

From og 1.2.0, every build also takes its admin and place areas from a [pinned planet snapshot](https://github.com/open-geocode-rs/open-geocode/releases/tag/admin-areas-2026-10-26-r4).
The first build downloads the snapshot's index and only the data blocks its region needs, and caches them under `<pack>/admin-areas`.
A Monaco build downloads about 6.7 MB.

Later builds reuse both caches and make no network requests for them.
To build without a network connection, copy these files into the pack directory, then build from a local extract with `open-geocode pack build --input <file>.osm.pbf`.

```text
<pack>/typed-queries/typed-queries-2026-11.tsv.zst
<pack>/admin-areas/admin-areas-2026-10-26.index
<pack>/admin-areas/admin-areas-2026-10-26.data.NNN   every numbered part
```

You can also copy both folders from an earlier build.

## Where files go

og keeps its files in its home directory.
That is `OG_HOME` if it is set, otherwise the platform's local data directory, such as `~/.local/share/open-geocode` on Linux or `~/Library/Application Support/open-geocode` on macOS.

```text
<home>/pbf/<region id>.osm.pbf    a downloaded extract
<home>/packs/<region slug>/       a pack
<home>/builds.jsonl               one line per finished build
```

## Data licensing

A pack built from OpenStreetMap is a derivative of ODbL-licensed data.
Show the credits in `geocoding.attribution` wherever you show results.
Follow the license terms of the data you build from.

A build leaves out OpenAddresses data sets whose licence forbids commercial use or serving, and warns about each one.
For a pack used only for non-commercial purposes, pass `--openaddresses-non-commercial` to `open-geocode pack build` to include the non-commercial ones.
