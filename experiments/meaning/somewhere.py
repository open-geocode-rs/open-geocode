"""Names of towns and regions in every language Natural Earth has them in, as texts that ask for no kind of place.

    python3 somewhere.py ne_10m_populated_places.zip ne_10m_admin_1_states_provinces.zip OUT.json

Natural Earth is in the public domain. Half of the towns also come with their region or country behind them, as people type.
The places shown first on a map of the world stand first, by Natural Earth's own rank.
"""
import json
import struct
import sys
import zipfile


def table(path):
    """The rows of the one .dbf in a zip."""
    with zipfile.ZipFile(path) as z:
        raw = z.read(next(n for n in z.namelist() if n.endswith(".dbf")))
    count, start, width = struct.unpack("<IHH", raw[4:12])
    fields, at, off = [], 32, 1
    while raw[at] != 0x0D:
        name = raw[at : at + 11].split(b"\0")[0].decode("ascii").lower()
        fields.append((name, off, raw[at + 16]))
        off += raw[at + 16]
        at += 32
    for i in range(count):
        row = raw[start + i * width : start + (i + 1) * width]
        yield {n: row[o : o + w].decode("utf-8", "replace").strip(" \0") for n, o, w in fields}


def main():
    towns, regions, out = sys.argv[1:]
    names = {}
    for i, r in enumerate(table(towns)):
        own = {r["name"], r["nameascii"], *(v for k, v in r.items() if k.startswith("name_"))}
        rank = float(r["scalerank"] or 10)
        for n in sorted(own):
            names[n] = min(rank, names.get(n, rank))
        behind = r["adm1name"] if i % 4 < 2 else r["adm0name"]
        if i % 2 and behind:
            names.setdefault(f"{r['name']} {behind}", rank)
    for r in table(regions):
        for k, v in r.items():
            if k == "name" or k.startswith("name_") and k != "name_len":
                rank = float(r["scalerank"] or 10)
                names[v] = min(rank, names.get(v, rank))
    kept = [n for n in sorted(names, key=names.get) if len(n) > 1 and "\ufffd" not in n and not n.isdigit()]
    json.dump(kept, open(out, "w", encoding="utf-8"), ensure_ascii=False)
    print(len(kept), kept[:: max(1, len(kept) // 25)])


if __name__ == "__main__":
    main()
