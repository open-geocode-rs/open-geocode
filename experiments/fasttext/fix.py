"""Replace single training lines with ones rewritten by hand.

Stdin, tab-separated: country, old query, then query, labels, kind, meant, sure of
the new line (`DELETE` alone drops the old one). The language stays as it was.
"""
import sys
from pathlib import Path

files = {p: p.read_text(encoding="utf-8").split("\n") for p in (Path(__file__).resolve().parent / "data/train").glob("*.tsv")}
for text in sys.stdin.read().splitlines():
    country, old, *new = text.split("\t")
    hits = [(p, i) for p, lines in files.items() for i, line in enumerate(lines) if line.split("\t")[::2][:2] == [country, old]]
    if len(hits) != 1 or new != ["DELETE"] and len(new) not in (4, 5):
        print(f"not done, {len(hits)} lines match: {text!r}")
        continue
    path, at = hits[0]
    if new == ["DELETE"]:
        del files[path][at]
        continue
    language = files[path][at].split("\t")[1]
    files[path][at] = "\t".join([country, language, *new, *["y"][: 5 - len(new)]])
for path, lines in files.items():
    path.write_text("\n".join(lines), encoding="utf-8")
