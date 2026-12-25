---
title: Downloads
description: Download the USA geocoding pack or the world places index for offline lookups.
tableOfContents: false
editUrl: false
prev: false
next: false
---

Download the USA pack to serve the geocoding API, or the world places index to look up places from coordinates.

| Dataset | Updated | Size | Download |
| --- | --- | ---: | --- |
| **United States** <span data-pack-contents="usa-pack-contents" aria-label="USA pack contents">OpenStreetMap data, extra addresses from OpenAddresses, and U.S. Census TIGER address ranges. Needs og 1.1.0 or newer.</span> | <time datetime="2026-12-02">Dec 2, 2026</time> | 6.76 GB | <a href="https://downloads.opengeocode.com/packs/2026-12-02-s12/usa.ogp" download="usa.ogp">usa.ogp</a> |
| **World places index** <span data-pack-contents="world-places-index-contents" aria-label="World places index contents"><strong>8,163,235 records</strong>, including <strong>3,450,000 points of interest</strong>.</span> | <time datetime="2026-12-01">Dec 1, 2026</time> | 83.48 MB | <a href="https://downloads.opengeocode.com/indexes/2026-12-01-c75a0585dda4/world-places.mmap" download="world-places.mmap">world-places.mmap</a> |
| **Planet pack** | | ~30 GB | Not published |

The **world places index** (`OGPLAC12`) powers the [map demo](https://maps.opengeocode.com/). Use the JavaScript decoder below to query it offline.
The **planet pack** covers the whole world and runs with `og serve`.

The USA pack uses schema 12, which og 1.1 reads.
Until a schema 13 USA pack is published, serve it with [og 1.1.1](/docs/installation/#install-a-specific-version).
See [Pack compatibility](/docs/pack-compatibility/) for which og versions read which packs.
The [download index](https://downloads.opengeocode.com/) has checksums, data attribution, and an offline lookup example.

## Use the world places index offline

Download `world-places.mmap` from the table above. [Download the offline lookup tool (.zip)](/downloads/world-places-decoder-c75a0585dda4.zip) and extract it into the same directory. Run this with Node.js 22 or later, passing latitude first and longitude second.

```sh
node lookup.mjs 35.6595 139.7005
```

This prints `Dōgenzaka 2, Shibuya, Tokyo, Japan`. After setup, lookups run offline.

### Use it in your own code

```js
import { readFile } from 'node:fs/promises';
import { PlaceIndex } from './lookup-fast.mjs';

const data = Uint8Array.from(await readFile('world-places.mmap')).buffer;
const index = new PlaceIndex(data, { places: [] });
console.log(index.resolve(35.6595, 139.7005)?.label);
```

Load the index once and reuse it for subsequent lookups.

## Serve the pack

Serve it from the directory you downloaded it to.

```sh
og serve ./usa.ogp --bind 127.0.0.1:8080
```

See [Serve the API](/docs/guides/serve/) for more options.
For any other region, [build a pack](/docs/guides/build-a-pack/).
