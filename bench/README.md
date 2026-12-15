# bench

The [Utrecht speed benchmark](speed/) measures forward, reverse and autocomplete throughput on 97,734 address nodes.
The [rideshare benchmark](rideshare/) tests a US and Canada workload at 2,670 and 5,340 requests per second.

## Netherlands benchmark

The country-scale comparison below runs open-geocode, Photon and Pelias one at a time on the same machine.
All three use the Netherlands OpenStreetMap extract from 2026-11-01.

## Run

```sh
cargo build --release
./target/release/bench smoke --engine all                # ~7 min: checks the setup
./target/release/bench all --engine all --profile quick  # ~1.5 h: 1 repeat
./target/release/bench all --engine all                  # 3 repeats
```

It needs Docker, passwordless `sudo` and `oha` at `~/og-bench/bin/oha`.

Build the engines first:

- og: `og build --region netherlands`
- Photon: `engines/photon/import.sh`
- Pelias: `engines/pelias/import.sh`

Results go to `results/<run>/`, with every raw measurement.

## Rules

- Each engine runs alone on cores 16–31. Its cgroup caps its memory, page
  cache included. The load generator runs on cores 8–15.
- Each engine is sized as its own documentation says
  (`engines/<name>/size.sh`).
- Queries are 10,000 forward and 10,000 reverse, drawn with a fixed seed from
  the extract (`data/queries/`).
- **Latency:** one request at a time.
- **Max throughput:** the highest rate with p99 under 100 ms and at least
  99.9% of requests answered, on 16 vCPU / 64 GiB.
- **Smallest machine:** the fewest CPUs, then the least memory, that hold
  100 req/s under the same rule. Every step starts cold.
- **Accuracy:** the share of first answers within 100 m of the true address.

## Reverse correctness

Run `bench levels` against the API of a running engine. The output includes the
query outcomes, fixture hashes and a table of precision, recall, coverage and
held-out precision and coverage at the 95% target.

```sh
uv run --no-project --with shapely==2.2.0 --with pyproj==3.8.0 \
  bench/truth/prepare_nl.py official /path/to/pinned-sources bench/data/truth
cargo run --locked --release --example atom-truth -- \
  --index /path/to/admin-areas-2026-10-26.index \
  --fixture bench/data/truth/nl-official.json > /tmp/nl-atom-samples.json
uv run --no-project --with shapely==2.2.0 --with pyproj==3.8.0 \
  bench/truth/prepare_nl.py osm bench/data/truth/nl-official.json bench/data/truth \
  --osm-samples /tmp/nl-atom-samples.json --osm-release "$ATOM_RELEASE"
cargo run --locked --manifest-path bench/Cargo.toml -- levels --engine og --port 7100
```

The snapshot [manifest](truth/nl-sources.json) records request URLs, row counts,
retrieval date and SHA-256s for the 84 GeoJSON files. Place the manifest at
`manifest.json` under the source directory with the matching files. The script
checks hashes and counts since data behind the live URLs can change.

| Data | Snapshot retrieved | Licence | Rows across the seven windows |
| --- | --- | --- | ---: |
| [Kadaster BAG](https://api.pdok.nl/kadaster/bag/ogc/v2) addresses, buildings and addressable units | 2026-12-06 | Public Domain Mark 1.0 | 220,813 |
| [Kadaster BGT](https://api.pdok.nl/kadaster/bgt/ogc/v1/) roads and vegetated ground | 2026-12-06 | CC0 1.0 | 101,706 |
| [CBS Wijken en Buurten 2026 version 0](https://api.pdok.nl/cbs/wijken-en-buurten-2026/ogc/v1/) municipalities, districts and neighbourhoods | 2026-12-06 | CC BY 4.0 | 134 |
| [Kadaster Bestuurlijke Gebieden](https://api.pdok.nl/kadaster/bestuurlijkegebieden/ogc/v1/) country and provinces | 2026-12-06 | CC BY 4.0 | 14 |
| [Rijkswaterstaat Nationaal Wegenbestand](https://api.pdok.nl/rws/nationaal-wegenbestand-wegen/ogc/v1/) named road segments | 2026-12-06 | CC0 1.0 | 6,518 |
| [CBS Postcode6 2024](https://www.nationaalgeoregister.nl/geonetwork/srv/api/records/e9841ae6-8f1d-460f-9506-a6b5ed2dc15f) postcode polygons | 2026-12-06 | CC BY 3.0 NL | 3,175 |

The fixture uses Amsterdam, Rotterdam, Utrecht, Maastricht, Enschede, Drenthe
and the Veluwe. It samples inside occupied buildings, on roads and pavements,
on open land, in the countryside and within 200 m of an administrative border.
For road and land points it scores a house where the road register identifies a
facing block side with confirmed address numbers. Official municipality maps to
locality, CBS district to sublocality, and CBS neighbourhood to neighbourhood.
Postcode has its own row and uses the official polygon. A point without enough
source evidence for a level is omitted from that level's denominator.

Set `ATOM_RELEASE` to the release tag pinned by the Pack builder and keep its data parts beside the index.
The OSM fixture records the atom asset's areas and tiers at the same points as the official fixture.
It matches OSM IDs when the engine reports them.
The official fixture scores those coordinates using independently published outlines.
The two grades measure how answers match their source and how they compare with independent data.

### Netherlands baseline

The baseline ran on `origin/main` at `67109f8` against the Pack built from
`nl-kingdom.osm.pbf` (SHA-256
`7d224bda93c58c4f55c347e1e7851df60d9eea2580ef3d08bfcd6ea634f4d403`).
The official fixture scored 1,144 points with zero failed requests.

| Level | Official right / given |
| --- | ---: |
| Country | 1,144 / 1,144 |
| Region | 0 / 1,144 |
| Locality | 1,140 / 1,144 |
| Neighbourhood | 28 / 1,140 |
| Postcode | 763 / 1,143 |

The baseline returned Nederland at region for all 1,144 points.
The official fixture expects the province.
