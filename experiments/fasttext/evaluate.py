"""Compare fastText with a plain word list, the nearest entry by trigrams, and og.

    FASTTEXT=/path/to/fasttext python3 evaluate.py MODELS            # the frozen test set, once the settings stand
    ... evaluate.py MODELS --slices                                  # the same table on slices of the training set
    ... evaluate.py MODELS --og nl=127.0.0.1:19830 lu=... dc=...     # what running og servers answer

MODELS is the folder train.py wrote. Thresholds always come from slices of the training set.
"""
import json
import random
import statistics
import subprocess
import sys
import time
import urllib.parse
import urllib.request
import zlib
from collections import defaultdict
from pathlib import Path

import shared
from shared import NOT_KINDS, FastText, Lookup, Trigrams, cosine, fold, place, read, script, slice_of, training
from train import KINDS, fit, lines, threshold

PARTS = 5
# test_things.tsv and test_needs.tsv were frozen before og kept these unnamed kinds; they count beside the older ones.
NEWER = {"amenity/bank": ["amenity/atm"], "amenity/post_office": ["amenity/post_box"], "shop/bicycle": ["amenity/bicycle_repair_station"],
         "tourism/picnic_site": ["amenity/bbq", "leisure/picnic_table"], "amenity/recycling_centre": ["amenity/recycling"],
         "man_made/water_tap": ["amenity/drinking_water"]}
LANDS = {"nl": "NL", "lu": "LU", "dc": "US", "vt": "US", "dk": "DK"}


def entries(rows, words):
    out = [(w["word"], w["kind"]) for w in words]
    for row in rows:
        out.append((row["query"], row["kind"]))
        if row["meant"] != "=":
            out.append((row["meant"], row["kind"]))
    return out


def both(listed, learned, trust):
    """The word list where it explains enough of the query, else fastText on the list's scale."""
    enough, sure = trust
    return [a if place(a)[1] >= enough else [(kind, score * enough / sure) for kind, score in b] for a, b in zip(listed, learned)]


def left_over(row):
    """The words that are neither town, street nor number: what a faultless parser would hand on."""
    split = row["query"].split(" ")
    if row["labels"] == "-" or len(split) != len(row["labels"]):
        return row["query"]
    return " ".join(word for word, label in zip(split, row["labels"]) if label in "O-")


def rankings(rows, words, queries, model):
    whole, starts = Lookup(words, False), Lookup(words, True)
    near = Trigrams(entries(rows, words))
    out = {
        "word list, whole words": [whole.rank(q) for q in queries],
        "word list, also beginnings": [starts.rank(q) for q in queries],
        "nearest by trigrams": [near.rank(q) for q in queries],
        "fastText": FastText(model).rank_all(queries),
    }
    return out


def sliced(rows, words, out, text):
    """Every rival's answer to every training line, learned without the line's own slice."""
    answers, held = defaultdict(list), []
    for part in range(PARTS):
        kept = [r for r in rows if slice_of(r, PARTS) != part]
        test = [r for r in rows if slice_of(r, PARTS) == part]
        model, _ = fit("supervised", "slice", lines(kept, words), out, KINDS)
        for name, ranked in rankings(kept, words, [text(r) for r in test], model).items():
            answers[name] += ranked
        held += test
    return answers, held


def right_answers(row):
    """What counts as right for a line of test.tsv, test_things.tsv or test_needs.tsv; empty where no place should be offered."""
    if "thing" in row:
        places = row["sold_at"].split("|")
        return set() if row["thing"] == "none" else {row["thing"], *places, *(new for old in places for new in NEWER.get(old, []))}
    return set() if row["kind"] in NOT_KINDS else {row["kind"]}


def measure(ranked, rights, least):
    """Counts for ranked answers [(answer, score), ...] a line, against the right answers a line."""
    good = [i for i, right in enumerate(rights) if right]
    said = [place(r)[0] if place(r)[1] >= least else None for r in ranked]
    return {
        "lines": len(good),
        "right at 1": sum(bool(ranked[i]) and ranked[i][0][0] in rights[i] for i in good),
        "right within 3": sum(any(answer in rights[i] for answer, _ in ranked[i][:3]) for i in good),
        "above the threshold, right": sum(said[i] in rights[i] for i in good),
        "above the threshold, wrong": sum(said[i] is not None and said[i] not in rights[i] for i in good),
        "silent": sum(said[i] is None for i in good),
        "lines without an answer": len(rights) - len(good),
        "false alarms": sum(said[i] is not None for i, right in enumerate(rights) if not right),
    }


