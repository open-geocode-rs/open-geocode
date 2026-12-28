"""Which place sells the thing that somebody types? The word list, trigrams and fastText on data/test_things.tsv.

    FASTTEXT=/path/to/fasttext python3 things_trial.py OUT           # slices of the training set
    FASTTEXT=/path/to/fasttext python3 things_trial.py OUT --test    # and the frozen test set
    ... things_trial.py OUT --test --needs                           # words of needs.tsv too, on data/test_needs.tsv

Every answer is a preset id. Thresholds come from the slices: at most 5% of the lines that want no place get one.
"""
import sys
import time
from collections import defaultdict
from functools import lru_cache
from pathlib import Path

from evaluate import PARTS, both, table
from shared import DATA, FastText, Lookup, Trigrams, fold, place, read, slice_of
from train import KINDS, PLAIN, fit

NEEDS = "--needs" in sys.argv
THINGS, WANTED = read("things.tsv"), read("needs.tsv") if NEEDS else []
TEST = read("test_needs.tsv" if NEEDS else "test_things.tsv")
EXACT = {(r["kind"], r["language"], r["country"], r["word"]): r["presets"] for r in read("words_exact.tsv")}
PRESET = {r["kind"]: r["og preset"] for r in read("kinds.tsv")}


def training():
    rows = [row for path in sorted((DATA / "train_things").glob("*.tsv")) for row in read(f"train_things/{path.name}")]
    texts = lambda row: {fold(text) for text in (row["query"], row["meant"]) if text != "="}
    held = set().union(*map(texts, TEST))
    return [row for row in rows if not texts(row) & held]


def kind_words():
    """words.tsv as og would use it: a word leads to its kind's preset, or to the narrower ones of words_exact.tsv."""
    for row in read("words.tsv"):
        places = EXACT.get((row["kind"], row["language"], row["country"], row["word"]), PRESET[row["kind"]])
        if places != "none" and not places.startswith("none "):
            yield {"word": row["word"], "kind": places, "language": row["language"], "country": row["country"].strip("*")}


LISTED = [{"word": r["word"], "kind": r["sold_at"], "language": r["language"], "country": r["country"]} for r in THINGS + WANTED]
WITHOUT = LISTED[: len(THINGS)]
KIND_WORDS = list(kind_words())


def apart(ranked):
    """[("a|b", score)] as [("a", score), ("b", score)], the first mention of a preset only."""
    out = {}
    for places, score in ranked:
        for preset in places.split("|"):
            out.setdefault(preset, score)
    return list(out.items())


@lru_cache(maxsize=1)
def local(name, country, language, prefix):
    """The words that hold where the line was typed: its language and English, local meanings of its country."""
    table = {"things": LISTED, "without needs.tsv": WITHOUT, "both": LISTED + KIND_WORDS, "kinds": KIND_WORDS}[name]
    return Lookup([w for w in table if w["language"].split("-")[0] in (language, "en") and w["country"] in ("", country)], prefix)


def whole_text(look, query):
    """og's plan: the whole typed text is a listed word, or the beginning of one."""
    text = fold(query)
    found = look.kinds.get(text) or look.starts.get(text)
    return [(places, 1.0) for places, _ in found.most_common()] if found else []


def entries(rows):
    out = [(w["word"], w["kind"]) for w in LISTED]
    for row in rows:
        out += [(text, row["sold_at"]) for text in (row["query"], row["meant"]) if text != "="]
    return out


def lines(rows, first):
    out = []
    for text, places in entries(rows):
        names = places.split("|")[: 1 if first else None]
        out += [" ".join(f"__label__{n}" for n in names) + f" {fold(text)}"] * (PLAIN if places == "none" else 1)
    return [line for line in out if not line.split()[-1].startswith("__label__")]


def by_list(asked):
    """What the word lists answer. The lines are taken place by place, so that one index at a time is in memory."""
    anywhere = lambda look, query: look.rank(query)
    ways = {"kind words, anywhere": ("kinds", anywhere), "things, whole text": ("things", whole_text),
            "things, anywhere": ("things", anywhere), "things and kinds, anywhere": ("both", anywhere)}
    if NEEDS:
        ways |= {"without needs.tsv, whole text": ("without needs.tsv", whole_text), "without needs.tsv, anywhere": ("without needs.tsv", anywhere)}
    order = sorted(range(len(asked)), key=lambda i: (asked[i]["language"], asked[i]["country"]))
    got = {}
    for name, (words, way) in ways.items():
        got[name] = [None] * len(asked)
        for i in order:
            row = asked[i]
            got[name][i] = apart(way(local(words, row["country"], row["language"].split("-")[0], True), row["query"]))
    return got


