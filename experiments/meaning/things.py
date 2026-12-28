"""Dishes, products and errands: which preset sells them? With no training on dishes at all.

    python3 things.py CACHE MODEL...

`catalog word` is og's own table, whole phrase or cut. `titles` is the nearest preset title by meaning.
"""
import json
import sys
from collections import defaultdict
from pathlib import Path

import numpy as np

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / "fasttext"))
from embed import Vectors
from shared import Trigrams, fold, read

CATALOG = json.loads((HERE.parent.parent / "catalog/categories.json").read_text(encoding="utf-8"))
PRESETS = [p[0] for p in CATALOG["presets"]]


def titles():
    """Every preset title and listed name, in every language the catalog has."""
    out = defaultdict(set)
    for i, one in enumerate(CATALOG["titles"]):
        for title in one.values():
            out[title].add(i)
    for table in ("names", "regional"):
        for word, at in CATALOG[table].items():
            out[word].update(at)
    return {t: sorted(at) for t, at in out.items() if len(at) <= 3}


def base(preset):
    """amenity/restaurant/thai is a restaurant; shop/pastry a shop of its own."""
    return "/".join(preset.split("/")[:2])


def table(answers, rows):
    good = [i for i, r in enumerate(rows) if r["sold_at"] != "none"]
    print(f"{len(good)} things; of {len(rows) - len(good)} traps the share scoring above the median right answer")
    for name, got in answers.items():
        first = third = kind = 0
        right_scores = []
        for i in good:
            wanted = rows[i]["sold_at"].split("|")
            said = [p for p, _ in got[i][:3]]
            first += said[:1] != [] and said[0] in wanted
            third += any(s in wanted for s in said)
            kind += said[:1] != [] and base(said[0]) in {base(w) for w in wanted}
            if said[:1] and said[0] in wanted:
                right_scores.append(got[i][0][1])
        middle = np.median(right_scores) if right_scores else 9
        traps = sum(bool(got[i]) and got[i][0][1] >= middle for i, r in enumerate(rows) if r["sold_at"] == "none")
        n = len(good)
        print(f"{name:34} preset right at 1 {first / n:6.1%}  within 3 {third / n:6.1%}  kind right at 1 {kind / n:6.1%}  traps {traps / (len(rows) - n):6.1%}")


def main():
    cache, *models = sys.argv[1:]
    rows, known = read("test_things.tsv"), titles()
    queries, texts = [r["query"] for r in rows], sorted(known)
    whole = defaultdict(set)
    for t in texts:
        whole[fold(t)].update(known[t])
    starts = defaultdict(set)
    for t in whole:
        for end in range(3, len(t)):
            starts[t[:end]].update(whole[t])
    answers = {
        "og catalog, whole word": [[(PRESETS[i], 1.0) for i in sorted(whole.get(fold(q), ()))] for q in queries],
        "og catalog, also beginnings": [[(PRESETS[i], 1.0) for i in sorted(whole.get(fold(q)) or starts.get(fold(q), ()))] for q in queries],
    }
    grams = Trigrams([(t, i) for t in texts for i in known[t]])
    answers["titles by trigrams"] = [[(PRESETS[i], s) for i, s in grams.rank(q)[:3]] for q in queries]
    for name in models:
        vectors = Vectors(cache, name)
        vectors.add(texts + queries)
        near = vectors.of(queries) @ vectors.of(texts).T
        out = []
        for row in near:
            best = {}
            for j in np.argpartition(-row, 60)[:60]:
                for i in known[texts[j]]:
                    best[i] = max(best.get(i, -1), float(row[j]))
            out.append(sorted(((PRESETS[i], s) for i, s in best.items()), key=lambda x: -x[1])[:5])
        answers[f"titles by meaning, {name}"] = out
    table(answers, rows)
    for want in ("thai food", "banh mi", "birthday cake", "keys cut", "none"):
        shown = [i for i, r in enumerate(rows) if r["thing"] == want][:4]
        for i in shown:
            print(f"  {rows[i]['country']} {queries[i]:24} wants {rows[i]['sold_at'][:44]:44} " + " | ".join(f"{n.split(', ')[-1]}: {a[i][0][0] if a[i] else '-'}" for n, a in answers.items() if "meaning" in n))


if __name__ == "__main__":
    main()