def score_answers(name, predictions, least=0.0):
    """Score any model on "test.tsv", "test_things.tsv", "test_needs.tsv" or "test_similar.tsv"; returns a dict of counts.

    predictions: (query, ranked answers) pairs. In file order, or in any order if no query comes twice.
    Ranked answers: best first, each an answer or (answer, score). An answer is a kind of data/kinds.tsv
    for test.tsv, and a preset id or the name of the thing for test_things.tsv and test_needs.tsv. "none", None, any kind that
    is not a place, an empty list and a score below `least` all mean that the model offers no place.
    For test_similar.tsv every "query" is a word of a pair; two words match when their best answers agree.
    """
    rows = read(name)
    scored = [(q, [a if isinstance(a, tuple) else (a or "none", 1.0) for a in ranked]) for q, ranked in predictions]
    by_query = dict(scored)
    if name == "test_similar.tsv":
        top = {q: place(r)[0] if place(r)[1] >= least else None for q, r in by_query.items()}
        pairs = [(row["match"] == "y", top[row["anchor"]] is not None and top[row["anchor"]] == top[row["candidate"]]) for row in rows]
        return {"true pairs": sum(t for t, _ in pairs), "found": sum(t and s for t, s in pairs),
                "false pairs": sum(not t for t, _ in pairs), "wrongly matched": sum(s and not t for t, s in pairs)}
    if [q for q, _ in scored] == [row["query"] for row in rows]:
        ranked = [r for _, r in scored]
    elif len(by_query) == len(scored):
        ranked = [by_query[row["query"]] for row in rows]
    else:
        raise ValueError("a query comes twice, so the answers must stand in file order")
    counts = measure(ranked, [right_answers(row) for row in rows], least)
    if name in ("test_things.tsv", "test_needs.tsv"):
        counts["best place at 1"] = sum(bool(r) and r[0][0] in (row["thing"], row["sold_at"].split("|")[0]) for r, row in zip(ranked, rows) if row["thing"] != "none")
    return counts


def table(answers, rows, least):
    rights = [right_answers(row) for row in rows]
    print(f"{sum(map(bool, rights))} lines with an answer, {rights.count(set())} without one")
    print(f"{'':28} {'right at 1':>16} {'at 3':>16} | above the threshold: {'right':>13} {'wrong':>12} {'silent':>12} {'false alarms':>13}")
    for name, ranked in answers.items():
        got = measure(ranked, rights, least[name])
        cell = lambda key, of="lines": f"{got[key]:5} {got[key] / max(1, got[of]):6.1%}"
        print(f"{name:28} {cell('right at 1')}    {cell('right within 3')}    | {least[name]:5.2f} {'':14}"
              f"{cell('above the threshold, right')} {cell('above the threshold, wrong')} {cell('silent')} {cell('false alarms', 'lines without an answer')}")


def split(answers, rows, by, title, least):
    groups = defaultdict(list)
    for i, row in enumerate(rows):
        if row["kind"] not in NOT_KINDS:
            groups[by(row)].append(i)
    print(f"\nright at 1 (and right above the threshold), {title}")
    print(f"{'':26} {'lines':>5}  " + "  ".join(f"{name[:24]:>24}" for name in answers))
    for group, at in sorted(groups.items(), key=lambda x: -len(x[1])):
        cells = []
        for name, ranked in answers.items():
            first = sum(bool(ranked[i]) and ranked[i][0][0] == rows[i]["kind"] for i in at)
            sure = sum(place(ranked[i])[0] == rows[i]["kind"] and place(ranked[i])[1] >= least[name] for i in at)
            cells.append(f"{first:5} {first / len(at):4.0%} ({sure:4} {sure / len(at):4.0%})")
        print(f"{str(group):26} {len(at):5}  " + "  ".join(f"{c:>24}" for c in cells))


