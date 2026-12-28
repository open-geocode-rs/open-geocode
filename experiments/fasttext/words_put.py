"""Add hand-written words to data/words.tsv. Only the kind, language and country columns
are filled in from the heads; every word is one typed below its head.

    @de *            language, then country or *
    train_station    bahnhof, hbf {short form}, bhf

`{...}` after a word is its note; `{?}` marks a word its writer is not sure of.
"""
import re
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
kinds = {line.split("\t")[0] for line in (HERE / "data/kinds.tsv").read_text(encoding="utf-8").splitlines()[1:]}
out = HERE / "data/words.tsv"
if not out.exists():
    out.write_text("kind\tlanguage\tcountry\tword\tnote\n", encoding="utf-8")
seen = {tuple(line.split("\t")[:4]) for line in out.read_text(encoding="utf-8").splitlines()}
added = again = 0
with out.open("a", encoding="utf-8") as file:
    for number, line in enumerate(sys.stdin.read().splitlines(), 1):
        if not line.strip():
            continue
        if line.startswith("@"):
            language, country = line[1:].split()
            continue
        kind, _, words = line.partition("\t")
        if kind not in kinds or not words.strip():
            print(f"left out, write again: {number}: {line!r}")
            continue
        for word in words.split(", "):
            word, note = re.fullmatch(r"\s*(.*?)\s*(?:\{(.*)\})?\s*", word).groups()
            key = (kind, language, country, word)
            if key in seen:
                again += 1
                continue
            seen.add(key)
            file.write("\t".join([*key, note or ""]) + "\n")
            added += 1
print(f"+{added} words, {again} were there already, {len(seen) - 1} in all")
