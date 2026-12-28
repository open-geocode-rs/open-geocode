"""Teach the letter table og reads, and score it on texts it was not taught.

    python3 table.py REAL-TRAIN.json REAL-TEST.json TOWNS.json STREETS.json OUT-FOLDER BITS:WIDTH:ROUNDS:WEIGHT:CUTS ...

It learns two kinds of answer: a preset, and `none` for the name of a town, a street or a business. It is taught and
asked what og asks it: a text without the words at its ends that only say how a place should be ("best cheap", "near me").
WEIGHT is how much a text that names no kind counts. Every text is also taught cut off at CUTS places drawn at random, with
the answers of the whole, so that the table says what a beginning is most often the beginning of. No hand-written line is
taught but the phrases `attested.py` kept. 4,000 names of each kind and the test part of the real searches are left out. The scores
use the half of the real test searches that settings may be chosen by. The threshold lets 2% of the towns and
streets left out through, half of them cut off as a person types them.
"""
import argparse
import json
import random
import time
import zlib
from collections import Counter
from pathlib import Path

import numpy as np
import torch

import student
from score import NONE, NOT_KINDS, PRESETS, read, searches, listed, slice_of, training
from shared import DATA

LEVELS = 3


def held_out(hold=0):
    rows = [r for p in sorted((DATA / "train_things").glob("*.tsv")) for r in read(f"train_things/{p.name}") if slice_of(r) == hold]
    lines = [r for r in training() if slice_of(r) == hold]
    sold = [(r["query"], set(r["sold_at"].split("|"))) for r in rows if r["sold_at"] != "none"]
    quiet = [r["query"] for r in rows if r["sold_at"] == "none"] + [r["query"] for r in lines if r["kind"] in NOT_KINDS]
    return sold, quiet



def names(path, hold):
    """4,000 names drawn at random to test with, or all the others."""
    every = json.loads(Path(path).read_text(encoding="utf-8"))
    held = set(random.Random(1).sample(every, 4000))
    return sorted(held) if hold else [n for n in every if n not in held]


def half_typed(texts):
    """The texts, every other one cut off where a person may still be typing."""
    draw = random.Random(3)
    return [(t if i % 2 or len(t) < 5 else t[: draw.randint(3, len(t) - 1)].strip(), set()) for i, t in enumerate(texts)]


def met(real, towns):
    """How often the real searches hold each name. Beside words in lower case a town is spelt with a capital, and "store", which
    is a town too, is not."""
    every = set(names(towns, False))
    known, held, capital, small = {n.casefold(): n for n in every if len(n) > 3}, Counter(), Counter(), Counter()
    for text, _, _ in searches(real):
        words = text.split()
        mixed = any(w[0].isupper() for w in words) and any(w[0].islower() for w in words)
        for i in range(len(words)):
            for j in range(i + 1, min(len(words), i + 3) + 1):
                part = " ".join(words[i:j])
                if part.casefold() in known and j - i < len(words):
                    held[part.casefold()] += 1
                    if mixed:
                        (capital if part[0].isupper() else small)[part.casefold()] += 1
    return {known[k]: n for k, n in held.items() if capital[k] > 2 * small[k]}


def published():
    """The words og's catalog holds, as texts with the presets they stand for, the first counting most."""
    out = {}
    for w, ps in listed().items():
        share = [1 / (i + 1) for i in range(len(ps))]
        out[w] = {p: s / sum(share) for p, s in zip(ps, share)}
    return out


def taught(real, towns, streets):
    """Real searches, the words og's catalog holds, which are those of OpenStreetMap's mappers and phrases met in real searches,
    and names of towns. Nothing that was only thought up."""
    rows = [*published().items()] + [(t, s) for t, s, _ in searches(real)]
    rows += [(t, {NONE: 1.0}) for path in (towns, streets) for t in names(path, False)]
    # A name keeps its own words ("Best", "Bon Air"), for og reads past none of them once a name is found.
    return {(t if s.get(NONE) == 1.0 else student.plain(t)): s for t, s in rows}


