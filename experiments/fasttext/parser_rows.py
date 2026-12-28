"""Hand the labelled queries to the parser experiment, and score what it read.

    python3 parser_rows.py rows  > rows.tsv     # country, labels, repeat, query, from the training files
    python3 parser_rows.py ask   > ask.tsv      # labels and query, from the frozen test set
    python3 parser_rows.py score LU,BE,DE,FR NAME=out.txt ...    # first the countries of the Pack, then all others

`repeat` follows og's own typed queries: a whole query trains about five times, a cut one about twice.
"""
import sys
from collections import Counter, defaultdict

from shared import read, training


def labelled(rows):
    return [r for r in rows if set(r["labels"]) <= set("HUSLRPCO") and len(r["labels"]) == len(r["query"].split(" "))]


def score(own, files):
    of = defaultdict(list)
    for row in labelled(read("test.tsv")):
        of[row["query"]].append(row)
    result = {}
    for name, path in files:
        for line in open(path, encoding="utf-8"):
            if line.startswith("#"):
                print(name, line.strip()[:1500])
                continue
            query, gold, got = line.rstrip("\n").split("\t")
            result.setdefault(query, {})[name] = (gold.split(), got.split())
    names = [name for name, _ in files]
    lands = {row["country"] for rows in of.values() for row in rows}
    groups = [(", ".join(sorted(own)), own), ("all other territories", lands - own)]
    for title, countries in groups:
        lines = [q for q in result if any(row["country"] in countries for row in of[q]) and result[q][names[0]][0] != ["-"]]
        print(f"\n{title}: {len(lines)} test lines")
        for name in names:
            words = right = whole = 0
            by = Counter()
            for q in lines:
                gold, got = result[q][name]
                hits = [a == b for a, b in zip(gold, got)] if len(gold) == len(got) else [False] * len(gold)
                words += len(gold)
                right += sum(hits)
                whole += all(hits)
                for label, hit in zip(gold, hits):
                    by[label] += 1
                    by[label, "right"] += hit
            parts = ", ".join(f"{label} {by[label, 'right']}/{by[label]}" for label in ("other", "locality", "street", "house_number", "region", "postcode", "country", "unit") if by[label])
            print(f"  {name:12} words {right}/{words} {right / words:.1%}  whole queries {whole}/{len(lines)} {whole / len(lines):.1%} | {parts}")
        if len(names) > 1 and len(lines) < 200:
            first, last = names[0], names[1]
            for q in lines:
                (gold, a), (_, b) = result[q][first], result[q][last]
                if a != b:
                    print(f"    {'better' if (b == gold) > (a == gold) else 'worse' if (a == gold) > (b == gold) else 'changed':8} {q!r}: {' '.join(a)} -> {' '.join(b)}; right is {' '.join(gold)}")


if sys.argv[1] == "rows":
    for r in labelled(training()):
        print(r["country"], r["labels"], 5 if r["meant"] == "=" else 2, r["query"], sep="\t")
elif sys.argv[1] == "ask":
    for r in {r["query"]: r for r in labelled(read("test.tsv"))}.values():
        print(r["labels"], r["query"], sep="\t")
else:
    score(set(sys.argv[2].split(",")), [a.split("=", 1) for a in sys.argv[3:]])
