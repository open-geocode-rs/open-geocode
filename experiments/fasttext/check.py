"""Check the hand-written data. Nothing here writes or changes a query.

    python3 check.py            # summary, exit 1 on a hard fault
    python3 check.py --verbose  # also list shared towns and thin territories
"""
import json
import re
import sys
import unicodedata
from collections import Counter, defaultdict
from pathlib import Path

from shared import UNNAMED

HERE = Path(__file__).resolve().parent
DATA = HERE / "data"
VERBOSE = "--verbose" in sys.argv
NOT_KINDS = {"address", "street", "junction", "town", "directions", "named_place", "none"}
CODES = set(
    "AD AE AF AG AI AL AM AO AQ AR AS AT AU AW AX AZ BA BB BD BE BF BG BH BI BJ BL BM BN BO BQ BR BS BT BV BW "
    "BY BZ CA CC CD CF CG CH CI CK CL CM CN CO CR CU CV CW CX CY CZ DE DJ DK DM DO DZ EC EE EG EH ER ES ET FI "
    "FJ FK FM FO FR GA GB GD GE GF GG GH GI GL GM GN GP GQ GR GS GT GU GW GY HK HM HN HR HT HU ID IE IL IM IN "
    "IO IQ IR IS IT JE JM JO JP KE KG KH KI KM KN KP KR KW KY KZ LA LB LC LI LK LR LS LT LU LV LY MA MC MD ME "
    "MF MG MH MK ML MM MN MO MP MQ MR MS MT MU MV MW MX MY MZ NA NC NE NF NG NI NL NO NP NR NU NZ OM PA PE PF "
    "PG PH PK PL PM PN PR PS PT PW PY QA RE RO RS RU RW SA SB SC SD SE SG SH SI SJ SK SL SM SN SO SR SS ST SV "
    "SX SY SZ TC TD TF TG TH TJ TK TL TM TN TO TR TT TV TW TZ UA UG UM US UY UZ VA VC VE VG VI VN VU WF WS YE "
    "YT ZA ZM ZW XK".split()
)
assert len(CODES) == 250


def fold(text):
    text = unicodedata.normalize("NFKD", text.casefold())
    text = "".join(c for c in text if not unicodedata.combining(c))
    return re.sub(r"[^\w]+", " ", text).strip()


def read(path):
    head, *lines = path.read_text(encoding="utf-8").rstrip("\n").split("\n")
    names = head.split("\t")
    rows = []
    for number, line in enumerate(lines, 2):
        cells = line.split("\t")
        if len(cells) != len(names):
            faults.append(f"{path.name}:{number}: {len(cells)} cells, not {len(names)}")
            continue
        rows.append(dict(zip(names, cells), at=f"{path.name}:{number}"))
    return rows


faults = []
kinds = {row["kind"] for row in read(DATA / "kinds.tsv")}
test = read(DATA / "test.tsv")
regions = {path.stem: read(path) for path in sorted((DATA / "train").glob("*.tsv"))}
train = [row for rows in regions.values() for row in rows]
words = read(DATA / "words.tsv") if (DATA / "words.tsv").exists() else []

for row in test + train:
    at, query = row["at"], row["query"]
    split = query.split(" ")
    if row["country"] not in CODES:
        faults.append(f"{at}: country {row['country']}")
    if not re.fullmatch(r"[a-z]{2,3}(-Latn)?", row["language"]):
        faults.append(f"{at}: language {row['language']}")
    if row["kind"] not in kinds:
        faults.append(f"{at}: kind {row['kind']}")
    if row["labels"] != "-" and (len(split) != len(row["labels"]) or set(row["labels"]) - set("HUSLRPCO-")):
        faults.append(f"{at}: labels {row['labels']} for {query!r}")
    if row["sure"] not in ("y", "n"):
        faults.append(f"{at}: sure {row['sure']}")
    if '"' in query or query != " ".join(query.split()):
        faults.append(f"{at}: spacing or quotes in {query!r}")
    if row["meant"] == query:
        faults.append(f"{at}: meant repeats the query, write = for {query!r}")
for row in words:
    if row["kind"] not in kinds or row["kind"] in NOT_KINDS - {"street", "junction", "none", "directions"}:
        faults.append(f"{row['at']}: kind {row['kind']}")
    if row["country"] not in CODES | {"*"}:
        faults.append(f"{row['at']}: country {row['country']}")

for name, rows in [("test", test), ("train", train)]:
    seen = {}
    for row in rows:
        key = (row["country"], fold(row["query"]) or row["query"])
        if key in seen:
            faults.append(f"{row['at']}: same query as {seen[key]}: {row['query']!r}")
        seen.setdefault(key, row["at"])

held = defaultdict(list)
for row in test:
    held[fold(row["query"]) or row["query"]].append(row)
    if row["meant"] != "=":
        held[fold(row["meant"])].append(row)
