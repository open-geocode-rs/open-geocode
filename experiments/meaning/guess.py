"""Which rule guesses best what a half-typed text will ask for: the letter table, the listed phrases it may become, or both?

    python3 guess.py TABLE.pt ...

The phrases are og's own list (catalog/sought.tsv) and the titles of its kinds, in the language of the map and in English.
"""
import json
import sys
from bisect import bisect_left
from collections import defaultdict

import numpy as np

import student
import typed
from cuts import tests
from press import load
from score import NONE, PRESETS
from table import LEVELS, ask

INDEX = {p: i for i, p in enumerate(PRESETS)}


def phrases():
    """{key: preset numbers its first step stands for}; a cuisine stands for every kind that has it."""
    cuisines = defaultdict(list)
    for i, (_, _, _, tags) in enumerate(typed.CATALOG):
        for t in tags:
            if t.startswith("cuisine="):
                cuisines[t].append(i)
    out = {}
    lines = open(typed.OG / "catalog/sought.tsv", encoding="utf-8")
    next(lines)
    for line in lines:
        word, language, country, steps = line.rstrip("\n").split("\t")
        if country in ("", "US", "FR", "DE", "LU") and {"en", "fr", "de"} & set(language.split(",")):
            got = [k for one in steps.split(" > ")[0].split("|") for k in ([INDEX[one]] if one in INDEX else cuisines.get(one, []))]
            out.setdefault(student.key(word), set()).update(got)
    catalog = json.loads((typed.OG / "catalog/categories.json").read_text(encoding="utf-8"))
    for table in ("names", "regional"):
        for word, at in catalog[table].items():
            out.setdefault(student.key(word), set()).update(k for k in at if k < len(PRESETS))
    return {k: v for k, v in out.items() if v}


def main():
    asked, called = tests()
    known = phrases()
    every = sorted(known)
    print(len(every), "phrases")

    def becoming(text):
        at = bisect_left(every, text)
        found = []
        while at < len(every) and every[at].startswith(text):
            found.append(every[at])
            at += 1
        return found

    for path in sys.argv[1:]:
        model, told, _ = load(path)
        index = {p: i for i, p in enumerate([*PRESETS, "none"])}
        ids, small = [index[n] for n in told], student.pressed(model, 0, LEVELS)
        print(path.split("/")[-1])
        for how in typed.CUTS:
            texts = [student.plain(typed.cut(t, how)) for t, _ in asked]
            shares = ask(small, ids, texts)[:, :NONE]
            ways = defaultdict(list)
            for text, share, (_, wanted) in zip(texts, shares, asked):
                table = share.argsort()[::-1][:3].tolist()
                ends = becoming(text) if len(text) >= 3 else []
                weigh = lambda p: max(share[k] for k in known[p]) / (3 + len(p) - len(text))
                best = sorted(ends, key=weigh, reverse=True)
                listed = [max(known[p], key=lambda k: share[k]) for p in ([text] if text in known else best)]
                both = share.copy()
                for p in ends:
                    for k in known[p]:
                        both[k] += 3 * share[k] / (3 + len(p) - len(text)) + (1e-3 if p != text else 1)
                ways["table"].append(table[0] in wanted)
                ways["list"].append(bool(listed) and listed[0] in wanted)
                ways["listed at all"].append(bool(listed))
                ways["list, then table"].append((listed[0] if listed else table[0]) in wanted)
                ways["both added"].append(int(both.argmax()) in wanted)
                ways["both, one of three"].append(bool(set(both.argsort()[::-1][:3].tolist()) & wanted))
            print(f"   {how:6}" + "   ".join(f"{n} {np.mean(v):4.0%}" for n, v in ways.items()), flush=True)


if __name__ == "__main__":
    main()
