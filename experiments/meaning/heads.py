"""Score models that know meaning on the hand-written files, beside fastText and the word list.

    FASTTEXT=... python3 heads.py CACHE SCRATCH MODEL...            # slices of the training set
    FASTTEXT=... python3 heads.py CACHE SCRATCH MODEL... --test     # and the frozen test set
"""
import hashlib
import pickle
import sys
from collections import defaultdict
from concurrent.futures import ProcessPoolExecutor
from pathlib import Path

import numpy as np
import torch

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "fasttext"))
from embed import Vectors
from evaluate import split, table
from shared import NOT_KINDS, FastText, Lookup, place, read, script, slice_of, training
from train import KINDS, PLAIN, fit, lines, threshold

PARTS = 5


def pairs(rows, words):
    out = [(w["word"], w["kind"], 1.0) for w in words]
    for r in rows:
        weight = float(PLAIN if r["kind"] in NOT_KINDS else 1)
        out.append((r["query"], r["kind"], weight))
        if r["meant"] != "=":
            out.append((r["meant"], r["kind"], weight))
    return out


def classifier(vectors, known, names, seed=1):
    """One linear layer on the frozen vectors."""
    torch.manual_seed(seed)
    x = torch.from_numpy(vectors.of([t for t, _, _ in known]))
    y = torch.tensor([names.index(k) for _, k, _ in known])
    weight = torch.tensor([w for _, _, w in known])
    mean, scale = x.mean(0), x.std(0).mean()
    layer = torch.nn.Linear(x.shape[1], len(names))
    opt = torch.optim.AdamW(layer.parameters(), lr=3e-3, weight_decay=0.02)
    x = (x - mean) / scale
    rounds = 14
    for _ in range(rounds):
        for at in torch.randperm(len(x)).split(256):
            opt.zero_grad()
            loss = torch.nn.functional.cross_entropy(layer(x[at]), y[at], reduction="none", label_smoothing=0.05)
            (loss * weight[at]).mean().backward()
            opt.step()

    def rank(texts):
        with torch.no_grad():
            return torch.softmax(layer((torch.from_numpy(vectors.of(texts)) - mean) / scale), 1).numpy()

    return rank


def nearest(vectors, known, names):
    base = vectors.of([t for t, _, _ in known])
    kind = np.array([names.index(k) for _, k, _ in known])

    def rank(texts):
        near = vectors.of(texts) @ base.T
        out = np.zeros((len(texts), len(names)))
        for k in range(len(names)):
            if (kind == k).any():
                out[:, k] = near[:, kind == k].max(1)
        return out

    return rank


def ranked(scores, names):
    order = np.argsort(-scores, axis=1)[:, :10]
    return [[(names[j], float(row[j])) for j in best] for row, best in zip(scores, order)]


def dense(answers, names):
    out = np.zeros((len(answers), len(names)))
    for i, one in enumerate(answers):
        for name, p in one:
            out[i, names.index(name)] = p
    return out / np.maximum(out.sum(1, keepdims=True), 1e-9)


def rivals(job):
    """fastText's and the word list's answers; the same data is never trained twice."""
    scratch, part, rows, words, queries, names = job
    key = hashlib.sha1(repr((lines(rows, words), queries, KINDS)).encode()).hexdigest()[:16]
    kept = Path(scratch) / f"{key}.pickle"
    if not kept.exists():
        model, _ = fit("supervised", f"part{part}", lines(rows, words), scratch, KINDS)
        fast = dense(FastText(model).rank_all(queries), names)
        look = Lookup(words, True)
        kept.write_bytes(pickle.dumps((fast, [look.rank(q) for q in queries])))
        model.unlink()
    return pickle.loads(kept.read_bytes())


def answer(stores, base, rows, words, queries, names):
    known = pairs(rows, words)
    fast, listed = base
    out = {"word list, also beginnings": listed, "fastText": ranked(fast, names)}
    for name, vectors in stores.items():
        out[f"{name}: nearest"] = ranked(nearest(vectors, known, names)(queries), names)
        by = classifier(vectors, known, names)(queries)
        out[f"{name}: classifier"] = ranked(by, names)
        # A geometric mean: both have to find the kind likely.
        out[f"{name}: with fastText"] = ranked(np.sqrt(np.maximum(by, 1e-6) * np.maximum(fast, 1e-6)), names)
    return out


def main():
    test = "--test" in sys.argv
    cache, scratch, *models = [a for a in sys.argv[1:] if not a.startswith("--")]
    torch.set_num_threads(3)
    Path(scratch).mkdir(parents=True, exist_ok=True)
    rows, words = training(), read("words.tsv")
    names = [k["kind"] for k in read("kinds.tsv")]
    stores = {name: Vectors(cache, name) for name in models}
    parts = [([r for r in rows if slice_of(r) != p], [r for r in rows if slice_of(r) == p]) for p in range(PARTS)]
    lines_of = read("test.tsv")
    parts.append((rows, lines_of))
    jobs = [(scratch, p, kept, words, [r["query"] for r in mine], names) for p, (kept, mine) in enumerate(parts)]
    with ProcessPoolExecutor(3) as pool:
        base = list(pool.map(rivals, jobs))
    if not models:
        return
    answers, held = defaultdict(list), []
    for (kept, mine), one in zip(parts[:PARTS], base):
        for name, got in answer(stores, one, kept, words, [r["query"] for r in mine], names).items():
            answers[name] += got
        held += mine
    least = {name: threshold(got, held) for name, got in answers.items()}
    print("slices of the training set")
    table(answers, held, least)
    if not test:
        return
    got = answer(stores, base[-1], rows, words, [r["query"] for r in lines_of], names)
    print("\nthe frozen test set")
    table(got, lines_of, least)
    shown = {n: got[n] for n in got if "nearest" not in n}
    split(shown, lines_of, lambda r: "whole" if r["meant"] == "=" else "partial", "by how much was typed", least)
    split(shown, lines_of, lambda r: script(r["query"]), "by script", least)


if __name__ == "__main__":
    main()
