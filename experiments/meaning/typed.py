"""Type real searches and real names letter by letter, and see when the answer is there.

    python3 typed.py dc|lu PLACES.jsonl NAME=PORT... [--final] [--show] [--near] [--nowhere]

Searches: the test part of POISS that asks for a kind of place, without its "near me" and none that names a place, in the languages of the map.
An answer is right when the first place is of a kind at least a tenth of the answers POISS holds for that search are.
`row` is right when one of the first three searches og offers, asked for in turn, finds a first place that is right.
Searches that name a place on no such map, listed in elsewhere.txt, are scored apart: a map that lacks the place should show nothing.
Names: places, streets and towns of the map itself, drawn at random. An answer is right when one of the first five has the name.
--near types " near me" behind each search and name, letter by letter: the answer should stay. --nowhere gives no location until a row
is chosen.
Settings are chosen on half 0 of the searches; --final scores half 1 as well.
"""
import os
import json
import random
import re
import sys
import time
import unicodedata
import urllib.error
import urllib.parse
import urllib.request
import zlib
from collections import defaultdict
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from teach import OG, PRESETS, searches

REAL = Path(os.environ["OG_EXPERIMENT_DATA"], "poiss/real-test.json")
NAMES = Path(os.environ["OG_EXPERIMENT_DATA"], "ne/names.json")
MAPS = {"dc": ("-77.0365,38.8977", ("en",)), "lu": ("6.1297,49.616", ("fr", "de"))}
NEAR = re.compile(r"\b(near me|near by|nearby|close by|close to me|near here|around me|around here|closest|nearest|in my area|local|"
                  r"près de moi|proche de moi|à proximité|autour de moi|près d'ici|in der nähe|in meiner nähe|in der umgebung|hier)\b", re.I)
LINKED = re.compile(r"\b(in|near|at|on|by|around|close to|next to|outside|downtown|à|près|proche|dans|sur|im|bei|am|nahe|city|centre|north\w*|south\w*|east\w*|west\w*)\b", re.I)
CUTS = ("whole", "-1", "-2", "-3", "3/4", "1/2")
BEHIND = ("whole", "+_n", "+_ne", "+_near", "+_near_m", "+_near_me")
CATALOG = json.loads((OG / "catalog/categories.json").read_text(encoding="utf-8"))["presets"]
TOWNS = {name.casefold() for name in json.load(open(NAMES, encoding="utf-8")) if len(name) > 3}
ELSEWHERE = {line.strip() for line in open(Path(__file__).with_name("elsewhere.txt"), encoding="utf-8") if line[0] != "#"}
TAGS = [(p[1].replace(" ", ":", 1), {t for t in p[3] if t.startswith("cuisine=")}) for p in CATALOG]


def cut(text, how):
    if how[0] == "+":
        return text + how[1:].replace("_", " ")
    if how == "whole":
        return text
    n = len(text) + int(how) if how[0] == "-" else round(len(text) * (3 / 4 if how == "3/4" else 1 / 2))
    return text[: max(n, 3)].rstrip()


def key(text):
    return " ".join("".join(c for c in unicodedata.normalize("NFKD", text.casefold()) if c.isalnum() or c == " ").split())


def elsewhere(text, language):
    """Does the search name a place? Then a map that does not hold the place rightly finds nothing."""
    words = text.split()
    spelt_as_a_name = language != "de" and any(w[0].isupper() for w in words)
    return bool(LINKED.search(text)) or spelt_as_a_name or any(c.isdigit() for c in text) or any(
        " ".join(words[i:j]).casefold() in TOWNS for i in range(len(words)) for j in range(i + 1, len(words) + 1) if j - i < len(words))


def real(languages, away=False):
    seen = {}
    for text, share, about in searches(REAL):
        plain = " ".join(NEAR.sub(" ", text).split())
        if about[0] in languages and about[2] in ("Recommend", "Things-to-do") and 4 <= len(plain) <= 32 and not elsewhere(plain, about[0]):
            seen.setdefault(key(plain), (plain, {k for k, v in share.items() if v >= 0.1}))
    return [r for r in seen.values() if (r[0] in ELSEWHERE) == away]


