"""What og answers with the word list, then with the letter table behind it, in og's own order.

    python3 asked.py REAL-TEST.json NAMES.json TABLE.pt [--final] [--catalog CATEGORIES.json]

As in og: a listed word that is the whole text, or stands at its start or end beside a place, answers; then the same
without the words that only say how. Else what is left is split into what and where at every word, longest place first. No
map is read here, so a place is taken as known when the table says it names somewhere. By default the half of the real test searches that settings are chosen by; `--final` is the
other half and the frozen file of dishes and errands. `--catalog` reads another word list, such as the one before.
"""
import os
import json
import sys
import zlib
from collections import defaultdict

import numpy as np

import student
from press import load
from score import NONE, PRESETS, fold, searches
from shared import DATA, NOT_KINDS, read, slice_of, training
from table import LEVELS, ask, names

OG = os.environ["OG_SOURCE"].rstrip("/") + "/"


class Words:
    def __init__(self, catalog):
        c = json.load(open(catalog, encoding="utf-8"))
        n, cuisines = len(c["presets"]), defaultdict(list)
        # A catalog from before kinds had tags has none.
        for i, (_, _, _, *tags) in enumerate(c["presets"]):
            for t in tags[0] if tags else ():
                if t.startswith("cuisine="):
                    cuisines[t.replace("=", " ")].append(i)
        self.presets = lambda k: [k] if k < n else cuisines.get(c["kinds"][k - n][0], [])
        self.named = defaultdict(list)
        for w, p in [*c["names"].items(), *c["regional"].items()]:
            self.named[fold(w)] += p
        self.sought = {fold(w): s for w, s in c.get("sought", {}).items()}
        lines = open(OG + "src/parse/lattice/data/near.txt", encoding="utf-8")
        self.links = {fold(w) for line in lines if line[0] != "#" for w in line.strip().split("|")} - {""}

    def __call__(self, text, language, country):
        senses = self.sought.get(text, [])
        own = [s for s in senses if s[1] == country] or [s for s in senses if not s[1] and {language, "en"} & set(s[0])]
        return [p for s in own for step in s[2] for k in step for p in self.presets(k)] or list(self.named.get(text, []))

    def bare(self, words):
        """Without words like `in` and `near` at either end."""
        words, cut = list(words), True
        while cut:
            cut = False
            for n in range(min(4, len(words)), 0, -1):
                if " ".join(words[:n]) in self.links:
                    words, cut = words[n:], True
                    break
                if " ".join(words[-n:]) in self.links:
                    words, cut = words[:-n], True
                    break
        return words


def main():
    real_file, towns, path = sys.argv[1:4]
    final = "--final" in sys.argv
    words = Words(sys.argv[sys.argv.index("--catalog") + 1] if "--catalog" in sys.argv else OG + "catalog/categories.json")
    model, told, least = load(path)
    index = {p: i for i, p in enumerate([*PRESETS, "none"])}
    ids, small = [index[n] for n in told], student.pressed(model, 0, LEVELS)
    seen = {}

    def tell(texts):
        new = [t for t in dict.fromkeys(texts) if t not in seen]
        if new:
            shares = ask(small, ids, new)
            for t, row in zip(new, shares):
                seen[t] = (int(row[:NONE].argmax()) if 1 - row[NONE] >= least else None, row[NONE] > 0.5)

    def listed(w, language, country):
        """The kind of a listed word that is the text, or stands beside nothing or somewhere at one end of it."""
        got = words(" ".join(w), language, country)
        if got:
            return got[0], "word"
        for n in range(len(w) - 1, 0, -1):
            for what, rest in ((w[:n], w[n:]), (w[-n:], w[:-n])):
                got = words(" ".join(what), language, country) if len(" ".join(what)) >= 4 else []
                if got:
                    left = " ".join(words.bare(rest))
                    tell([left] if left else [])
                    return (got[0], "word + place") if not left or seen[left][1] else None
        return None

    def answer(text, language, country):
        """(preset, by what) or (None, why not)."""
        rest = student.plain(text)
        got = listed(fold(text).split(), language, country) or listed(fold(rest).split(), language, country)
        if got:
            return got
        w, splits = fold(rest).split(), []
        for n in range(len(w) - 1, 0, -1):
            splits += [(words.bare(w[:-n]), words.bare(w[-n:])), (words.bare(w[n:]), words.bare(w[:n]))]
        splits = [(" ".join(a), " ".join(b)) for a, b in splits if a and b]
        tell([rest] + [t for s in splits for t in s])
        for what, place in splits:
            if seen[what][0] is not None and seen[place][1]:
                return seen[what][0], "table + place"
        return (seen[rest][0], "table") if seen[rest][0] is not None else (None, "nothing")

    every = [(t, {k for k, v in s.items() if v >= 0.1}, a[0], a[1]) for t, s, a in searches(real_file)
             if a[2] in ("Recommend", "Things-to-do") and zlib.crc32(t.encode()) % 2 == (1 if final else 0)]
    needs = read("test_needs.tsv") if final else []
    rows = read("test_things.tsv") if final else [r for p in sorted((DATA / "train_things").glob("*.tsv")) for r in read(f"train_things/{p.name}") if slice_of(r) == 0]
    line = lambda r: (r["query"], {index[p] for p in r["sold_at"].split("|") if p in index and p != "none"}, r["language"], r["country"])
    calm = [r for r in (read("test.tsv") if final else [r for r in training() if slice_of(r) == 0]) if r["kind"] in NOT_KINDS]
    sets = {
        "real searches": every,
        "dishes and errands": [line(r) for r in rows if r["sold_at"] != "none"],
        "texts that ask for nothing": [line(r) for r in rows if r["sold_at"] == "none"] + [(r["query"], set(), r["language"], r["country"]) for r in calm],
        "needs": [line(r) for r in needs if r["sold_at"] != "none"],
        "texts that look like a need": [line(r) for r in needs if r["sold_at"] == "none"],
        "names of towns": [(t, set(), "en", "US") for t in names(towns, True)[:1500]],
    }
    for name, asked in sets.items():
        if not asked:
            continue
        got = [answer(t, la, co) for t, _, la, co in asked]
        n, out = len(asked), []
        for by in ("word", "word + place", "table + place", "table"):
            mine = [g[0] in r[1] for g, r in zip(got, asked) if g[1] == by]
            out.append(f"{by} {len(mine) / n:.1%}" + (f" (right {sum(mine) / len(mine):.0%})" if mine and name[0] in "rdn" else ""))
        right = sum(g[0] in r[1] for g, r in zip(got, asked)) / n
        only = sum(g[0] in r[1] for g, r in zip(got, asked) if g[1].startswith("word")) / n
        print(f"{name} ({n}): right by words {only:.1%}, with the table {right:.1%}, silent {sum(g[0] is None for g in got) / n:.1%}\n     " + ", ".join(out), flush=True)


if __name__ == "__main__":
    main()
