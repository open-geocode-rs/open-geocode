# Region catalog

`regions.json` lists the regions `og` can download and build.
`places.json` lists the map presets whose named objects are places, and `categories.json` the words that name each of them.
All three are generated from pinned upstream snapshots and never edited by hand.

```sh
python -I catalog/catalog.py generate                                  # rebuild the generated files offline
python -I catalog/catalog.py check                                     # CI: fails if anything is stale or unresolved
python -I catalog/catalog.py update geofabrik|openaddresses|overture|id-tagging-schema|id-tagging-schema-words|organicmaps|all  # refresh a pin
python -I catalog/catalog.py moved                                     # lists Geofabrik links that moved since the pin
```

Geofabrik moves extracts without notice.
`og build` reads Geofabrik's index for the region's current link, so a moved extract does not break a build.
The catalog keeps each region's id, name and parent, and the index id in `osm.id`.
The `Catalog sync` workflow runs `moved` every 3 hours and, when a link moved or a region appeared or went away, opens a pull request that runs `update geofabrik`.
`python3 -I -m unittest discover -s catalog` runs the offline tests of this tool.

Each region's OpenAddresses areas come from `upstream/extract-areas.json`, never from a hand list.
`update geofabrik` pins Geofabrik's extract outlines and runs `open-geocode areas cover` to list the countries and subdivisions each outline holds in the admin areas asset.
That step needs cargo and fetches the asset, about 2 GB, into `target/admin-areas`, or into `$OG_AREAS_CACHE` when set.
It also refreshes `outlines.json.zst`, the outlines a build clips address rows to.

Manual decisions (names, ISO codes, parents, groups) live in `curation.toml`, each with a `why`.
After an update, resolve what it reports there, run `generate`, and commit the snapshots, `sources.lock.json`, `curation.toml`, `upstream/extract-areas.json`, `outlines.json.zst` and the generated files together.

## Category sources

- iD tagging schema (ISC), pinned to the version of `upstream/id-tagging-schema.json`.
  Preset names, aliases and terms in every translated language, and the tags, fields and translated names that put presets in groups.
- Organic Maps `data/categories.txt` (Apache-2.0), pinned by commit.
  Only its `@group` blocks and the types that name them, with each synonym's minimum prefix length.