def names(path, centre, count=260):
    lon, lat = map(float, centre.split(","))
    found = {}
    for line in open(path, encoding="utf-8"):
        d = json.loads(line.lstrip("\x1e"))
        p, at = d["properties"], d["geometry"]["coordinates"]
        while isinstance(at[0], list):
            at = at[0]
        if "name" in p and abs(at[0] - lon) < 0.13 and abs(at[1] - lat) < 0.1 and 5 <= len(p["name"]) <= 32:
            sort = "street" if "highway" in p else "town" if "place" in p else "place"
            found.setdefault((sort, p["name"]), f"{at[0]:.5f},{at[1]:.5f}")
    out = []
    for sort, share in (("place", 0.7), ("street", 0.2), ("town", 0.1)):
        of = sorted(k for k in found if k[0] == sort)
        random.Random(5).shuffle(of)
        out += [name for _, name in of[: int(count * share)]]
    return out


def ask(port, at, text):
    url = f"http://127.0.0.1:{port}/autocomplete?" + urllib.parse.urlencode({"q": text, "limit": 5} | ({"focus": at} if at else {}))
    for wait in (0.1, 0.3, 1, 2, None):
        try:
            got = json.load(urllib.request.urlopen(url, timeout=20))
            return [f["properties"] | {"at": f["geometry"]["coordinates"]} for f in got["features"]], got.get("searches", [])
        except urllib.error.HTTPError as error:
            if error.code != 503 or wait is None:
                raise
            time.sleep(wait)


def of_kind(place, kind):
    category, cuisines = TAGS[kind]
    own = {f"cuisine={c}" for c in place.get("cuisine") or []}
    return place.get("category") == category and cuisines <= own


def main():
    where, path, *rest = sys.argv[1:]
    at, languages = MAPS[where]
    servers = [r.split("=") for r in rest if "=" in r]
    asked, called = real(languages), names(path, at)
    if "--nowhere" in rest:
        at = None
    cuts = BEHIND if "--near" in rest else CUTS
    halves = (0, 1) if "--final" in rest else (0,)
    asked = [r for r in asked if zlib.crc32(r[0].encode()) % 2 in halves]
    random.Random(3).shuffle(asked)
    asked = asked[:400]
    print(f"{where}: {len(asked)} real searches, {len(called)} names")
    lines = defaultdict(list)
    for server, port in servers:
        offered = {}
        with ThreadPoolExecutor(3) as pool:
            for how in cuts:
                got = list(pool.map(lambda r: ask(port, at, cut(r[0], how)), asked))
                n = len(asked)
                first = [bool(p) and any(of_kind(p[0], k) for k in s) for (p, _), (_, s) in zip(got, asked)]
                three = sum(any(of_kind(x, k) for x in p[:3] for k in s) for (p, _), (_, s) in zip(got, asked))
                new = sorted({r["text"] for _, rows in got for r in rows[:3]} - set(offered))
                offered.update(zip(new, pool.map(lambda text: ask(port, MAPS[where][0], text)[0], new)))
                row = [any(offered[r["text"]] and of_kind(offered[r["text"]][0], k) for r in rows[:3] for k in s) for (_, rows), (_, s) in zip(got, asked)]
                hit = list(pool.map(lambda name: ask(port, at, cut(name, how))[0], called))
                top = sum(any(key(p.get("name", "")) == key(name) for p in ps) for ps, name in zip(hit, called))
                one = sum(bool(ps) and key(ps[0].get("name", "")) == key(name) for ps, name in zip(hit, called))
                either = sum(a or b for a, b in zip(first, row))
                lines[how].append(f"{server:6} search: first {sum(first) / n:4.0%} in three {three / n:4.0%} nothing {sum(not p for p, _ in got) / n:4.0%}"
                                  f" row {sum(row) / n:4.0%} either {either / n:4.0%} | name: first {one / len(called):4.0%} in five {top / len(called):4.0%}")
                if "--show" in rest and server == servers[-1][0]:
                    for (text, s), (p, rows), good in zip(asked, got, first):
                        if not good:
                            print(f"  {how:5} {cut(text, how):30} ({text}) -> {(p[0].get('name'), p[0].get('category')) if p else '-'} {[r.get('text') for r in rows[:3]]} wanted {[PRESETS[k] for k in s][:3]}")
    for how in cuts:
        for line in lines[how]:
            print(f"{how:9}{line}")
    away = [text for text, _ in real(languages, True) if zlib.crc32(text.encode()) % 2 in halves]
    for server, port in servers:
        with ThreadPoolExecutor(3) as pool:
            shown = [(text, p[0].get("name")) for text, (p, _) in zip(away, pool.map(lambda text: ask(port, at, text), away)) if p]
        print(f"away     {server:6} {len(away)} searches that name a place elsewhere: nothing shown {1 - len(shown) / len(away):4.0%}")
        if "--show" in rest and server == servers[-1][0]:
            print("  away", shown)


if __name__ == "__main__":
    main()
