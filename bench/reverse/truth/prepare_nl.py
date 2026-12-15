#!/usr/bin/env python3
import argparse
from collections import defaultdict
from hashlib import sha256
import json
from math import isclose
from pathlib import Path
from random import Random

from pyproj import Transformer
from shapely import box, make_valid, transform, unary_union
from shapely.geometry import LineString, Point, shape
from shapely.strtree import STRtree


TO_RD = Transformer.from_crs(4326, 28992, always_xy=True)
FROM_RD = Transformer.from_crs(28992, 4326, always_xy=True)
AREA_FIELDS = {
    "country": ("kad-land", "identificatie", "naam"),
    "region": ("kad-provincie", "identificatie", "naam"),
    "locality": ("cbs-gemeenten", "gm_code", "gm_naam"),
    "sublocality": ("cbs-wijken", "wk_code", "wk_naam"),
    "neighbourhood": ("cbs-buurten", "bu_code", "bu_naam"),
    "postcode": ("cbs-postcode6", "postcode6", "postcode6"),
}
OSM_LEVELS = ("country", "region", "subregion", "district", "subdistrict", "locality", "sublocality", "neighbourhood")
UNSCORED_ATOM_LEVELS = {"place", "subneighbourhood"}
PUBLISHERS = {
    "bag": ("Kadaster", "Basisregistratie Adressen en Gebouwen"),
    "bgt": ("Kadaster", "Basisregistratie Grootschalige Topografie"),
    "cbs": ("Centraal Bureau voor de Statistiek", "Wijken en Buurten 2026 versie 0"),
    "cbs-postcode6": ("Centraal Bureau voor de Statistiek", "Postcode6 2024"),
    "kad": ("Kadaster", "Bestuurlijke Gebieden"),
    "nwb": ("Rijkswaterstaat", "Nationaal Wegenbestand"),
}


def encoded(path):
    return sha256(path.read_bytes()).hexdigest()


def read_sources(root):
    manifest = json.loads((root / "manifest.json").read_text())
    rows = {}
    sources = {}
    for file in manifest["files"]:
        path = root / file["file"]
        if encoded(path) != file["sha256"]:
            raise ValueError(f"checksum mismatch: {path}")
        features = json.loads(path.read_text())["features"]
        if len(features) != file["features"]:
            raise ValueError(f"row count mismatch: {path}")
        rows[file["file"]] = features
        stem = path.stem
        prefix = stem if stem == "cbs-postcode6" else stem.split("-")[0]
        publisher, name = PUBLISHERS[prefix]
        info = sources.setdefault(prefix, {
            "name": name, "publisher": publisher, "attribution": publisher,
            "licence": file["licence"], "url": file["source"],
            "release": manifest["date"], "files": {},
        })
        info["files"][file["file"]] = file["sha256"]
    return manifest, rows, list(sources.values())


def items(features, region):
    for feature in features:
        if feature["geometry"] is None:
            continue
        geometry = shape(feature["geometry"])
        if not geometry.is_valid:
            geometry = make_valid(geometry)
        geometry = geometry.intersection(region)
        if not geometry.is_empty:
            yield transform(geometry, TO_RD.transform, interleaved=False), feature["properties"]


class Layer:
    def __init__(self, rows):
        self.rows = list(rows)
        self.tree = STRtree([geometry for geometry, _ in self.rows])

    def containing(self, point):
        return [self.rows[i][1] for i in self.tree.query(point, predicate="covered_by")]

    def near(self, point, distance):
        return [self.rows[i] for i in self.tree.query(point, predicate="dwithin", distance=distance)]


def named(id_, *names):
    return {"id": str(id_), "names": sorted(set(names))}


def address(row):
    number = "".join(str(row[field]) for field in ("huisnummer", "huisletter", "toevoeging")
                     if row.get(field) is not None)
    return (row["openbare_ruimte_naam"], number)


def live(row):
    return row.get("status", "").startswith("Pand in gebruik")


def numbered_ranges(road, side):
    start, end = road[f"l_hnr_{side}"], road[f"e_hnr_{side}"]
    return (min(start, end), max(start, end)) if start and end else None


def sided_segment(line, point):
    coordinates = list(line.coords)
    segments = [LineString((a, b)) for a, b in zip(coordinates, coordinates[1:]) if a != b]
    segment = min(segments, key=point.distance)
    a, b = segment.coords
    cross = (b[0] - a[0]) * (point.y - a[1]) - (b[1] - a[1]) * (point.x - a[0])
    if cross != 0:
        return "lnks" if cross > 0 else "rhts"


