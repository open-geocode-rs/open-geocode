"""Score models by what they answer, on the hand-written files and on real searches nothing was taught from.

    python3 score.py REAL-TEST.json --hold 0 --plain [REAL-TRAIN.json]      # the small table taught directly
    python3 score.py REAL-TEST.json --teacher FOLDER --student FOLDER       # taught models, `--test` for the frozen files

Real searches: an answer is right at 1 when its category is among those that answered the search, and `share` is the
part of the real answers of that category. The word list is what og ships without any model.
"""
import os
import argparse
import json
import time
from collections import Counter, defaultdict
from pathlib import Path

import numpy as np
import torch

import student
from shared import DATA, NOT_KINDS, fold, read, slice_of, training
from teach import KINDS, PRESETS, kinds, places, searches, things

NONE = len(PRESETS)


def listed():
    """og's words: folded text to presets, from the generated catalog."""
    c = json.loads(Path(os.environ["OG_SOURCE"], "catalog/categories.json").read_text(encoding="utf-8"))
    at = {}
    by_cuisine = defaultdict(list)
    for i, (pid, _, _, tags) in enumerate(c["presets"]):
        for t in tags:
            if t.startswith("cuisine="):
                by_cuisine[t.replace("=", " ")].append(i)
    def presets(k):
        return [k] if k < len(c["presets"]) else by_cuisine.get(c["kinds"][k - len(c["presets"])][0], [])
    for table in ("regional", "names"):
        for w, ps in c[table].items():
            at[fold(w)] = ps
    for w, senses in c["sought"].items():
        steps = max(senses, key=lambda s: len(s[0]))[2]
        got = [p for step in steps for k in step for p in presets(k)]
        if got:
            at[fold(w)] = got
    return at


def by_words(table, text):
    """The longest run of words the list holds."""
    words = fold(text).split()
    for size in range(len(words), 0, -1):
        for i in range(len(words) - size + 1):
            got = table.get(" ".join(words[i : i + size]))
            if got:
                return got
    return []


def ranked(scores, n=3):
    order = np.argsort(-scores, 1)[:, :n]
    return [[(int(k), float(row[k])) for k in at] for at, row in zip(order, scores)]


def score_things(rows, answers):
    good = [i for i, r in enumerate(rows) if r["sold_at"] != "none"]
    first = third = 0
    for i in good:
        wanted = r = set(rows[i]["sold_at"].split("|"))
        said = [PRESETS[k] if k < NONE else "none" for k, _ in answers[i]]
        first += bool(said) and said[0] in wanted
        third += bool(set(said[:3]) & wanted)
    traps = [i for i, r in enumerate(rows) if r["sold_at"] == "none"]
    held = sum(not answers[i] or answers[i][0][0] == NONE for i in traps)
    return f"right at 1 {first / len(good):6.1%}  within 3 {third / len(good):6.1%}  traps left alone {held / max(1, len(traps)):6.1%}  ({len(good)}+{len(traps)})"


def score_real(rows, answers):
    first = share = third = 0
    for (_, real, _), said in zip(rows, answers):
        said = [k for k, _ in said if k < NONE]
        first += bool(said) and real.get(said[0], 0) >= 0.1
        share += real.get(said[0], 0) if said else 0
        third += any(real.get(k, 0) >= 0.1 for k in said[:3])
    n = len(rows)
    return f"right at 1 {first / n:6.1%}  within 3 {third / n:6.1%}  share {share / n:6.1%}  ({n})"


def score_kinds(rows, answers):
    good = [i for i, r in enumerate(rows) if r["kind"] not in NOT_KINDS]
    first = sum(KINDS[answers[i][0][0]] in [rows[i]["kind"], *(rows[i].get("also") or "").split("|")] for i in good)
    third = sum(rows[i]["kind"] in [KINDS[k] for k, _ in answers[i][:3]] for i in good)
    return f"right at 1 {first / len(good):6.1%}  within 3 {third / len(good):6.1%}  ({len(good)})"


def main():
    ask = argparse.ArgumentParser()
    ask.add_argument("real")
    ask.add_argument("--hold", type=int, default=0)
    ask.add_argument("--plain", nargs="?", const="")
    ask.add_argument("--teacher")
    ask.add_argument("--student")
    ask.add_argument("--test", action="store_true")
    ask.add_argument("--rounds", type=int, default=12)
    a = ask.parse_args()
    if a.test:
        kind_rows, thing_rows = read("test.tsv"), read("test_things.tsv")
    else:
        kind_rows = [r for r in training() if slice_of(r) == a.hold]
        thing_rows = [r for p in sorted((DATA / "train_things").glob("*.tsv")) for r in read(f"train_things/{p.name}") if slice_of(r) == a.hold]
    real_rows = [r for r in searches(a.real) if r[2][2] in ("Recommend", "Things-to-do")]
    texts = [r["query"] for r in kind_rows], [r["query"] for r in thing_rows], [r[0] for r in real_rows]
    models = {}
    table = listed()
    models["og's words"] = lambda texts, task: [[(k, 1.0) for k in by_words(table, t)] for t in texts]
    if a.plain is not None:
        kind, sold, real = kinds(a.hold)[0], places(a.hold) + things(a.hold)[0], searches(a.plain)
        at = {t: i for i, t in enumerate(dict.fromkeys([t for t, *_ in kind] + [t for t, _ in sold] + [t for t, *_ in real]))}
        hard = {(0, at[t]): s for t, s, _ in kind} | {(1, at[t]): s for t, s, _ in real} | {(1, at[t]): s for t, s in sold}
        torch.set_num_threads(3)
        started = time.time()
        direct = student.train(list(at), None, hard, [len(KINDS), NONE + 1], rounds=a.rounds)
        print(f"small table taught directly on {len(at)} texts in {time.time() - started:.0f} s", flush=True)
        models["small table, direct"] = lambda texts, task: ranked(student.answers(direct, texts)[task])
    if a.teacher:
        teacher = student.Teacher(a.teacher)
        models["taught model"] = lambda texts, task: ranked(teacher.answers(texts, (task,))[0])
    if a.student:
        small = student.Student([len(KINDS), NONE + 1])
        small.load_state_dict(torch.load(Path(a.student) / "student.pt", weights_only=True))
        models["small copy of it"] = lambda texts, task: ranked(student.answers(small, texts)[task])
    for name, model in models.items():
        print(name)
        if name != "og's words":
            print("  kinds of place ", score_kinds(kind_rows, model(texts[0], 0)))
        print("  dishes, errands", score_things(thing_rows, model(texts[1], 1)))
        print("  real searches  ", score_real(real_rows, model(texts[2], 1)), flush=True)


if __name__ == "__main__":
    main()
