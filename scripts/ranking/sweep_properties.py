"""Require a region match or an explicit fallback on every region swap."""

import argparse
import json
import sys


def swaps(rows, key):
    indexed = {}
    for row in rows:
        name = key(row)
        if not name.endswith("|swapped"):
            continue
        if name in indexed:
            raise ValueError(f"duplicate region swap {name}")
        indexed[name] = row
    if not indexed:
        raise ValueError("no region swaps")
    return indexed


def failures(cases, responses):
    expected = swaps(cases, lambda row: row["q"] + "|" + row["kind"])
    observed = swaps(responses, lambda row: row["key"])
    if expected.keys() != observed.keys():
        raise ValueError("incompatible region swap sets")
    for key, case in expected.items():
        row = observed[key]
        if row["status"] != 200 or not row.get("features"):
            yield case["q"], row["status"], "no answer"
            continue
        top = row["features"][0]
        region = case["stated_region"]
        if not region:
            raise ValueError(f"missing stated region for {key}")
        if top.get("region") != region and top.get("fallback") is not True:
            yield case["q"], region, top.get("region")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cases", type=argparse.FileType("r", encoding="utf-8"))
    parser.add_argument("responses", type=argparse.FileType("r", encoding="utf-8"))
    parser.add_argument("--exclude-country", action="append", default=[])
    args = parser.parse_args()
    cases = (row for row in map(json.loads, args.cases) if row["country"] not in args.exclude_country)
    errors = list(failures(cases, map(json.loads, args.responses)))
    for error in errors:
        print(*error, sep="\t")
    print(f"{len(errors)} failed region swaps", file=sys.stderr)
    sys.exit(bool(errors))