def auc(scores):
    good, bad = [s for s, y in scores if y], [s for s, y in scores if not y]
    return sum((g > b) + (g == b) / 2 for g in good for b in bad) / len(good) / len(bad)


def similar(models, words, rows):
    pairs = read("test_similar.tsv")
    asked = {fold(p["candidate"]) for p in pairs}
    texts = sorted({t for p in pairs for t in (p["anchor"], p["candidate"])})
    truth = [p["match"] == "y" for p in pairs]
    print(f"\nsimilar words: {len(pairs)} pairs, {sum(truth)} mean the same kind")
    print("chance that a true pair scores above a false one (0.5 is guessing); then: kind given to the candidate is the anchor's")
    kept = [w for w in words if fold(w["word"]) not in asked]

    def report(name, scores, same=None):
        text = f"  {name:58} {auc(list(zip(scores, truth))):.2f}"
        if same is not None:
            right = sum(a == b for a, b in zip(same, truth))
            text += f"   {sum(a and b for a, b in zip(same, truth)):3} of {sum(truth)} true pairs, {sum(a and not b for a, b in zip(same, truth)):2} of {len(truth) - sum(truth)} false ones, {right} of {len(pairs)} right"
        print(text)

    grams = {t: Trigrams.cut(fold(t)) for t in texts}
    report("shared trigrams, no training", [len(grams[p["anchor"]] & grams[p["candidate"]]) / len(grams[p["anchor"]] | grams[p["candidate"]]) for p in pairs])
    for label, names in [("having seen the words", ("words", "kinds")), ("never having seen them", ("words-unasked", "kinds-unasked"))]:
        for name, kind in zip(names, ("word vectors", "classifier")):
            model = FastText(models / f"{name}.bin")
            vectors = dict(zip(texts, model.vectors(texts)))
            scores = [cosine(vectors[p["anchor"]], vectors[p["candidate"]]) for p in pairs]
            same = None
            if kind == "classifier":
                top = {t: r[0][0] for t, r in zip(texts, model.rank_all(texts))}
                same = [top[p["anchor"]] == top[p["candidate"]] for p in pairs]
            report(f"fastText {kind}, {label}", scores, same)
    for label, listed in [("with the words", words), ("without them", kept)]:
        look = Lookup(listed, True)
        top = {t: place(look.rank(t))[0] for t in texts}
        same = [top[p["anchor"]] is not None and top[p["anchor"]] == top[p["candidate"]] for p in pairs]
        report(f"word list {label}", [float(s) for s in same], same)
        near = Trigrams([(w["word"], w["kind"]) for w in listed])
        top = {t: place(near.rank(t))[0] for t in texts}
        same = [top[p["anchor"]] is not None and top[p["anchor"]] == top[p["candidate"]] for p in pairs]
        report(f"nearest listed word by trigrams, {label}", [float(s) for s in same], same)
    print("\nnearest listed words (language), by word vectors | by classifier vectors")
    # One spelling once; the languages it stands in follow it.
    names = defaultdict(list)
    for w in words:
        names[w["word"]].append((w["language"], w["kind"]))
    listed = sorted(names)
    space = {n: FastText(models / f"{n}.bin").vectors(listed) for n in ("words", "kinds", "words-unasked", "kinds-unasked")}
    for query in ["central station", "hauptbahnhof", "gare centrale", "estação central", "вокзал", "駅", "pharmacy", "eczane", "bensinstasjon", "вокзл"]:
        for name, label in (("words", "vectors"), ("kinds", "classifier"), ("words-unasked", "vectors, never seen"), ("kinds-unasked", "classifier, never seen")):
            if "unasked" in name and fold(query) not in asked:
                continue
            [own] = FastText(models / f"{name}.bin").vectors([query])
            near = sorted(((cosine(own, v), w) for v, w in zip(space[name], listed) if fold(w) != fold(query)), reverse=True)[:8]
            print(f"  {query:16} {label:22} " + ", ".join(f"{w} ({names[w][0][0]}, {names[w][0][1]}) {s:.2f}" for s, w in near))