def beginnings(rows, cuts, seed=2):
    """The rows, and `cuts` beginnings of each of three letters or more."""
    draw, out = random.Random(seed), {}
    for text, share in rows.items():
        for _ in range(cuts):
            if len(text) > 4:
                out.setdefault(text[: draw.randint(3, len(text) - 1)].strip(), []).append(share)
    for text, shares in out.items():
        if text not in rows:
            sums = {}
            for share in shares:
                for kind, part in share.items():
                    sums[kind] = sums.get(kind, 0) + part / len(shares)
            yield text, sums, len(shares)


def ask(small, ids, texts):
    out = np.zeros((len(texts), NONE + 1), np.float32)
    out[:, ids] = student.shares(small, texts)
    return out


def report(name, small, ids, tests):
    said = {k: ask(small, ids, [student.plain(t) for t, _ in rows]) for k, rows in tests.items()}
    least = float(np.quantile(np.concatenate([1 - said[k][:, NONE] for k in ("towns", "streets")]), 0.98))
    out = [f"{name} sure from {least:.4f}"]
    for k in ("real", "dishes"):
        top, sure = said[k][:, :NONE].argmax(1), 1 - said[k][:, NONE] >= least
        right = np.array([int(t) in w for t, (_, w) in zip(top, tests[k])])
        out.append(f"{k}: answers {sure.mean():.1%} right {(right & sure).mean():.1%}, would be right {right.mean():.1%}")
    for k in ("towns", "streets", "no kind"):
        none = said[k][:, NONE]
        out.append(f"{k}: taken for a kind {(1 - none >= least).mean():.1%}, known as such {(none > 0.5).mean():.1%}")
    print("\n   ".join(out), flush=True)
    return least


def main():
    a = argparse.ArgumentParser()
    for one in ("train", "test", "towns", "streets", "out"):
        a.add_argument(one)
    a.add_argument("sizes", nargs="+")
    a = a.parse_args()
    torch.set_num_threads(4)
    index = {p: i for i, p in enumerate(PRESETS)}
    sold, calm = held_out()
    tests = {
        "real": [(t, {k for k, v in s.items() if v >= 0.1}) for t, s, about in searches(a.test)
                 if about[2] in ("Recommend", "Things-to-do") and zlib.crc32(t.encode()) % 2 == 0],
        "dishes": [(t, {index[p] for p in w if p in index}) for t, w in sold],
        "no kind": [(t, set()) for t in calm],
        "towns": half_typed(names(a.towns, True)),
        "streets": half_typed(names(a.streets, True)),
    }
    rows, often = taught(a.train, a.towns, a.streets), met(a.train, a.towns)
    for size in a.sizes:
        bits, width, rounds, weight, cuts = map(int, size.split(":"))
        every = [(t, s, 1 + min(often.get(t, 0), 80)) for t, s in rows.items()] + [(t, s, min(n, 8) ** 0.5) for t, s, n in beginnings(rows, cuts)]
        texts = [t for t, _, _ in every]
        ids = sorted({p for _, s, _ in every for p in s})
        slot = {p: i for i, p in enumerate(ids)}
        hard = {(0, i): {slot[p]: v for p, v in s.items()} for i, (_, s, _) in enumerate(every)}
        weights = [w * (1 + (weight - 1) * s.get(NONE, 0)) for _, s, w in every]
        print(f"{len(rows)} texts, {len(texts)} with their beginnings, {len(ids)} answers; tests {({k: len(v) for k, v in tests.items()})}", flush=True)
        started = time.time()
        model = student.train(texts, None, hard, [len(ids)], rounds=rounds, buckets=1 << bits, width=width, weight=weights)
        small = student.pressed(model, 0, LEVELS)
        least = report(f"{size} in {time.time() - started:.0f} s", small, ids, tests)
        torch.save({**model.state_dict(), "ids": torch.tensor(ids), "least": least}, f"{a.out}/{size.replace(':', '-')}.pt")


if __name__ == "__main__":
    main()