def facing(point, roads, addresses, distance):
    candidates = sorted(
        ((point.distance(line), road["wvk_id"], line, road)
         for line, road in roads.near(point, distance)),
        key=lambda row: row[:2],
    )
    if not candidates:
        return None, []
    closest, _, line, road = candidates[0]
    street = road["stt_naam"]
    if not street or any(other["stt_naam"] != street and gap < closest + 2
                         for gap, _, _, other in candidates[1:]):
        return None, []
    side = sided_segment(line, point)
    if side is None:
        return street, []
    bounds = numbered_ranges(road, side)
    if bounds is None:
        return street, []
    start, end = bounds
    parity = road[f"hnrstr{side}"]
    houses = []
    for location, row in addresses.get(road["bag_orl"], []):
        number = int(row["huisnummer"])
        if (start <= number <= end and (parity not in ("E", "O") or number % 2 == (parity == "O"))
                and line.distance(location) <= 60 and sided_segment(line, location) == side):
            houses.append(address(row))
    return street, houses


def area_truth(point, areas):
    truth = {}
    for level, layer in areas.items():
        _, id_field, name_field = AREA_FIELDS[level]
        members = {
            row[id_field]: named(row[id_field], row[name_field])
            for row in layer.containing(point) if row.get(name_field)
        }
        if members:
            truth[level] = [members[key] for key in sorted(members)]
    return truth


def candidates(rows, extent, scope):
    region = box(*extent).buffer(0.006)
    limits = transform(box(*extent), TO_RD.transform, interleaved=False)

    def read(name):
        return items(rows[f"{scope}/{name}.geojson"], region)

    areas = {level: Layer(read(filename)) for level, (filename, _, _) in AREA_FIELDS.items()}
    vbos = {row["identificatie"]: row for _, row in read("bag-vbo")
            if row["status"] == "Verblijfsobject in gebruik" and row["openbare_ruimte_naam"]}
    bag_addresses = defaultdict(list)
    building_addresses = defaultdict(set)
    for point, row in read("bag-adres"):
        owner = row["adresseerbaar_object_identificatie"]
        if owner in vbos and row["status"] == "Naamgeving uitgegeven":
            bag_addresses[row["openbare_ruimte_identificatie"]].append((point, row))
            building_addresses[owner].add(address(row))
    vbo_ids = {
        feature["id"]: feature["properties"]["identificatie"]
        for feature in rows[f"{scope}/bag-vbo.geojson"]
    }
    buildings = Layer((geometry, row) for geometry, row in read("bag-pand") if live(row))
    roads = Layer(
        (line, row)
        for geometry, row in read("nwb-wegvakken")
        for line in (geometry.geoms if hasattr(geometry, "geoms") else [geometry])
        if line.geom_type == "LineString" and line.length > 0
    )
    pavements = Layer((geometry, row) for geometry, row in read("bgt-wegdeel")
                      if row["status"] == "bestaand" and row["relatieve_hoogteligging"] == 0)
    terrain = Layer((geometry, row) for geometry, row in read("bgt-terrein")
                    if row["status"] == "bestaand" and row["relatieve_hoogteligging"] == 0)
    borders = unary_union(
        [geometry.boundary for level in ("country", "region", "locality", "sublocality", "neighbourhood")
         for geometry, row in areas[level].rows if row.get("water") != "JA"]
    )
    return limits, areas, buildings, roads, pavements, terrain, borders, bag_addresses, building_addresses, vbo_ids


def points_in_scope(rows, extent, scope, count, seed):
    limits, areas, buildings, roads, pavements, terrain, borders, addresses, building_addresses, vbo_ids = candidates(
        rows, extent, scope
    )
    random = Random(f"{seed}:{scope}")
    minx, miny, maxx, maxy = limits.bounds
    groups = defaultdict(list)
    quotas = {"in_building": count, "road": count, "open_land": count,
              "countryside": count if scope == "drenthe-countryside" else 0, "border": count}
    for _ in range(count * 300):
        if all(len(groups[group]) >= total for group, total in quotas.items()):
            break
        p = Point(random.uniform(minx, maxx), random.uniform(miny, maxy))
        if not limits.covers(p):
            continue
        truth = area_truth(p, areas)
        if "country" not in truth:
            continue
        inside = buildings.containing(p)
        house, street = [], None
        if inside:
            group = "in_building"
            house = [
                item for building in inside for href in building["verblijfsobject.href"] or []
                for item in building_addresses.get(vbo_ids.get(href.rsplit("/", 1)[-1]), ())
            ]
            if not house:
                continue
        elif pavements.containing(p):
            group = "road"
            street, house = facing(p, roads, addresses, 12)
            if not street:
                continue
        elif terrain.containing(p):
            group = "countryside" if scope == "drenthe-countryside" and not buildings.near(p, 80) else "open_land"
            street, house = facing(p, roads, addresses, 35)
        else:
            continue
        if not borders.is_empty and p.distance(borders) <= 200 and len(groups["border"]) < quotas["border"]:
            group = "border"
        if len(groups[group]) >= quotas[group]:
            continue
        if house:
            truth["house"] = [{"street": name, "number": number} for name, number in sorted(set(house))]
        names = sorted({name for name, _ in house} | ({street} if street else set()))
        if names:
            truth["street"] = [named(name, name) for name in names]
        lon, lat = FROM_RD.transform(p.x, p.y)
        groups[group].append({
            "id": f"{scope}/{group}/{len(groups[group]):03}",
            "lon": lon, "lat": lat, "group": group, "truth": truth,
        })
    return [point for group in quotas for point in groups[group]]


