"""Keep the words that stand beside what a search is for only where real searches have them, for og's catalog/asides.tsv.

    python3 asides.py POISS-FOLDER OUT.tsv

A word of asides.txt stays when at least three searches of the training part of POISS begin or end with it and hold something else.
Where two in five of those searches ask about a place they name (Detail: opening hours, reviews), it says `about` and not `how`.
Dutch searches are often taken for Afrikaans, Estonian or another small language, so all of those count as Dutch.
"""
import sys
from collections import Counter
from pathlib import Path

import pyarrow.parquet as pq

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "fasttext"))
from shared import fold

LEAST, ABOUT = 3, 0.4
LANGUAGES = ("en", "de", "fr", "es", "pt", "it", "nl")


def main(folder, out):
    table = pq.read_table(Path(folder) / "train.parquet", columns=["query_text", "language", "intent_group"])
    ends, about = Counter(), Counter()
    for text, language, intent in zip(*(table[c].to_pylist() for c in table.column_names)):
        words, language = fold(text).split(), language if language in LANGUAGES else "nl"
        for n in range(1, min(6, len(words))):
            beside = {(language, " ".join(p)) for p in (words[:n], words[-n:])}
            ends.update(beside)
            about.update(beside if intent == "Detail" else ())
    lines, left = ["phrase\tlanguage\tsays\tsearches"], Counter()
    for line in open(Path(__file__).with_name("asides.txt"), encoding="utf-8"):
        if line[0] != "#":
            says, language, phrase = line.rstrip("\n").split("\t")
            at = language, " ".join(fold(phrase).split())
            n = ends[at]
            if n >= LEAST:
                says = "about" if says == "how" and about[at] >= ABOUT * n else says
                lines.append(f"{phrase}\t{language}\t{says}\t{n}")
            left[language, n >= LEAST] += 1
    Path(out).write_text("\n".join([lines[0], *sorted(lines[1:])]) + "\n", encoding="utf-8")
    print({language: f"{left[language, True]} of {left[language, True] + left[language, False]}" for language in LANGUAGES})


if __name__ == "__main__":
    main(*sys.argv[1:3])
