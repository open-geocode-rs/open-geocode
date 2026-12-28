"""Check hand-written lines and append them to a data file.

The queries are typed by hand. This only saves writing the country and
language on every line: `@DE de` starts a block, and each line after it is
query, labels, kind, meant (`=` when the query is whole) and, when unsure, `n`.

    python3 put.py data/train/europe_west.tsv < lines.txt

Lines that fail a check are printed and left out; the rest are written.
"""
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
KINDS = {line.split("\t")[0] for line in (HERE / "data/kinds.tsv").read_text().splitlines()[1:]}
HEADER = "country\tlanguage\tquery\tlabels\tkind\tmeant\tsure"

out, bad, prefix = [], [], None
text = sys.stdin.read()
for number, line in enumerate(text.splitlines(), 1):
    if not line.strip():
        continue
    if line.startswith("@"):
        prefix = line[1:].split()
        if len(prefix) != 2:
            bad.append(f"{number}: block head {line!r}")
        continue
    before = len(bad)
    cells = line.split("\t")
    if len(cells) == 4:
        cells.append("y")
    if len(cells) != 5 or prefix is None:
        bad.append(f"{number}: {len(cells)} cells: {line!r}")
        continue
    query, labels, kind, meant, sure = cells
    words = query.split(" ")
    if labels != "-" and (len(words) != len(labels) or set(labels) - set("HUSLRPCO-")):
        bad.append(f"{number}: {len(words)} words, labels {labels}: {query!r}")
    if kind not in KINDS:
        bad.append(f"{number}: kind {kind}: {query!r}")
    if sure not in "yn" or not meant or query != query.strip():
        bad.append(f"{number}: sure or meant: {line!r}")
    if len(bad) == before:
        out.append("\t".join([*prefix, *cells]))
if bad:
    print("left out, write these again:\n" + "\n".join(bad))
path = Path(sys.argv[1])
fresh = not path.exists()
with path.open("a", encoding="utf-8") as file:
    if fresh:
        file.write(HEADER + "\n")
    file.write("\n".join(out) + "\n")
print(f"{path}: +{len(out)} lines, {sum(1 for _ in path.open()) - 1} in all")
