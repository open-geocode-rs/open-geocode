import json
import random
import re
import sys
from pathlib import Path
from urllib.parse import quote

HERE = Path(__file__).resolve().parent
FIELDS = ("addr:street", "addr:housenumber", "addr:city", "addr:postcode")
ESCAPE = re.compile(r"%([0-9a-fA-F]*)%")


def decode(value):
    return ESCAPE.sub(lambda m: chr(int(m[1], 16)) if m[1] else "%", value)


def addresses(lines):
    for line in lines:
        head, rest = line.split(" T", 1)
        tags, x, y = rest.split()
        values = dict(t.split("=", 1) for t in tags.split(","))
        if all(values.get(key) for key in FIELDS):
            yield head.split(" ", 1)[0], [values[k] for k in FIELDS], x, y


def prepare(lines):
    sample = []
    with open("addresses.opl", "x") as opl, open("dump.json", "x") as dump:
        def emit(kind, **content):
            print(json.dumps({"type": kind, "content": content}, ensure_ascii=False,
                             separators=(",", ":")), file=dump)

        emit("NominatimDumpFile", version="0.1.0", generator="pilot", features={})
        count = 0
        for node, fields, x, y in addresses(lines):
            if count % 1_200_871 == 0:
                rng = random.Random(42 + count // 1_200_871)
            count += 1
            tags = ",".join(f"{k}={v}" for k, v in zip(FIELDS, fields))
            print(f"{node} v1 dV c0 t i0 u T{tags} {x} {y}", file=opl)
            street, num, city, postcode = map(decode, fields)
            lon, lat = float(x[1:]), float(y[1:])
            if rng.random() < 0.006:
                sample.append((street, num, city, lon, lat))
            i = int(node[1:])
            emit("Place", place_id=i, object_id=i, object_type="N", osm_key="place",
                 osm_value="house", rank_address=30, address_type="house", housenumber=num,
                 address={"street": street, "city": city}, postcode=postcode,
                 country_code="nl", centroid=[lon, lat])
    if count != 9_606_962 or len(sample) < 8192:
        raise ValueError(f"Unexpected input: {count} complete address nodes")
    random.Random(42).shuffle(sample)
    Path("query.json").write_text(json.dumps(sample[:8192], ensure_ascii=False))


def urls(cases):
    if len(cases) != 8192:
        raise ValueError("Expected 8192 cases")
    for engine, spec in json.loads((HERE / "endpoints.json").read_text()).items():
        for op in ("forward", "reverse", "complete"):
            with open(f"{engine}-{op}.urls", "w") as out:
                for street, number, city, lon, lat in cases:
                    text = f"{street} {number}, {city}"
                    if op == "complete":
                        text = f"{number} {street[:max(1, len(street) * 2 // 3)]}"
                    path = spec[op].format(q=quote(text, safe=""), lon=lon, lat=lat)
                    print(f"http://127.0.0.1:{spec['port']}{path}", file=out)


if __name__ == "__main__":
    if sys.argv[1:] != ["urls"]:
        prepare(sys.stdin)
    urls(json.loads(Path("query.json").read_text()))