def learned(rows, asked, out, name):
    """What trigrams and fastText answer after seeing `rows`."""
    queries = [r["query"] for r in asked]
    near = Trigrams(entries(rows))
    got = {"nearest by trigrams": [apart(near.rank(q)) for q in queries]}
    for label, first in [("fastText, all places", False), ("fastText, best place", True)]:
        path = Path(out) / f"{name}-{'first' if first else 'all'}.bin"
        fit("supervised", path.stem, lines(rows, first), out, KINDS)
        got[label] = FastText(path).rank_all(queries)
    return got


def show(got, rows, least):
    table(got, rows, least)
    good = [i for i, r in enumerate(rows) if r["thing"] != "none"]
    print("first answer is the best place: " + ", ".join(
        f"{name} {sum(bool(a[i]) and a[i][0][0] == rows[i]['sold_at'].split('|')[0] for i in good) / len(good):.1%}" for name, a in got.items()))


def main():
    out = Path(sys.argv[1])
    out.mkdir(parents=True, exist_ok=True)
    rows, sliced, held = training(), defaultdict(list), []
    for part in range(PARTS):
        asked = [r for r in rows if slice_of(r, PARTS) == part]
        for name, ranked in learned([r for r in rows if slice_of(r, PARTS) != part], asked, out, "slice").items():
            sliced[name] += ranked
        held += asked
    sliced = by_list(held) | sliced
    least = {}
    for name, ranked in sliced.items():
        scores = sorted((place(a)[1] for a, row in zip(ranked, held) if row["thing"] == "none"), reverse=True)
        least[name] = scores[int(0.05 * len(scores))] + 1e-6
    least |= {name: 0.5 for name in least if "whole text" in name}  # it says yes or no; there is no score to cut
    pair = ("things and kinds, anywhere", "fastText, all places")
    mix = lambda got: both(got[pair[0]], got[pair[1]], (least[pair[0]], least[pair[1]]))
    sliced["list, then fastText"], least["list, then fastText"] = mix(sliced), least[pair[0]]
    print("SLICES OF THE TRAINING SET")
    show(sliced, held, least)
    if "--test" not in sys.argv:
        return
    test, start = TEST, time.monotonic()
    got = by_list(test) | learned(rows, test, out, "things")
    got["list, then fastText"] = mix(got)
    print(f"\nFROZEN TEST SET ({time.monotonic() - start:.0f} s with training)")
    show(got, test, least)
    whole = [i for i, r in enumerate(test) if r["meant"] == "="]
    for title, at in [("whole lines", whole), ("cut lines", sorted(set(range(len(test))) - set(whole)))]:
        print(f"\n{title}")
        show({name: [a[i] for i in at] for name, a in got.items()}, [test[i] for i in at], least)
    texts = {fold(w["word"]) for w in LISTED}
    meant = [fold(r["query"] if r["meant"] == "=" else r["meant"]) in texts for r in test]
    for title, want in [("the wanted text is a listed word", True), ("the wanted text is not a listed word", False)]:
        at = [i for i, r in enumerate(test) if r["thing"] != "none" and meant[i] == want]
        print(f"\n{title}")
        show({name: [a[i] for i in at] for name, a in got.items()}, [test[i] for i in at], least)
    print("\nfalse alarms on lines that want no place, and lines only one of the two gets right")
    lst, ft = got[pair[0]], got[pair[1]]
    said = lambda ranked, name: place(ranked)[0] if place(ranked)[1] >= least[name] else None
    for i, row in enumerate(test):
        a, b = said(lst[i], pair[0]), said(ft[i], pair[1])
        if row["thing"] == "none":
            if a or b:
                print(f"  NONE  {row['country']} {row['language']:8} {row['query']:34} list {a}  fastText {b}  ({row['meant']})")
            continue
        right = [bool(x[i]) and x[i][0][0] in row["sold_at"].split("|") for x in (lst, ft)]
        mark = {(True, False): "LIST ", (False, True): "FASTT", (False, False): "BOTH-"}.get(tuple(right))
        if mark:
            print(f"  {mark} {row['country']} {row['language']:8} {row['query']:34} {row['thing']}: {row['sold_at']}  list {place(lst[i])[0]}  fastText {place(ft[i])[0]} {place(ft[i])[1]:.2f}")


if __name__ == "__main__":
    main()
