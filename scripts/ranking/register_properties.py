"""Require every previously correct register answer to stay within its radius.

Run on two per-row geocode bench directories made with the same fixtures.
A missing register, dropped row or incompatible distance bucket is an error.
"""

import argparse
import csv
import math
import json
import sys
from pathlib import Path


def verdicts(path, *, unchanged=False):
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
        if counts.keys() - {"exact", "correct", "near", "off", "far", "none"}:
            raise ValueError(f"unknown distance bucket for {group} in {path}")
        if any(type(count) is not int or count not in (0, 1) for count in counts.values()):
            raise ValueError(f"invalid outcome count for {group} in {path}")
        if metrics["cases"] != 1 or sum(counts.values()) != 1 or key in rows:
            raise ValueError(f"expected one outcome for {group} in {path}")
        bucket = next(k for k, v in counts.items() if v)
        result = json.dumps(metrics, sort_keys=True, ensure_ascii=False) if unchanged else bucket
        rows[key] = (form, result)
    if not rows or len(rows) != data["cases"]:
        raise ValueError(f"missing per-row results in {path}")
    return rows


def changes(reference, trial, *, unchanged=False):
    if reference.keys() != trial.keys():
        raise ValueError("the two runs cover different rows")
    for key, (form, old) in reference.items():
        new_form, new = trial[key]
        if form != new_form:
            raise ValueError(f"fixture form changed for {key}")
        if unchanged:
            if old != new:
                yield key, form, old, new, "changed"
            continue
        old_hit = old in ("exact", "correct", "pass")
        new_hit = new in ("exact", "correct", "pass")
        if old_hit != new_hit:
            yield key, form, old, new, "loss" if old_hit else "gain"


def acceptance(directory, source):
    rows = {}

    def record(key, form, verdict):
        if key in rows:
            raise ValueError(f"duplicate case {key} in {directory}")
        rows[key] = (form, verdict)

    with (directory / f"accept-{source}.json").open() as f:
        for row in json.load(f):
            key = json.dumps([row[k] for k in ("id", "endpoint", "params", "kind")], ensure_ascii=False)
            record(key, json.dumps(row["rule"], sort_keys=True), row[source].split()[0])
    if not rows:
        raise ValueError("empty town results")
    towns = len(rows)
    with (directory / f"ki-{source}.jsonl").open() as f:
        for row in map(json.loads, f):
            if not row.get("meta"):
                record(json.dumps(row["key"], ensure_ascii=False), "issue", row["verdict"])
    if len(rows) == towns:
        raise ValueError("empty issue results")
    return rows


def indexed(outcomes):
    rows = {}
    for key, query, passed in outcomes:
        if not key or key in rows or not query or type(passed) is not bool:
            raise ValueError(f"invalid or duplicate result for {key}")
        rows[key] = (query, "pass" if passed else "fail")
    if not rows:
        raise ValueError("no scored results")
    return rows


def scored(path, _source):
    with path.open(encoding="utf-8") as f:
        return indexed((r["key"], r["query"], r["pass"]) for r in map(json.loads, f))


def japan(path, source):
    engine = "old" if source == "base" else "new"

    def outcomes(rows):
        for row in rows:
            for form in ("text", "structured"):
                distance = float(row[f"{engine} {form} rank1_m"])
                if math.isnan(distance) or distance < 0 or not row["id"]:
                    raise ValueError(f"invalid result for {row['id']}")
                yield f"{form}/{row['id']}", row["query"], distance <= 100

    with path.open(encoding="utf-8", newline="") as f:
        return indexed(outcomes(csv.DictReader(f)))


def compare_cases(before, after, source, read):
    reference = read(before, source)
    results = read(after, "cand")
    losses = gains = 0
    for change in changes(reference, results):
        losses += change[-1] == "loss"
        gains += change[-1] == "gain"
        print(*change, sep="\t")
    print(f"{len(reference)} cases, {losses} losses, {gains} gains", file=sys.stderr)
    return bool(losses)


def compare(before, after, source, *, unchanged=False):
    suffix = f"-{source}.json"
    files = sorted(before.glob("planet-*" + suffix))
    if not files:
        raise ValueError(f"no baseline registers in {before}")
    losses = gains = changed = total = 0
    for path in files:
        stem = path.name.removesuffix(suffix)
        baseline = verdicts(path, unchanged=unchanged)
        candidate = verdicts(after / f"{stem}-cand.json", unchanged=unchanged)
        total += len(baseline)
        for change in changes(baseline, candidate, unchanged=unchanged):
            changed += 1
            losses += change[-1] == "loss"
            gains += change[-1] == "gain"
            print(stem, *change, sep="\t")
    summary = f"{changed} changed" if unchanged else f"{losses} losses, {gains} gains"
    print(f"{len(files)} registers, {total} rows, {summary}", file=sys.stderr)
    return bool(changed if unchanged else losses)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("before", type=Path)
    parser.add_argument("after", type=Path)
    parser.add_argument("--source", choices=["base", "cand"], default="base")
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--unchanged", action="store_true",
                       help="fail on any change to a register row, including distance and top five")
    modes.add_argument("--acceptance", action="store_const", const=acceptance, dest="read",
                       help="compare town and issue verdicts")
    modes.add_argument("--japan", action="store_const", const=japan, dest="read",
                       help="compare text and structured distances from scored Japan CSVs")
    modes.add_argument("--scored", action="store_const", const=scored, dest="read",
                       help="compare JSONL files containing key, query and boolean pass")
    opts = parser.parse_args()
    if opts.read:
        sys.exit(compare_cases(opts.before, opts.after, opts.source, opts.read))
    sys.exit(compare(opts.before, opts.after, opts.source, unchanged=opts.unchanged))
