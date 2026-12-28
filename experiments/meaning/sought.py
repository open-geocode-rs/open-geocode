"""Put the hand-written word lists into the one file og's catalog reads.

    python3 sought.py OUT.tsv            # the file as it was first made
    python3 sought.py OUT.tsv --goals    # adds goals.tsv to it, and leaves every line it holds, some since corrected by hand

`words.tsv` says which of 57 kinds a word is, `words_exact.tsv` which map preset when the kind is wider than the
word, `things.tsv` what sells a thing, `needs.tsv` where a need is met and `goals.tsv` where people go for a goal or a problem
that names no kind of place, best place first. Writes word, language, country, steps.
"""
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "fasttext"))
from shared import DATA, read

# These kinds gather places a map keeps apart, so a word of theirs counts only with a row in words_exact.tsv.
WIDE = {"shop", "temple", "government", "attraction", "water"}


# The tag that says it beside or instead of a cuisine, in the order it answers.
DIETS = {d: f"cuisine={d}|diet:{d}=only > diet:{d}=yes" for d in ("vegan", "vegetarian", "halal", "kosher", "gluten_free")}
# A metro stop is mapped as a railway station too, so a stop trains call at answers first.
FIRST = {"railway/station": "public_transport/station_train > railway/station"}
PLAIN_FOOD = {"amenity/restaurant", "amenity/fast_food"}


def steps(presets, cuisines):
    """A cuisine is a step of its own, best first; then the presets, any of which may answer. After a stated cuisine a
    plain restaurant would answer with every kitchen, so it is left out."""
    named = [p for p in presets.split("|") if "/" in p or p == "shop"]
    told = [DIETS.get(c, f"cuisine={c}") for c in cuisines.split("|") if c]
    last = [p for p in named if not (told and p in PLAIN_FOOD) and f"cuisine={p.split('/')[-1]}" not in told]
    if len(last) == 1:
        last = [FIRST.get(last[0], last[0])]
    # A kind inside another one that is named too says it closer, so it answers first: nail salons, then beauty shops.
    inside = [p for p in last if any(p.startswith(q + "/") for q in last)]
    wider = [p for p in last if p not in inside]
    return " > ".join([*told, *("|".join(ps) for ps in (inside, wider) if ps)])


def main(out):
    exact = {}
    if (DATA / "words_exact.tsv").exists():
        exact = {(r["kind"], r["language"], r["country"], r["word"]): r["presets"] for r in read("words_exact.tsv")}
    preset = {k["kind"]: k["og preset"] for k in read("kinds.tsv")}
    things = read("things.tsv") + read("needs.tsv")
    # What a thing's own row says is closer than the kind its word was filed under.
    told = {(r["word"].casefold(), r["language"]) for r in things}
    rows = [(r, steps(r["sold_at"], r["cuisine"])) for r in things]
    for r in read("words.tsv"):
        if (r["word"].casefold(), r["language"]) not in told:
            named = exact.get((r["kind"], r["language"], r["country"], r["word"]))
            rows.append((r, steps(named or ("" if r["kind"] in WIDE else preset[r["kind"]].split(" ")[0]), "")))
    more = [line.split("\t") for line in (Path(__file__).parent / "more_words.tsv").read_text(encoding="utf-8").splitlines()[1:]]
    # Plurals and names that the lists above lack, and names of kinds few places are tagged as, which go on to the wider kind.
    held = {(r["word"].strip().casefold(), r["language"], r["country"].strip("*")) for r, asked in rows if asked}
    rows += [({"word": w, "language": la, "country": co}, asked) for w, la, co, asked in more if (w.casefold(), la, co) not in held]
    lines = sorted({"\t".join((r["word"].strip(), r["language"], r["country"].strip("*"), asked)) for r, asked in rows if asked})
    Path(out).write_text("\n".join(["word\tlanguage\tcountry\tsteps", *lines]) + "\n", encoding="utf-8")
    print(f"{len(lines)} rows")


def add_goals(out):
    head, *lines = Path(out).read_text(encoding="utf-8").splitlines()
    held = {tuple(line.casefold().split("\t")[:2]) for line in lines}
    new = [r for r in read("goals.tsv") if (r["word"].casefold(), r["language"].casefold()) not in held]
    lines += ["\t".join((r["word"], r["language"], r["country"], r["sold_at"].replace("|", " > "))) for r in new]
    Path(out).write_text("\n".join([head, *sorted(set(lines))]) + "\n", encoding="utf-8")
    print(f"{len(new)} goals added, {len(set(lines))} rows")


if __name__ == "__main__":
    (add_goals if "--goals" in sys.argv else main)(sys.argv[1])