shared = [
    (row, held[key][0])
    for row in train
    for key in {fold(row["query"]) or row["query"], fold(row["meant"]) if row["meant"] != "=" else ""}
    if key and key in held
]
for row, other in shared:
    faults.append(f"{row['at']}: {row['query']!r} is in the test as {other['query']!r} ({other['at']})")


def town_words(row):
    text = row["query"] if row["meant"] == "=" else row["meant"]
    split = text.split(" ")
    if row["labels"] == "-" or len(split) < len(row["labels"]):
        return set()
    return {
        (row["country"], fold(word))
        for word, label in zip(split, row["labels"])
        if label == "L" and len(fold(word)) > 3
    }


test_towns = set().union(*map(town_words, test))
again = defaultdict(list)
for row in train:
    for town in town_words(row) & test_towns:
        again[town].append(row["at"])


def pattern(row):
    if row["labels"] == "-":
        return row["query"]
    # A place, number or postcode is a gap, and so is the cut word at the end.
    return " ".join(
        "~" if label in "LRPHC" else fold(word)
        for word, label in zip(row["query"].split(" "), row["labels"])
    )


patterns = defaultdict(list)
for row in train:
    masked = pattern(row)
    if "~" in masked and masked.replace("~", "").strip():
        patterns[row["language"].split("-")[0], re.sub(r"~( ~)+", "~", masked)].append(row["at"])
often = sorted(((len(at), *key) for key, at in patterns.items() if len(at) > 8), reverse=True)

print(f"test {len(test)}  train {len(train)}  words {len(words)}")
for name, rows in regions.items():
    cut = sum(row["meant"] != "=" for row in rows)
    print(f"  {name:22} {len(rows):5} lines  {cut / len(rows):4.0%} cut  {len({r['country'] for r in rows}):3} territories")
if train:
    print(f"cut in train {sum(r['meant'] != '=' for r in train) / len(train):.0%}, in test {sum(r['meant'] != '=' for r in test) / len(test):.0%}")
    print(f"not a kind of place: train {sum(r['kind'] in NOT_KINDS for r in train)}, test {sum(r['kind'] in NOT_KINDS for r in test)}")
    print(f"unsure lines: train {sum(r['sure'] == 'n' for r in train)}, test {sum(r['sure'] == 'n' for r in test)}")
    print("languages:", len({r["language"] for r in train}), "in train,", len({r["language"] for r in test}), "in test")
    per = Counter(r["country"] for r in train)
    print("missing territories, train:", sorted(CODES - set(per)))
    print("thinnest:", ", ".join(f"{c} {n}" for c, n in sorted(per.items(), key=lambda x: x[1])[:40]))
    few = Counter(r["kind"] for r in train)
    print("kinds:", ", ".join(f"{k} {n}" for k, n in few.most_common()), "| none of:", sorted(kinds - set(few)))
    print(f"towns of the test seen again in train: {len(again)} of {len(test_towns)}")
    if VERBOSE:
        for (country, town), at in sorted(again.items()):
            print("   ", country, town, at[:4])
    print(f"patterns used more than 8 times: {len(often)}")
    for count, language, masked in often[: None if VERBOSE else 25]:
        print(f"    {count:3} {language} {masked}")
# The things people want: "banh mi", "keys cut".
PRESETS = {p[0] for p in json.loads((HERE.parent.parent / "catalog/categories.json").read_text(encoding="utf-8"))["presets"]} | set(UNNAMED)
things_test = read(DATA / "test_things.tsv")
needs_test = read(DATA / "test_needs.tsv")
things_by_region = {path.stem: read(path) for path in sorted((DATA / "train_things").glob("*.tsv"))}
things_train = [row for rows in things_by_region.values() for row in rows]
things = read(DATA / "things.tsv")
needs = read(DATA / "needs.tsv")
things_not = read(DATA / "things_not.tsv")
exact = read(DATA / "words_exact.tsv")


def unknown(cell):
    names = cell.split("|")
    return [] if cell == "none" else [n for n in names if n not in PRESETS] + [n for n, count in Counter(names).items() if count > 1]


for row in things_test + needs_test + things_train:
    at, query, split = row["at"], row["query"], row["query"].split(" ")
    if row["country"] not in CODES or not re.fullmatch(r"[a-z]{2,3}(-Latn)?", row["language"]):
        faults.append(f"{at}: country {row['country']} or language {row['language']}")
    if row["labels"] != "-" and (len(split) != len(row["labels"]) or set(row["labels"]) - set("HUSLRPCO-")):
        faults.append(f"{at}: labels {row['labels']} for {query!r}")
    if unknown(row["sold_at"]) or (row["thing"] == "none") != (row["sold_at"] == "none"):
        faults.append(f"{at}: sold_at {row['sold_at']} for {row['thing']}")
    if row["sure"] not in ("y", "n") or row["meant"] == query or not row["meant"] or query != " ".join(split) or not query:
        faults.append(f"{at}: sure, meant or spacing of {query!r}")
