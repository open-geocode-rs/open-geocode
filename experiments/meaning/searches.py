"""Real searches (POISS, Maritan et al., EMNLP 2026, Apache-2.0) with the kinds of place that answered them.

    python3 searches.py FOLDER      # holds test.parquet, train.parquet, kinds.parquet; writes real-train.json, real-test.json

A search's target is the share of each Overture category among its five best answers. A test search whose
folded text stands in the training part is dropped, so nothing is graded on a text that was taught.
"""
import json
import sys
from collections import Counter, defaultdict
from pathlib import Path

import pyarrow.parquet as pq

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "fasttext"))
from shared import fold

COMMON = 40


def main():
    folder = Path(sys.argv[1])
    kind = {}
    t = pq.read_table(folder / "kinds.parquet", columns=["asked", "primary"])
    for asked, primary in zip(t["asked"].to_pylist(), t["primary"].to_pylist()):
        if primary:
            kind[asked] = primary
    parts = {}
    for part in ("train", "test"):
        t = pq.read_table(folder / f"{part}.parquet", columns=["query_text", "language", "query_country", "intent_group", "relevant_candidates"])
        got = defaultdict(lambda: [Counter(), None])
        for r in t.to_pylist():
            found = [kind[c] for c in (r["relevant_candidates"] or [])[:5] if c in kind]
            if len(found) < 2:
                continue
            slot = got[r["query_text"].strip()]
            slot[0].update(found)
            slot[1] = (r["language"], r["query_country"], r["intent_group"])
        parts[part] = got
    seen = Counter()
    for counts, _ in parts["train"].values():
        seen.update(counts.keys())
    names = sorted(c for c, n in seen.items() if n >= COMMON)
    at = {c: i for i, c in enumerate(names)}
    taught = {fold(q) for q in parts["train"]}
    for part, got in parts.items():
        rows = []
        for q, (counts, about) in got.items():
            total = sum(counts.values())
            share = {at[c]: n / total for c, n in counts.items() if c in at}
            top = counts.most_common(1)[0][1] / total
            # A named place says something about its name only when the answers agree on what it is.
            if not share or part == "test" and fold(q) in taught or about[2] in ("Search", "Detail") and top < 0.8:
                continue
            rows.append([q, share, *about] if part == "test" else [q, share])
        (folder / f"real-{part}.json").write_text(json.dumps({"names": names, "rows": rows}, ensure_ascii=False), encoding="utf-8")
        print(part, len(got), "distinct,", len(rows), "kept,", len(names), "categories", Counter(r[4] for r in rows) if part == "test" else "")
    want = ("banh mi", "cookie", "thai", "birthday cake", "bubble tea", "ramen", "waffel", "halal", "vegan", "donut", "key", "haircut", "phone repair")
    every = [(q, c) for got in parts.values() for q, (c, a) in got.items() if a[2] in ("Recommend", "Things-to-do")]
    for w in want:
        total, n = Counter(), 0
        for q, c in every:
            if f" {w}" in f" {fold(q)}":
                total.update(c)
                n += 1
        print(f"  {w:14} {n:4} searches: " + ", ".join(f"{k} {v / max(1, sum(total.values())):.0%}" for k, v in total.most_common(5)))


if __name__ == "__main__":
    main()