def catalog(models, words, rows, least):
    """Words from og's own catalog (translated by iD's volunteers) that my lists and queries lack."""
    path = shared.HERE.parent.parent / "catalog/categories.json"
    data = json.loads(path.read_text(encoding="utf-8"))
    presets = {}
    for row in read("kinds.tsv"):
        for i, (key, *_) in enumerate(data["presets"]):
            if key == row["og preset"]:
                presets[i] = row["kind"]
    mine = {fold(w["word"]) for w in words}
    mine |= {fold(t) for r in rows for t in (r["query"], r["meant"])}
    tongues = {w["language"].split("-")[0] for w in words} | {r["language"].split("-")[0] for r in rows}
    lookup, near = Lookup(words, True), Trigrams(entries(rows, words))
    items = []
    for i, titles in enumerate(data["titles"]):
        for language, title in titles.items():
            if i in presets and fold(title) not in mine:
                items.append((title, language.split("-")[0].split("@")[0], presets[i]))
    items = sorted(set(items))
    print(f"\nindependent test: {len(items)} preset titles in og's catalog that stand nowhere in my files")
    texts = [t for t, *_ in items]
    answers = {"word list, also beginnings": [lookup.rank(t) for t in texts], "nearest by trigrams": [near.rank(t) for t in texts],
               "fastText": FastText(models / "kinds.bin").rank_all(texts)}
    for label, known in (("language in my files", True), ("language I never wrote", False)):
        at = [i for i, item in enumerate(items) if (item[1] in tongues) == known]
        for name, ranked in answers.items():
            first = sum(bool(ranked[i]) and ranked[i][0][0] == items[i][2] for i in at)
            sure = sum(place(ranked[i])[0] == items[i][2] and place(ranked[i])[1] >= least[name] for i in at)
            wrong = sum(place(ranked[i])[0] not in (None, items[i][2]) and place(ranked[i])[1] >= least[name] for i in at)
            print(f"  {label:24} {name:28} right at 1 {first:4} of {len(at)} ({first / len(at):.0%}); above the threshold {sure} right, {wrong} wrong")
    ranked = answers["fastText"]
    unseen = [i for i, item in enumerate(items) if item[1] not in tongues]
    random.Random(1).shuffle(unseen)
    for i in unseen[:14]:
        print(f"    {items[i][1]:4} {items[i][0]:30} is {items[i][2]:14} fastText says {ranked[i][0][0]} {ranked[i][0][1]:.2f}")


KIND_OF = {row["og preset"].split("/", 1)[-1] if "/" in row["og preset"] else "": row["kind"] for row in read("kinds.tsv")}


def og_kind(place_of):
    """My kind for an og category such as amenity:pharmacy; None for an address, street or area."""
    category = place_of.get("category")
    if not category:
        return None
    key, _, value = category.partition(":")
    fixed = {"public_transport:station": "train_station", "railway:halt": "train_station", "railway:subway_entrance": "metro_station",
             "amenity:doctors": "clinic", "amenity:atm": "atm", "amenity:toilets": "toilets", "leisure:marina": "ferry",
             "shop:tyres": "car_repair", "amenity:townhall": "government", "amenity:courthouse": "government", "amenity:hospital": "hospital",
             "amenity:pub": "bar", "amenity:nightclub": "bar", "tourism:hostel": "guest_house", "tourism:gallery": "museum",
             "leisure:swimming_pool": "gym", "leisure:sports_centre": "gym", "amenity:bureau_de_change": "exchange",
             "amenity:college": "university", "historic:fort": "castle", "shop:department_store": "mall", "natural:beach": "beach",
             "tourism:camp_site": "guest_house", "leisure:garden": "park", "leisure:playground": "park", "leisure:nature_reserve": "park",
             "office:government": "government", "office:diplomatic": "embassy", "shop:beauty": "hairdresser", "shop:pastry": "bakery"}
    if category in fixed:
        return fixed[category]
    if category == "amenity:place_of_worship":
        return "worship"
    if value in KIND_OF:
        return KIND_OF[value]
    return "shop" if key == "shop" else "attraction" if key in ("tourism", "historic") else category


def ask(server, query, focus=None):
    options = {"q": query, "limit": 3, **({"focus": focus} if focus else {})}
    with urllib.request.urlopen(f"http://{server}/autocomplete?{urllib.parse.urlencode(options)}", timeout=20) as answer:
        return [feature["properties"] for feature in json.load(answer)["features"]]


