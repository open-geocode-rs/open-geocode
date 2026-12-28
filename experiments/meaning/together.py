"""Do letters and meaning together find what a phrase asks for, when nobody listed it?

    FASTTEXT=/bin/true python3 together.py CACHE MODEL... [--needs]

Every way looks for the nearest hand-written entry: by shared letter runs, by meaning, and by the plain sum of both.
The sum has no weight to tune. Models are used as they come, with no training of ours.
"""
import sys
import time
from collections import defaultdict
from pathlib import Path

import numpy as np

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / "fasttext"))
from embed import Vectors
from shared import Trigrams, fold
from things_trial import LISTED, TEST, entries, training

TRY = ["somewhere to study", "get my nails done", "leaky roof", "banh mi", "birthday ca", "vietnamese fo", "my tooth hurts",
       "place to charge my car", "where can i print something", "fix cracked screen", "donner mon sang", "wo kann ich schwimmen"]


def letters(grams, queries, count):
    out = np.zeros((len(queries), count), np.float32)
    for q, query in enumerate(queries):
        cut = [g for g in grams.cut(fold(query)) if g in grams.weight]
        size = sum(grams.weight[g] ** 2 for g in cut) ** 0.5 or 1
        for gram in cut:
            out[q, grams.at[gram]] += grams.weight[gram] ** 2 / size
    return out / np.array(grams.size, np.float32)


def score(name, near, places, rows, listed):
    first, best = near.argmax(1), near.max(1)
    traps = np.array([r["sold_at"] == "none" for r in rows])
    right = np.array([places[j] != "none" and bool(set(places[j].split("|")[:1]) & set(r["sold_at"].split("|"))) for j, r in zip(first, rows)])
    says = np.array([places[j] != "none" for j in first])
    alarms = np.sort(best[traps & says])[::-1]
    least = alarms[int(0.05 * traps.sum())] + 1e-6 if len(alarms) > int(0.05 * traps.sum()) else 0
    new = ~traps & ~listed
    print(f"{name:28} right first {right[~traps].mean():6.1%}   not on the list {right[new].mean():6.1%}   "
          f"sure and right {(right & (best >= least))[~traps].mean():6.1%}   sure and wrong {(~right & says & (best >= least))[~traps].mean():6.1%}")


def main():
    cache, *models = [a for a in sys.argv[1:] if a != "--needs"]
    known = entries(training())
    texts, places = [fold(t) for t, _ in known], [p for _, p in known]
    asked = [r["query"] for r in TEST]
    words = {fold(w["word"]) for w in LISTED}
    listed = np.array([fold(r["query"] if r["meant"] == "=" else r["meant"]) in words for r in TEST])
    spelt = letters(Trigrams(known), asked + TRY, len(known))
    n = len(TEST)
    print(f"{n} lines, {sum(r['sold_at'] == 'none' for r in TEST)} want no place, {len(known)} entries, {(~listed).sum()} lines are not on the list")
    score("letters", spelt[:n], places, TEST, listed)
    ways = {"letters": spelt}
    for name in models:
        vectors, start = Vectors(cache, name), time.monotonic()
        vectors.add(texts + asked + TRY)
        meant = (vectors.of(asked + TRY) @ vectors.of(texts).T).astype(np.float32)
        ways |= {name: meant, f"letters + {name}": spelt + meant}
        for way in (name, f"letters + {name}"):
            score(way, ways[way][:n], places, TEST, listed)
    print()
    for i, query in enumerate(TRY):
        print(f"{query:30} " + "   ".join(f"{w}: {texts[near[n + i].argmax()]} -> {places[near[n + i].argmax()].split('|')[0]}" for w, near in ways.items()))


if __name__ == "__main__":
    main()
