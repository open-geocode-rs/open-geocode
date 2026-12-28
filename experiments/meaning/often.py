"""The searches for a kind of place that people type often and og has in no list, each with the kinds of place that answered it.

    python3 often.py SOUGHT.tsv POISS-FOLDER REAL-TRAIN.json ANSWERS.parquet OUT.tsv

attested.py judges phrases somebody wrote down; this reads the searches themselves, so nothing common is missing because nobody
thought of it. Of the training part of POISS it takes each text asked for a kind of place at least LEAST times in one language,
without its "near me". Its kinds are the presets that at least SHARE of the answers are of. A preset counts for the one it is
inside too, and one with less than EQUAL of the first comes after it. It stands for itself only when it holds HALF of that one: restaurantes is any restaurant, though most of those that
answered were Spanish. Without a kind that SURE of the answers are of, the text means no one kind. A text that several listed
phrases make up is left to og, which reads them together, as is the plural of a listed phrase, and one that is the name of what
answered it is no kind. One is asked in at least TOWNS towns and by itself, and holds no word for a kitchen that its answers say
nothing of. POISS labels many Dutch searches as Afrikaans, Norwegian or Swahili, so what is asked in the Netherlands is Dutch.
"""
import functools
import json
import sys
import tomllib
from collections import Counter, defaultdict
from multiprocessing import Pool
from pathlib import Path

import pyarrow.parquet as pq

import student
from typed import NEAR, TOWNS as NAMED_TOWNS
from shared import fold
from teach import OG, PRESETS, searches

LEAST, SHARE, LONGEST, NAMED = 5, 0.2, 4, 0.2
SURE, TOGETHER, HALF, TOWNS, EQUAL = 0.35, 0.6, 0.5, 3, 0.6
INTENTS = "Recommend", "Things-to-do"
# Overture files blocks of flats and offices as historic sites, so an answer that is one says nothing.
UNSURE = {"historic"}
# What POISS answers with places for skating, one letter away.
UNLIKE = {"state park", "state parks"}
EATS = {"restaurant", "restaurante", "ristorante"}


def singulars(text, changes):
    """The text with each word read as itself or as the one its plural is of (`singulars` in src/categories.rs)."""
    read = [""]
    for word in text.split():
        longer = []
        for before in read:
            kept = f"{before} {word}".strip()
            longer += [kept[: len(kept) - len(many)] + one for one, many in changes if kept.endswith(many) and len(kept) > len(many)]
            longer.append(kept)
        read = longer
    return set(read) - {text}


def kinds_of(told):
    """The presets a text means, from the kinds of the places that answered each of its searches."""
    mean = Counter()
    for share in told:
        for p, v in share.items():
            for q in {p, p.rsplit("/", 1)[0] if p.count("/") > 1 else p}:
                mean[q] += v / len(told)
    for p in UNSURE:
        mean.pop(p, None)
    kept = {}
    for p, v in mean.most_common():
        inside = [q for q in mean if within(q, p) and mean[q] >= HALF * v]
        above = [q for q in mean if within(p, q) and mean[p] < HALF * mean[q]]
        if not inside and not above and v >= SHARE:
            kept[p] = v
    return kept


def listed(sought):
    """What og already reads as a kind, by language; "" holds the words of the map makers for every language."""
    said = defaultdict(set)
    for line in Path(sought).read_text(encoding="utf-8").splitlines()[1:]:
        word, language, *_ = line.split("\t")
        said[language.split("-")[0]].add(fold(word))
    catalog = json.loads((OG / "catalog/categories.json").read_text(encoding="utf-8"))

    def words(x):
        if isinstance(x, str):
            said[""].add(fold(x))
        elif isinstance(x, dict):
            for k, v in x.items():
                said[""].add(fold(k))
                words(v)
        elif isinstance(x, list):
            for v in x:
                words(v)

    words(catalog["names"])
    return said


def made_of(words, known, changes):
    """Whether listed phrases side by side make up the whole text: Korean and barbecue restaurants."""
    is_known = functools.lru_cache(None)(lambda text: text in known or bool(singulars(text, changes) & known))
    ends = {0}
    for j in range(1, len(words) + 1):
        if any(i in ends and is_known(" ".join(words[i:j])) for i in range(j)):
            ends.add(j)
    return len(words) in ends


def kitchens(catalog):
    """The words that ask for food of one kitchen, dish or diet."""
    kinds = [c for _, c, *_ in catalog["presets"]] + [c for c, _ in catalog["kinds"]]
    narrow = {i for i, c in enumerate(kinds) if c.startswith(("cuisine ", "diet:"))}
    return {fold(w) for w, senses in catalog["sought"].items() if any(i in narrow for _, _, steps in senses for step in steps for i in step)}


def runs(words):
    return {" ".join(words[i:j]) for i in range(len(words)) for j in range(i + 1, len(words) + 1)}


