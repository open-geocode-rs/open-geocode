import collections
import hashlib
import json
import random
import sys
import xml.etree.ElementTree as ET
from pathlib import Path
from urllib.parse import quote

rows = []
with open("dump.json", "w") as dump:

    def emit(kind, **data):
        print(json.dumps({"type": kind, "content": data}), file=dump)

    emit("NominatimDumpFile", version="0.1.0", generator="pilot", features={})
    for _, node in ET.iterparse(sys.stdin):
        if node.tag != "node":
            continue
        t = {a.get("k"): a.get("v") for a in node}
        street, num, city, zip_ = [
            t["addr:" + k] for k in ("street", "housenumber", "city", "postcode")
        ]
        i, x, y = int(node.get("id")), float(node.get("lon")), float(node.get("lat"))
        emit(
            "Place",
            place_id=i,
            object_id=i,
            object_type="N",
            osm_key="place",
            osm_value="house",
            rank_address=30,
            address_type="house",
            housenumber=num,
            address={"street": street, "city": city},
            postcode=zip_,
            country_code="nl",
            centroid=[x, y],
        )
        rows.append((street, num, x, y))
        node.clear()
assert len(rows) == 97734


def cell(x, y):
    return int(x * 68000), int(y * 111000)


counts = collections.Counter(cell(x, y) for _, _, x, y in rows)


def isolated(row):
    x, y = cell(*row[2:])
    return sum(counts[x + i, y + j] for i in (-1, 0, 1) for j in (-1, 0, 1)) == 1


random.Random(42).shuffle(rows)
with open("queries.tsv", "w") as f:
    for row in [r for r in rows if isolated(r)][:4096]:
        print(*row, sep="\t", file=f)

assert (
    hashlib.sha256(Path("queries.tsv").read_bytes()).hexdigest()
    == "4dd8722877be3aab7dff99dfbd3d22cba54c9f718a94f5287eff986c3d63d0ab"
)
cases = [line.split("\t") for line in Path("queries.tsv").read_text().splitlines()]
for engine, endpoints in json.loads(Path("../endpoints.json").read_text()).items():
    base = f"http://127.0.0.1:{endpoints['port']}"
    for op in ("reverse", "forward", "complete"):
        with open(f"{engine}-{op}.urls", "w") as urls:
            for street, number, lon, lat in cases:
                text = street + " " + number
                if op == "complete":
                    text = number + " " + street[: max(1, len(street) * 2 // 3)]
                path = endpoints[op].format(q=quote(text, safe=""), lon=lon, lat=lat)
                print(base + path, file=urls)
