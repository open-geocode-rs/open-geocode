"""Keep only the listed phrases that people search maps with, and that led them to the kinds the list names.

    python3 attested.py SOUGHT.tsv POISS-FOLDER REAL-TRAIN.json OUT.tsv
    python3 attested.py POISS-FOLDER REAL-TRAIN.json                       # which words of og's other sources searches speak against

A phrase stays in a language when at least LEAST searches for a kind of place in the training part of POISS hold it as a run
of words, outside a longer phrase of the list, and at least SHARE of what answered them is of a kind the list names, one inside it or the one around it. A
language POISS has no searches in keeps no phrase, and og reads the words of OpenStreetMap's
mappers and of Organic Maps there.
"""
import json
import sys
from collections import Counter, defaultdict
from pathlib import Path

import pyarrow.parquet as pq

import student
from shared import fold
from teach import OG, PRESETS, searches

LEAST, SHARE = 3, 0.2


def named(steps, tags):
    """The presets a line's steps name; a kitchen or a diet no preset is for is served in restaurants."""
    words = [w.strip() for step in steps.split(">") for w in step.split("|")]
    return {p for w in words for p in (tags.get(w) or ["amenity/restaurant"] if "=" in w else [w])}


def held(words, phrases, longest):
    """The phrases in a text that lie in no longer one: a water park is no park."""
    runs = [(i, j) for i in range(len(words)) for j in range(i + 1, min(len(words), i + longest) + 1) if " ".join(words[i:j]) in phrases]
    return {" ".join(words[i:j]) for i, j in runs if not any(a <= i and j <= b and (a, b) != (i, j) for a, b in runs)}


def agree(p, q):
    return p == q or p.startswith(q + "/") or q.startswith(p + "/")


def main(listed, folder, real, out):
    head, *lines = Path(listed).read_text(encoding="utf-8").splitlines()
    rows = [line.split("\t") for line in lines]
    tags = defaultdict(set)
    for pid, _, _, said in json.loads((OG / "catalog/categories.json").read_text(encoding="utf-8"))["presets"]:
        for t in said:
            tags[t].add(pid)
    table = pq.read_table(Path(folder) / "train.parquet", columns=["query_text", "language", "intent_group"])
    asked = [(q.strip(), la) for q, la, i in zip(*(table[c].to_pylist() for c in table.column_names)) if i in ("Recommend", "Things-to-do")]
    answers = {t: {PRESETS[k]: s for k, s in share.items() if k < len(PRESETS)} for t, share, *_ in searches(real)}
    phrases = {fold(r[0]) for r in rows}
    longest = max(len(p.split()) for p in phrases)
    seen, found = Counter(), defaultdict(list)
    for text, language in asked:
        for p in held(fold(text).split(), phrases, longest):
            seen[p, language] += 1
            if text in answers:
                found[p, language].append(answers[text])
    kept, left = [], []
    for r in rows:
        at = fold(r[0]), r[1].split("-")[0]
        wanted, told = named(r[3], tags), found[at]
        share = sum(s for a in told for p, s in a.items() if any(agree(p, q) for q in wanted)) / max(1, len(told))
        (kept if len(told) >= LEAST and share >= SHARE else left).append((r, seen[at], round(share, 2)))
    Path(out).write_text("\n".join(["word\tlanguage\tcountry\tsteps\tsearches", *("\t".join([*r[:4], str(n)]) for r, n, _ in kept)]) + "\n", encoding="utf-8")
    print(f"{len(asked)} searches; {len(kept)} of {len(rows)} lines kept, by language {Counter(r[1] for r, *_ in kept).most_common(12)}")
    return kept, left


def denied(folder, real):
    """The words of map makers that people type for something else, by language, for `[sought.never]` of og's curation.toml."""
    sys.path.insert(0, str(OG / "catalog"))
    import catalog

    index = {p: i for i, p in enumerate(PRESETS)}
    words = catalog.map_words(index, catalog.load_snapshot("id-tagging-schema-words")["presets"], catalog.load_snapshot("organicmaps-types")["types"], {})
    table = pq.read_table(Path(folder) / "train.parquet", columns=["query_text", "language"])
    language = dict(zip((q.strip() for q in table["query_text"].to_pylist()), table["language"].to_pylist()))
    whole = defaultdict(list)
    for text, share, *_ in searches(real):
        whole[fold(student.plain(text)), language.get(text)].append({PRESETS[k]: s for k, s in share.items() if k < len(PRESETS)})
    never, right = defaultdict(list), 0
    for (word, lang), pids in sorted(words.items()):
        told = whole[fold(word), lang]
        if len(told) >= LEAST:
            if sum(s for a in told for p, s in a.items() if any(agree(p, q) for q in pids)) / len(told) < SHARE:
                never[lang].append(word)
            else:
                right += 1
    print(f"{len(words)} words of map makers; of those people typed {LEAST} times or more, {right} lead where people went and {sum(map(len, never.values()))} do not")
    for lang, ws in never.items():
        print(f"{lang} = {json.dumps(ws, ensure_ascii=False)}")


if __name__ == "__main__":
    main(*sys.argv[1:5]) if len(sys.argv) > 3 else denied(*sys.argv[1:3])