def within(p, q):
    return p != q and p.startswith(q + "/")


def main(sought, folder, real, answers, out):
    said = listed(sought)
    catalog = json.loads((OG / "catalog/categories.json").read_text(encoding="utf-8"))
    endings = catalog.get("endings", {})
    foods = kitchens(catalog)
    never = {(la, fold(w)) for la, ws in tomllib.loads((OG / "catalog/curation.toml").read_text(encoding="utf-8"))["sought"]["never"]["words"].items() for w in ws}
    of = {r["asked"]: r["name"] or "" for r in pq.read_table(answers, columns=["asked", "name"]).to_pylist()}
    share_of = {t: {PRESETS[k]: s for k, s in share.items() if k < len(PRESETS)} for t, share, *_ in searches(real)}
    table = pq.read_table(Path(folder) / "train.parquet", columns=["query_text", "language", "intent_group", "relevant_candidates", "query_country", "user_geolocation"])
    texts = {t for t, i in zip(table["query_text"].to_pylist(), table["intent_group"].to_pylist()) if t and i in INTENTS}
    with Pool(4) as pool:
        plain = dict(zip(texts, pool.map(student.plain, texts, 500)))
    asked, shares, names = Counter(), defaultdict(list), defaultdict(Counter)
    spelt, whole, alone, towns = defaultdict(Counter), defaultdict(Counter), Counter(), defaultdict(set)
    for text, language, intent, found, country, point in zip(*(table[c].to_pylist() for c in table.column_names)):
        if intent not in INTENTS or not text:
            continue
        at = fold(plain[text]), "nl" if country == "NL" and language != "en" else language
        whole[at][fold(text)] += 1
        alone[at] += " ".join(NEAR.sub(" ", text).split()).casefold() == plain[text].casefold()
        towns[at].add((round(point["lat"]), round(point["lng"])))
        asked[at] += 1
        spelt[at][plain[text]] += 1
        if text.strip() in share_of:
            shares[at].append(share_of[text.strip()])
        names[at].update(of.get(a, "") for a in (found or [])[:5])
    lines, why, unsure = [], Counter(), []
    for (text, language), n in sorted(asked.items(), key=lambda x: (-x[1], x[0])):
        words = text.split()
        if n < LEAST or len(text) < 3 or text in UNLIKE:
            continue
        known = said[language] | said[""]
        if text in known or whole[text, language].most_common(1)[0][0] in known:
            why["listed already"] += 1
        elif (language, text) in never:
            why["never a kind"] += 1
        elif alone[text, language] < LEAST or len(towns[text, language]) < TOWNS:
            why["not asked by itself, or in few towns"] += 1
        elif runs(words) & NAMED_TOWNS - known:
            why["a town in it"] += 1
        elif runs(words) & foods:
            why["a kitchen, which og reads"] += 1
        elif singulars(text, endings.get(language, ())) & known:
            why["the plural of a listed one"] += 1
        elif len(words) > LONGEST:
            why["longer than four words"] += 1
        elif len(words) > 1 and made_of(words, known, endings.get(language, ())):
            why["made of listed phrases"] += 1
        elif sum(n for name, n in names[text, language].items() if fold(name) == text) >= NAMED * sum(names[text, language].values()):
            why["a name"] += 1
        else:
            told = shares[text, language]
            kinds = kinds_of(told)
            if len(told) < LEAST or not kinds or max(kinds.values()) < SURE or sum(kinds.values()) < TOGETHER:
                why["answered by no one kind"] += 1
                unsure.append((n, language, text, {k: round(v, 2) for k, v in list(kinds.items())[:3]}))
                continue
            if set(kinds) == {"amenity/restaurant"} and any(singulars(run, endings.get(language, ())) & EATS or run in EATS for run in runs(words)):
                why["a restaurant with more words, which og reads"] += 1
                continue
            why["added"] += 1
            lines.append((" > ".join(filter(None, ("|".join(p for p, v in kinds.items() if (v >= EQUAL * max(kinds.values())) == first) for first in (True, False)))), spelt[text, language].most_common(1)[0][0], language, n, round(max(kinds.values()), 2)))
    Path(out).write_text("word\tlanguage\tcountry\tsteps\tsearches\n" + "".join(f"{w}\t{la}\t\t{k}\t{n}\n" for k, w, la, n, _ in sorted(lines, key=lambda r: (r[1], r[2]))), encoding="utf-8")
    print(dict(why), sum(r[3] for r in lines), "searches", Counter(r[2] for r in lines).most_common())
    print(*unsure[:40], sep="\n")
    return lines


if __name__ == "__main__":
    for kinds, word, language, n, sure in main(*sys.argv[1:6])[: int(sys.argv[6]) if len(sys.argv) > 6 else 0]:
        print(f"{n:5} {language} {word} = {kinds} ({sure})")
