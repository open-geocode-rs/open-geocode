"""Ask real searches where they were asked, and see whether the place that answered them comes first.

    python3 placed.py dc|nl POISS-FOLDER NAME=PORT... [--most N] [--skip N] [--cut -2] [--lost FILE]

POISS says of each search where it was asked, whether it names a place (Search, Detail) or asks for a kind of place (Recommend,
Things-to-do), and which places of Overture answer it. og's maps hold OpenStreetMap, so a place is the same when it has the name and lies there.
geo/ holds those places and searches, as geo.py fetches them.
The rules were made while looking at the first 700 of each sort, so a score to quote skips those. Searches for a kind were mostly taught as well.
Named searches are the guard: whatever og does for kinds, a place somebody names must stay first.
The first server is the one the others are measured against, and `lost` counts the searches it answered and another no longer does.
"""
import json
import math
import random
import sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import pyarrow.parquet as pq

sys.path.insert(0, str(Path(__file__).resolve().parent))
from typed import ask, cut, key

APART_KM = 1
SAID = {"named": ("Search", "Detail"), "kind": ("Recommend", "Things-to-do")}


def asked(where, folder):
    """The searches made on a map, each with where it was asked, its intent and the names and points of the places that answer it."""
    places = pq.read_table(Path(folder) / "geo/places.parquet").to_pylist()
    of = {p["asked"]: (p["name"], p["lon"], p["lat"]) for p in places if p["box"] == where and p["name"]}
    rows = pq.read_table(Path(folder) / "geo/asked.parquet").to_pylist()
    return sorted({(r["query_text"].strip(), f"{r['lon']:.5f},{r['lat']:.5f}", r["intent_group"], tuple(of[a] for a in r["answers"] if a in of))
                   for r in rows if r["box"] == where})


def same(place, answers):
    """Whether og's place is one of the answers: the words of the shorter name all stand in the longer, and the two lie together."""
    a, at = key(place.get("name", "")).split(), place["at"]
    for name, lon, lat in answers:
        b = key(name).split()
        if not a or not b or math.hypot((lon - at[0]) * math.cos(math.radians(lat)), lat - at[1]) * 111.2 > APART_KM:
            continue
        short, long = sorted((a, b), key=len)
        if "".join(a) == "".join(b) or (set(short) <= set(long) and len("".join(short)) >= 4):
            return True
    return False


def main():
    where, folder, *rest = sys.argv[1:]
    said = dict(zip(rest, rest[1:]))
    servers = [r.split("=") for r in rest if "=" in r]
    rows = asked(where, folder)
    how, most = said.get("--cut", "whole"), int(said.get("--most", 700))
    skip = int(said.get("--skip", 0))
    lost = []
    for sort, intents in SAID.items():
        of = [r for r in rows if r[2] in intents and r[3]]
        random.Random(4).shuffle(of)
        of = of[skip:skip + most]
        found = {}
        with ThreadPoolExecutor(4) as pool:
            for server, port in servers:
                got = list(pool.map(lambda r: ask(port, r[1], cut(r[0], how))[0], of))
                found[server] = [next((i for i, p in enumerate(ps) if same(p, r[3])), 9) for ps, r in zip(got, of)], got
        base = found[servers[0][0]][0]
        for server, _ in servers:
            at, got = found[server]
            n = len(of)
            print(f"{where} {sort:6} {how:6} {server:9} {n} searches: first {sum(a == 0 for a in at) / n:5.1%}  in five {sum(a < 5 for a in at) / n:5.1%}  "
                  f"nothing {sum(not g for g in got) / n:5.1%}  won {sum(a == 0 < b for a, b in zip(at, base))} lost {sum(b == 0 < a for a, b in zip(at, base))}")
            if server != servers[0][0]:
                lost += [{"sort": sort, "server": server, "asked": r[0], "at": r[1], "answers": [n for n, *_ in r[3][:3]], "was": [p.get("name") for p in w[:3]], "is": [f"{p.get('name')} ({p.get('category') or p.get('layer')})" for p in g[:3]]}
                         for r, a, b, w, g in zip(of, at, base, found[servers[0][0]][1], got) if b == 0 < a]
    if "--lost" in said:
        Path(said["--lost"]).write_text("\n".join(json.dumps(r, ensure_ascii=False) for r in lost), encoding="utf-8")


if __name__ == "__main__":
    main()
