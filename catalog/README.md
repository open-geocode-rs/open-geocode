# Region catalog

`regions.json` lists the regions `og` can download and build.
`places.json` lists the map presets whose named objects are places and which of them need no name, and `categories.json` the words that name each of them.
All three are generated from pinned upstream snapshots and never edited by hand.

```sh
python -I catalog/catalog.py generate                                  # rebuild the generated files offline
python -I catalog/catalog.py check                                     # CI: fails if anything is stale or unresolved
python -I catalog/catalog.py update geofabrik|openaddresses|overture|id-tagging-schema|id-tagging-schema-words|organicmaps|cldr|wikidata|all  # refresh a pin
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
  Its `@group` blocks and the types that name them, with each synonym's minimum prefix length, and the words of each type.
  A further word of the iD schema counts only where it is given to one kind of place and holds a name of it, as `public toilet` does.
  `[sought.never]` in `curation.toml` lists the words of both that people type for something else.
- Organic Maps `data/strings/strings.txt` and `data/strings/types_strings.txt` (Apache-2.0), from the same commit.
  What the app writes for near me, opening hours, phone, address and website, in each language it is translated into.
- Unicode CLDR list patterns (Unicode-3.0), pinned by version.
  The word that joins two things in each language, which people type for the sign & in a name.
- `sought.tsv`: phrases people search maps with, for a kind of place or for something it sells, as `word`, `language`, `country`, `steps` and `searches`.
  A phrase is listed only when at least three searches of POISS, a dataset made from a map service's logs, hold it and at least a fifth of their answers are of the kinds it names.
  `searches` says how many hold it. `experiments/meaning/attested.py` on the branch `experiment/fasttext` makes the file.
  Every place of one step answers before the next: `cuisine=ramen > cuisine=japanese`.
  The kinds of a step answer equally well: `shop/bakery|shop/pastry`.
  A kind is a preset, or one tag that a place has whatever else it is.
  `country` is set only where a word means something else than wherever its language is spoken: `chips` in GB.
  List a kind only when it usually has the thing, as every place of it will answer.
  A chain is a name and not a kind, so it does not belong here.
- `asides.tsv`: phrases people type beside what they look for, as `phrase`, `language`, `says` and `searches`.
  `how` says how the place should be (cheap, open now), `here` that it is near the person, and `about` that something is asked about a place (reviews, opening hours).
  A phrase is listed only when at least three searches of POISS begin or end with it, and is `about` when two in five of those name one place.
  `experiments/meaning/asides.py` on the same branch makes the file.
