"""Score parsers on JSONL records with independently supplied address fields."""

import argparse
import hashlib
import json
import re
import sys
import unicodedata
from collections import Counter, defaultdict
from pathlib import Path


FIELDS = frozenset(("house_number", "unit", "street", "locality", "region", "postcode", "country"))
LIBPOSTAL = {
    "house_number": "house_number",
    "unit": "unit",
    "road": "street",
    "city": "locality",
    "state": "region",
    "postcode": "postcode",
    "country": "country",
}
SOURCE_LABELS = {
    "au-council": {"suburb": "locality"},
    "jp-abr": {"city_district": "locality", "suburb": "street"},
}
UNIT_PREFIX = re.compile(r"^(?:unit|flat|apt\.?|apartment)\b[\s.#:-]*", re.IGNORECASE)


def normalize(field, value):
    if field == "unit":
        value = UNIT_PREFIX.sub("", value.strip())
    value = unicodedata.normalize("NFD", unicodedata.normalize("NFKC", value).casefold())
    normalized = []
    preserve_marks = False
    for char in value:
        if char.isalnum():
            normalized.append(char)
            preserve_marks = not unicodedata.name(char, "").startswith("LATIN ")
        elif unicodedata.category(char).startswith("M"):
            if preserve_marks:
                normalized.append(char)
        else:
            preserve_marks = False
    return "".join(normalized)


def load(path):
    with path.open(encoding="utf-8") as stream:
        for line_number, line in enumerate(stream, 1):
            try:
                row = json.loads(line)
                if not isinstance(row, dict):
                    raise ValueError("expected an object")
                yield row
            except ValueError as error:
                raise ValueError(f"{path}:{line_number}: {error}") from error


def read_gold(path):
    rows = {}
    for row in load(path):
        key, query, source = (row[name] for name in ("id", "query", "source"))
        form = row.get("form", "as-written")
        if not isinstance(key, str) or not key or key in rows or any(c in key for c in "\t\r\n"):
            raise ValueError(f"{path}: invalid or duplicate id {key!r}")
        if not isinstance(query, str) or not query or any(c in query for c in "\t\r\n"):
            raise ValueError(f"{path}: {key}: query must be nonempty and on one TSV line")
        if not all(isinstance(v, str) and v for v in (source, form)):
            raise ValueError(f"{path}: {key}: invalid source or form")
        present = row["fields"]
        absent = row.get("absent", [])
        if not isinstance(present, dict) or not isinstance(absent, list):
            raise ValueError(f"{path}: {key}: invalid fields or absent")
        if set(present) & set(absent) or not (set(present) | set(absent)) <= FIELDS:
            raise ValueError(f"{path}: {key}: unknown field or conflicting absent field")
        if not present:
            raise ValueError(f"{path}: {key}: expected at least one known field")
        expected = {field: normalize(field, value) for field, value in present.items()}
        if not all(expected.values()):
            raise ValueError(f"{path}: {key}: an expected field is empty")
        rows[key] = query, source, form, expected, frozenset(absent)
    if not rows:
        raise ValueError(f"{path}: no gold rows")
    return rows


def read_predictions(path, kind, keys):
    column = "pieces" if kind == "og" else "tokens"
    results = {}
    for row in load(path):
        key = row.get("id", row.get("key"))
        if key not in keys or key in results:
            raise ValueError(f"{path}: unexpected or duplicate prediction id {key!r}")
        parts = row[column]
        if not isinstance(parts, list) or any(
            not isinstance(part, list) or len(part) != 2
            or not all(isinstance(value, str) for value in part)
            for part in parts
        ):
            raise ValueError(f"{path}: {key}: expected value and label pairs")
        results[key] = parts
    if results.keys() != keys:
        missing = keys - results.keys()
        raise ValueError(f"{path}: missing {len(missing)} predictions, including {min(missing)!r}")
    return results


def compare(parts, kind, source, expected, absent):
    mapping = {} if kind == "og" else {**LIBPOSTAL, **SOURCE_LABELS.get(source, {})}
    values = defaultdict(list)
    for value, label in parts:
        field = label if kind == "og" else mapping.get(label)
        if field in expected or field in absent:
            values[field].append(value)
    actual = {field: normalize(field, " ".join(parts)) for field, parts in values.items()}
    present_ok = {field: actual.get(field, "") == value for field, value in expected.items()}
    absent_ok = {field: not any(value.strip() for value in values[field]) for field in absent}
    return present_ok, absent_ok


def score(gold, models, baseline):
    groups = defaultdict(lambda: defaultdict(Counter))
    offsets = defaultdict(lambda: defaultdict(Counter))
    for key, (_, source, form, expected, absent) in gold.items():
        exact = {}
        for name, (kind, predictions) in models.items():
            present_ok, absent_ok = compare(predictions[key], kind, source, expected, absent)
            good = all(present_ok.values()) and all(absent_ok.values())
            exact[name] = good
            for group in (("overall",), ("source", source), ("source_form", source, form)):
                total = groups[group][name]
                total.update(rows=1, exact=int(good))
                for prefix, checks in (("field", present_ok), ("absent", absent_ok)):
                    for field, correct in checks.items():
                        total.update({f"{prefix}.{field}.total": 1, f"{prefix}.{field}.correct": int(correct)})
        if baseline is not None:
            for name in exact:
                if name != baseline:
                    for group in (("overall",), ("source", source), ("source_form", source, form)):
                        offsets[group][name].update(
                            fixed=int(exact[name] and not exact[baseline]),
                            broken=int(exact[baseline] and not exact[name]),
                        )
    return [
        dict(group=group, models=models, paired=offsets.get(group, {}))
        for group, models in sorted(groups.items())
    ]


def fingerprint(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    jobs = commands.add_parser("jobs")
    jobs.add_argument("gold", type=Path)
    evaluate = commands.add_parser("score")
    evaluate.add_argument("gold", type=Path)
    evaluate.add_argument("--model", nargs=3, action="append", required=True, metavar=("NAME", "KIND", "JSONL"))
    evaluate.add_argument("--baseline")
    args = parser.parse_args()
    try:
        gold = read_gold(args.gold)
        if args.command == "jobs":
            for key, (query, _, _, _, _) in gold.items():
                print(f"{key}\t{query}")
            return
        models, fingerprints = {}, {}
        keys = gold.keys()
        for name, kind, path in args.model:
            if name in models or kind not in ("og", "libpostal"):
                raise ValueError("model names must be distinct and kinds must be og or libpostal")
            path = Path(path)
            models[name] = kind, read_predictions(path, kind, keys)
            fingerprints[name] = fingerprint(path)
        if args.baseline is not None and args.baseline not in models:
            raise ValueError("baseline must name a supplied model")
        print(json.dumps(dict(
            gold_sha256=fingerprint(args.gold), prediction_sha256=fingerprints,
            baseline=args.baseline, scores=score(gold, models, args.baseline),
        ), indent=2, sort_keys=True))
    except (OSError, ValueError, KeyError, TypeError) as error:
        print(error, file=sys.stderr)
        raise SystemExit(1) from error


if __name__ == "__main__":
    main()