def og(servers, focuses, towns, rows, answers, least):
    print("\nog's own answers, /autocomplete with the caller standing in the Pack's biggest town")
    for name, server in servers.items():
        mine = [i for i, r in enumerate(rows) if r["country"] == LANDS[name] and (name not in towns or towns[name](r))]
        counts = defaultdict(int)
        for i in mine:
            row = rows[i]
            hits = ask(server, row["query"], focuses[name])
            got = [og_kind(h) for h in hits]
            worship = {"mosque", "church", "temple"}
            fits = [g == row["kind"] or g == "worship" and row["kind"] in worship for g in got]
            wants = row["kind"] not in NOT_KINDS
            counts["kind lines" if wants else "other lines"] += 1
            if wants:
                counts["og right at 1"] += bool(fits[:1] and fits[0])
                counts["og right at 3"] += any(fits)
            else:
                counts["og gives a place of a kind"] += bool(got and got[0])
            said = {k: place(answers[k][i]) for k in ("fastText", "word list, also beginnings")}
            shown = {k: v[0] if v[1] >= least[k] else "-" for k, v in said.items()}
            if wants:
                counts["fastText right"] += shown["fastText"] == row["kind"]
                counts["list right"] += shown["word list, also beginnings"] == row["kind"]
            first = f"{got[0] or hits[0]['layer']}: {hits[0].get('name')}" if hits else "nothing"
            print(f"  {name} {row['query']:28} {row['kind']:14} og {first:44} list {shown['word list, also beginnings']:14} fastText {shown['fastText']}")
        print("  ", name, dict(counts))


def speed(models, words, rows, queries):
    print("\nsize and speed")
    look = Lookup(words, True)
    start = time.perf_counter()
    for q in queries:
        look.rank(q)
    print(f"  word list in Python {(time.perf_counter() - start) / len(queries) * 1e6:.0f} us a query")
    listed = "\n".join(f"{fold(w['word'])}\t{w['kind']}" for w in words).encode()
    print(f"  word list as text {len(listed) / 1e6:.2f} MB, deflated {len(zlib.compress(listed, 9)) / 1e6:.2f} MB")
    near = Trigrams(entries(rows, words))
    start = time.perf_counter()
    for q in queries[:300]:
        near.rank(q)
    print(f"  trigrams in Python {(time.perf_counter() - start) / 300 * 1e6:.0f} us a query")
    for name in ("kinds.bin", "kinds.ftz"):
        times = []
        for copies in (1, 60):
            text = "".join(fold(q) + "\n" for q in queries) * copies
            start = time.perf_counter()
            subprocess.run([shared.FASTTEXT, "predict-prob", str(models / name), "-", "3"], input=text, capture_output=True, text=True, check=True)
            times.append(time.perf_counter() - start)
        each = (times[1] - times[0]) / (59 * len(queries))
        print(f"  {name} {(models / name).stat().st_size / 1e6:.2f} MB, load {times[0] - each * len(queries):.2f} s, {each * 1e6:.1f} us a query on one thread")


def learned(rows, words, models, text):
    answers, held = sliced(rows, words, models, text)
    least = {name: threshold(ranked, held) for name, ranked in answers.items()}
    # The mix shares the allowed false kinds: half for the list, half for fastText where the list is silent.
    listed, model = answers["word list, also beginnings"], answers["fastText"]
    enough = threshold(listed, held, 0.025)
    quiet = [[] if place(a)[1] >= enough else b for a, b in zip(listed, model)]
    trust = enough, threshold(quiet, held, 0.025)
    answers["list first, then fastText"] = both(listed, model, trust)
    least["list first, then fastText"] = enough
    return answers, held, least, trust


