"""Require every previously correct register answer to stay within its radius.

Run on two per-row geocode bench directories made with the same fixtures.
A missing register, dropped row or incompatible distance bucket is an error.
"""

import argparse
import json
import sys
from pathlib import Path


def verdicts(path):
    with path.open() as f:
        data = json.load(f)
    if data["buckets_m"]["correct"] != 100 or data["buckets_m"]["exact"] != 25:
        raise ValueError(f"unexpected distance thresholds in {path}")
    rows = {}
    for group, metrics in data["groups"].items():
        key, form, coverage = group.split("/")
        if not key.startswith("r") or coverage != "all":
            continue
        counts = metrics["hit1"]
        if metrics["cases"] != 1 or sum(counts.values()) != 1 or key in rows:
            raise ValueError(f"expected one outcome for {group} in {path}")
        rows[key] = (form, next(k for k, v in counts.items() if v))
    if not rows or len(rows) != data["cases"]:
        raise ValueError(f"missing per-row results in {path}")
    return rows


def changes(reference, trial):
    if reference.keys() != trial.keys():
        raise ValueError("the two runs cover different rows")
    for key, (form, old) in reference.items():
        new_form, new = trial[key]
        if form != new_form:
            raise ValueError(f"fixture form changed for {key}")
        old_hit = old in ("exact", "correct")
        new_hit = new in ("exact", "correct")
        if old_hit != new_hit:
            yield key, form, old, new, "loss" if old_hit else "gain"


def compare(before, after, source):
    suffix = f"-{source}.json"
    files = sorted(before.glob("planet-*" + suffix))
    if not files:
        raise ValueError(f"no baseline registers in {before}")
    losses = gains = total = 0
    for path in files:
        stem = path.name.removesuffix(suffix)
        baseline = verdicts(path)
        candidate = verdicts(after / f"{stem}-cand.json")
        total += len(baseline)
        for change in changes(baseline, candidate):
            losses += change[-1] == "loss"
            gains += change[-1] == "gain"
            print(stem, *change, sep="\t")
    print(f"{len(files)} registers, {total} rows, {losses} losses, {gains} gains", file=sys.stderr)
    return bool(losses)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("before", type=Path)
    parser.add_argument("after", type=Path)
    parser.add_argument("--source", choices=["base", "cand"], default="base")
    opts = parser.parse_args()
    sys.exit(compare(opts.before, opts.after, opts.source))