def write(path, meta, points):
    path.write_text(json.dumps({"meta": meta, "points": points}, ensure_ascii=False, indent=2) + "\n")


def osm_fixture(samples, points):
    by_id = {}
    for sample in samples:
        point_id = sample["id"]
        if point_id in by_id:
            raise ValueError(f"duplicate atom sample {point_id}")
        by_id[point_id] = sample
    expected = {point["id"] for point in points}
    if len(expected) != len(points):
        raise ValueError("official fixture has duplicate point IDs")
    missing = sorted(expected - by_id.keys())
    extra = sorted(by_id.keys() - expected)
    if missing or extra:
        raise ValueError(f"atom samples differ from official points, missing {missing}, extra {extra}")

    matched = []
    for original in points:
        point_id = original["id"]
        sample = by_id[point_id]
        if any(not isclose(original[axis], sample[axis], rel_tol=0, abs_tol=1e-12)
               for axis in ("lon", "lat")):
            raise ValueError(f"coordinates differ for atom sample {point_id}")
        truth = {level: [] for level in OSM_LEVELS}
        for level, areas in sample["truth"].items():
            if level in UNSCORED_ATOM_LEVELS:
                continue
            if level not in truth:
                raise ValueError(f"unknown atom level {level} for point {point_id}")
            members = {}
            for area in areas:
                id_, name, aliases = area["id"], area["name"], area["aliases"]
                if not isinstance(aliases, list) or not all(isinstance(alias, str) for alias in aliases):
                    raise ValueError(f"invalid atom aliases for {id_} at point {point_id}")
                if not name.strip():
                    raise ValueError(f"empty atom name for {id_} at point {point_id}")
                value = named(id_, name, *filter(str.strip, aliases))
                if members.setdefault(id_, value) != value:
                    raise ValueError(f"conflicting names for {id_} at point {point_id} level {level}")
            truth[level] = [members[key] for key in sorted(members)]
        matched.append(dict(original, truth=truth))
    return matched


def official_fixture(args):
    manifest, rows, sources = read_sources(args.sources)
    args.output.mkdir(parents=True, exist_ok=True)
    points = [
        point for scope, extent in sorted(manifest["bbox"].items())
        for point in points_in_scope(rows, extent, scope, args.samples, args.seed)
    ]
    levels = {level: dataset for level, (dataset, _, _) in AREA_FIELDS.items()}
    levels.update(house="BAG building and address links, NWB block side", street="NWB and BAG street names")
    meta = {
        "name": "nl-official", "version": 1, "country": "NL", "outlines": "official",
        "levels": levels, "sources": sources,
        "rebuild": f"python3 bench/reverse/truth/prepare_nl.py official <sources> <output> --samples {args.samples} --seed {args.seed}",
    }
    write(args.output / "nl-official.json", meta, points)


def write_osm_fixture(args):
    official_bytes = args.official_fixture.read_bytes()
    sample_bytes = args.osm_samples.read_bytes()
    official = json.loads(official_bytes)
    points = osm_fixture(json.loads(sample_bytes), official["points"])
    files = {
        f"official/{args.official_fixture.name}": sha256(official_bytes).hexdigest(),
        f"atoms/{args.osm_samples.name}": sha256(sample_bytes).hexdigest(),
    }
    source = {
        "name": "OpenStreetMap admin areas atom asset", "publisher": "OpenStreetMap contributors",
        "licence": "ODbL 1.0", "attribution": "© OpenStreetMap contributors",
        "url": "https://www.openstreetmap.org/copyright", "release": args.osm_release,
        "files": files,
    }
    meta = dict(official["meta"], name="nl-osm", outlines="osm", sources=[source],
                levels=dict.fromkeys(OSM_LEVELS, "OSM admin areas atom asset"),
                rebuild="python3 bench/reverse/truth/prepare_nl.py osm <nl-official.json> <output> "
                        "--osm-samples <atom-samples.json> --osm-release <asset-release>")
    args.output.mkdir(parents=True, exist_ok=True)
    write(args.output / "nl-osm.json", meta, points)


def main():
    parser = argparse.ArgumentParser()
    commands = parser.add_subparsers(dest="command", required=True)

    official = commands.add_parser("official")
    official.add_argument("sources", type=Path)
    official.add_argument("output", type=Path)
    official.add_argument("--samples", type=int, default=40)
    official.add_argument("--seed", type=int, default=23)

    osm = commands.add_parser("osm")
    osm.add_argument("official_fixture", type=Path)
    osm.add_argument("output", type=Path)
    osm.add_argument("--osm-samples", type=Path, required=True, help="Points exported by atom-truth")
    osm.add_argument("--osm-release", required=True, help="Pinned admin areas asset release")

    args = parser.parse_args()
    if args.command == "official":
        official_fixture(args)
    else:
        write_osm_fixture(args)


if __name__ == "__main__":
    main()