def main():
    models = Path(sys.argv[1])
    rows, words = training(), read("words.tsv")
    held_answers, held, least, trust = learned(rows, words, models, lambda r: r["query"])
    print("slices of the training set, each line judged by models that never saw it")
    table(held_answers, held, least)
    other_answers, _, other_least, other_trust = learned(rows, words, models, left_over)
    print("\nthe same, given only the words that are no town, street or number (right labels from the hand-written file)")
    table(other_answers, held, other_least)
    if "--slices" in sys.argv:
        return
    test = read("test.tsv")
    queries = [r["query"] for r in test]
    answers = rankings(rows, words, queries, models / "kinds.bin")
    answers["fastText, quantised"] = FastText(models / "kinds.ftz").rank_all(queries)
    least["fastText, quantised"] = least["fastText"]
    answers["list first, then fastText"] = both(answers["word list, also beginnings"], answers["fastText"], trust)
    print("\nthe frozen test set")
    table(answers, test, least)
    others = rankings(rows, words, [left_over(r) for r in test], models / "kinds.bin")
    others["list first, then fastText"] = both(others["word list, also beginnings"], others["fastText"], other_trust)
    print("\nthe frozen test set, given only the words that are no town, street or number")
    table(others, test, other_least)
    split(answers, test, lambda r: "whole" if r["meant"] == "=" else "partial", "by how much was typed", least)
    split(answers, test, lambda r: script(r["query"]), "by script", least)
    seen = defaultdict(int)
    for r in rows:
        seen[r["language"]] += 1
    split(answers, test, lambda r: "100 or more" if seen[r["language"]] >= 100 else "20 to 99" if seen[r["language"]] >= 20 else "1 to 19" if seen[r["language"]] else "none", "by training queries in the line's language", least)
    listed = {fold(w["word"]) for w in words}
    split(answers, test, lambda r: "the query is a listed word" if fold(r["query"]) in listed else "it is not", "by whether the word list holds the query itself", least)
    split(answers, test, lambda r: "sure" if r["sure"] == "y" else "unsure", "by whether its writer was sure", least)
    print("\nfalse kinds on the lines without one")
    groups = defaultdict(list)
    for i, r in enumerate(test):
        if r["kind"] in NOT_KINDS:
            groups[r["kind"]].append(i)
    for group, at in groups.items():
        print(f"  {group:12} {len(at):4}  " + "  ".join(f"{name[:24]} {sum(place(ranked[i])[1] >= least[name] for i in at)}" for name, ranked in answers.items()))
    ft, look = answers["fastText"], answers["word list, also beginnings"]
    kinds = [i for i, r in enumerate(test) if r["kind"] not in NOT_KINDS]
    right = lambda name, i: place(answers[name][i])[0] == test[i]["kind"] and place(answers[name][i])[1] >= least[name]
    show = lambda i: f"    {test[i]['country']} {test[i]['language']:7} {test[i]['query']:32} is {test[i]['kind']:14} list {str(place(look[i])[0]):14} {place(look[i])[1]:.2f}  fastText {ft[i][0][0]:14} {ft[i][0][1]:.2f}"
    for title, chosen in [
        ("fastText right, word list not", [i for i in kinds if right("fastText", i) and not right("word list, also beginnings", i)]),
        ("word list right, fastText not", [i for i in kinds if not right("fastText", i) and right("word list, also beginnings", i)]),
        ("neither", [i for i in kinds if not right("fastText", i) and not right("word list, also beginnings", i)]),
        ("fastText false kinds", [i for i, r in enumerate(test) if r["kind"] in NOT_KINDS and place(ft[i])[1] >= least["fastText"]]),
    ]:
        print(f"\n{title}: {len(chosen)}")
        random.Random(2).shuffle(chosen)
        print("\n".join(show(i) for i in chosen[:25]))
    similar(models, words, rows)
    catalog(models, words, rows, least)
    speed(models, words, rows, queries)
    if "--og" in sys.argv:
        servers = dict(a.split("=") for a in sys.argv[sys.argv.index("--og") + 1 :])
        focuses = {"nl": "4.9,52.37", "lu": "6.13,49.61", "dc": "-77.03,38.9", "vt": "-73.21,44.48", "dk": "12.57,55.68"}
        near = lambda *names: lambda r: any(n in fold(r["query"] + " " + r["meant"]) for n in names) or "L" not in r["labels"]
        towns = {"dc": near("washington", "dc"), "vt": near("vermont", "burlington")}
        og(servers, focuses, towns, test, answers, least)


if __name__ == "__main__":
    main()