for name, rows in [("test_things", things_test), ("train_things", things_train)]:
    seen = {}
    for row in rows:
        key = (row["country"], row["language"], fold(row["query"]) or row["query"], row["thing"])
        if name == "train_things" and key in seen:
            faults.append(f"{row['at']}: same query as {seen[key]}: {row['query']!r}")
        seen.setdefault(key, row["at"])
things_held = {fold(text) or text: row for row in things_test for text in (row["query"], row["meant"]) if text != "="}
for row in things_train:
    for text in {row["query"], row["meant"]} - {"="}:
        if (fold(text) or text) in things_held:
            faults.append(f"{row['at']}: {text!r} is in test_things ({things_held[fold(text) or text]['at']})")

first = {}
for row in things + needs:
    if unknown(row["sold_at"]) or row["sold_at"] == "none":
        faults.append(f"{row['at']}: sold_at {row['sold_at']}")
    if row["country"] not in CODES | {""} or not row["word"] or row["word"] != " ".join(row["word"].split()):
        faults.append(f"{row['at']}: country {row['country']!r} or word {row['word']!r}")
    if row["cuisine"] and not re.fullmatch(r"[a-z0-9_-]+(\|[a-z0-9_-]+)*", row["cuisine"]):
        faults.append(f"{row['at']}: cuisine {row['cuisine']!r}")
    if re.search(r"[|;\[\](){}]", row["word"]):
        faults.append(f"{row['at']}: signs in {row['word']!r}")
    key = (row["language"], row["country"], unicodedata.normalize("NFKC", row["word"]).casefold())
    if key in first:
        faults.append(f"{row['at']}: same word as {first[key]}: {row['word']!r}")
    first.setdefault(key, row["at"])
general = {(language, word) for language, _, word in first}
for row in things_not:
    if (row["language"], unicodedata.normalize("NFKC", row["word"]).casefold()) in general or not row["why"]:
        faults.append(f"{row['at']}: {row['word']!r} stands in things.tsv or needs.tsv too, or has no reason")

preset_of = {row["kind"]: row["og preset"] for row in read(DATA / "kinds.tsv")}
listed = {(r["kind"], r["language"], r["country"], r["word"]) for r in words}
for row in exact:
    if (row["kind"], row["language"], row["country"], row["word"]) not in listed:
        faults.append(f"{row['at']}: {row['word']!r} is no row of words.tsv")
    if unknown(row["presets"]) or row["presets"] == preset_of[row["kind"]]:
        faults.append(f"{row['at']}: presets {row['presets']} for {row['word']!r}")

print(f"things: test {len(things_test)}, train {len(things_train)}, word list {len(things)} rows for {len({r['thing'] for r in things})} things in {len({r['language'] for r in things})} languages, not things {len(things_not)}")
for name, rows in [("test", things_test), ("test_needs", needs_test), *things_by_region.items()]:
    print(f"  {name:22} {len(rows):5} lines  {sum(r['meant'] != '=' for r in rows) / len(rows):4.0%} cut  {sum(r['thing'] == 'none' for r in rows):4} none  {len({r['country'] for r in rows}):3} territories")
print(f"  train_things: {len({r['country'] for r in things_train})} territories, {len({r['language'] for r in things_train})} languages; none for: {', '.join(sorted(CODES - {r['country'] for r in things_train}))}")
print("  things.tsv rows a language:", ", ".join(f"{k} {n}" for k, n in Counter(r["language"] for r in things).most_common(45)))
print(f"needs.tsv: {len(needs)} rows for {len({r['thing'] for r in needs})} needs in {len({r['language'] for r in needs})} languages, {sum(bool(r['country']) for r in needs)} rows of one country")
print("  rows a language:", ", ".join(f"{k} {n}" for k, n in Counter(r["language"] for r in needs).most_common()))
spread = Counter(thing for thing, _ in {(r["thing"], r["language"]) for r in needs})
print("  needs in the fewest languages:", ", ".join(f"{k} {n}" for k, n in sorted(spread.items(), key=lambda x: x[1])[:12]))
print(f"  test_needs: {len({r['country'] for r in needs_test})} territories, {len({r['language'] for r in needs_test})} languages")
both = {(r["language"], fold(r["word"])) for r in words} & {(language, fold(word)) for language, word in general}
print(f"  words in words.tsv and also in things.tsv or needs.tsv: {len(both)}")
print(f"words_exact: {len(exact)} of {len(words)} words, {sum(r['presets'] == 'none' for r in exact)} of them none")
print("missing territories, test:", sorted(CODES - {r["country"] for r in test}))
print(f"faults: {len(faults)}")
print("\n".join(faults[:200]))
sys.exit(bool(faults))
