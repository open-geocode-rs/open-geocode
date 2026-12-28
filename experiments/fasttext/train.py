"""Train the fastText models from the hand-written files.

    FASTTEXT=/path/to/fasttext python3 train.py OUT          # final models
    FASTTEXT=/path/to/fasttext python3 train.py OUT --tune   # compare settings on slices of the training set

The test set is never read here.
"""
import sys
import time
from pathlib import Path

from shared import NOT_KINDS, fold, place, read, run, slice_of, training, FastText

# Chosen with --tune; the runs are in PLAN.md.
KINDS = dict(minn=1, maxn=6, dim=32, lr=0.5, epoch=25, wordNgrams=2, bucket=400_000, loss="ova")
WORDS = dict(minn=2, maxn=6, dim=64, lr=0.05, epoch=30, minCount=1, bucket=400_000, ws=5)


PLAIN = 4  # times a line without a kind is read; there are few of them beside the word list


def lines(rows, words):
    """One line a query and one a listed word; a cut query also gives the text it stands for."""
    out = [f"__label__{w['kind']} {fold(w['word'])}" for w in words]
    for row in rows:
        texts = [row["query"]] + [row["meant"]] * (row["meant"] != "=")
        out += [f"__label__{row['kind']} {fold(text)}" for text in texts] * (PLAIN if row["kind"] in NOT_KINDS else 1)
    return [line for line in out if len(line.split()) > 1]


def contexts(rows, words):
    """For word vectors: whole queries, and the words one language uses for one kind side by side."""
    out = [fold(row["query"] if row["meant"] == "=" else row["meant"]) for row in rows]
    groups = {}
    for word in words:
        groups.setdefault((word["kind"], word["language"]), []).append(fold(word["word"]).replace(" ", "_"))
    # The kind's own name stands in every group: the only thread between two languages.
    out += [f"kind_{kind} " + f" kind_{kind} ".join(group) for (kind, _), group in groups.items()]
    return out


def fit(command, name, text, out, settings):
    path = Path(out) / f"{name}.txt"
    path.write_text("\n".join(text) + "\n", encoding="utf-8")
    start = time.monotonic()
    options = [x for key, value in settings.items() for x in (f"-{key}", value)]
    run(command, "-input", path, "-output", Path(out) / name, "-thread", 1, "-verbose", 0, *options)
    return Path(out) / f"{name}.bin", time.monotonic() - start


def score(ranked, rows):
    """Right at 1 and 3 on lines with a kind, and kinds given to lines without one."""
    kinds = [(r, row["kind"]) for r, row in zip(ranked, rows) if row["kind"] not in NOT_KINDS]
    rest = [r for r, row in zip(ranked, rows) if row["kind"] in NOT_KINDS]
    first = sum(r[:1] and r[0][0] == kind for r, kind in kinds)
    third = sum(kind in [k for k, _ in r[:3]] for r, kind in kinds)
    alarms = sum(place(r)[0] is not None for r in rest)
    return first / len(kinds), third / len(kinds), alarms / len(rest)


def threshold(ranked, rows, allowed=0.05):
    """The lowest score that lets through at most `allowed` of the lines without a kind."""
    scores = sorted((place(r)[1] for r, row in zip(ranked, rows) if row["kind"] in NOT_KINDS), reverse=True)
    return scores[int(allowed * len(scores))] + 1e-6


def main():
    out = Path(sys.argv[1])
    out.mkdir(parents=True, exist_ok=True)
    rows, words = training(), read("words.tsv")
    if "--tune" in sys.argv:
        trials = [{}, dict(maxn=0, minn=0), dict(maxn=4), dict(maxn=8), dict(minn=2), dict(dim=32), dict(dim=128),
                  dict(lr=0.2), dict(lr=1.0), dict(epoch=50), dict(epoch=12), dict(wordNgrams=1), dict(bucket=100_000),
                  dict(loss="softmax"), "queries only", "words only"]
        for trial in trials:
            use = {**KINDS, **(trial if isinstance(trial, dict) else {})}
            sums = [0, 0, 0, 0]
            for part in (0, 1):
                kept = [r for r in rows if slice_of(r) != part]
                held = [r for r in rows if slice_of(r) == part]
                text = lines([] if trial == "words only" else kept, [] if trial == "queries only" else words)
                model, seconds = fit("supervised", "tune", text, out, use)
                got = score(FastText(model).rank_all([r["query"] for r in held]), held)
                sums = [a + b / 2 for a, b in zip(sums, (*got, seconds))]
            print("right at 1 {:.1%}  at 3 {:.1%}  false kinds {:.1%}  {:.1f} s ".format(*sums), trial or "chosen", flush=True)
        return
    model, seconds = fit("supervised", "kinds", lines(rows, words), out, KINDS)
    print(f"kinds.bin {seconds:.0f} s")
    run("quantize", "-output", out / "kinds", "-input", out / "kinds.txt", "-qnorm", "-retrain", "-cutoff", 50_000,
        "-lr", KINDS["lr"], "-epoch", KINDS["epoch"], "-loss", KINDS["loss"], "-thread", 1, "-verbose", 0)
    model, seconds = fit("skipgram", "words", contexts(rows, words), out, WORDS)
    print(f"words.bin {seconds:.0f} s")
    # The same two without any word that the similarity test asks about.
    asked = {fold(pair["candidate"]) for pair in read("test_similar.tsv")}
    kept = [w for w in words if fold(w["word"]) not in asked]

    def clean(row):
        texts = [fold(row["query"]), fold(row["meant"])]
        return not any(f" {word} " in f" {text} " for text in texts for word in asked)

    left = [r for r in rows if clean(r)]
    print(f"without the asked words: {len(kept)} of {len(words)} words, {len(left)} of {len(rows)} queries")
    fit("supervised", "kinds-unasked", lines(left, kept), out, KINDS)
    fit("skipgram", "words-unasked", contexts(left, kept), out, WORDS)
    for path in sorted(out.glob("*.bin")) + sorted(out.glob("*.ftz")):
        print(f"{path.name:22} {path.stat().st_size / 1e6:6.1f} MB")


if __name__ == "__main__":
    main()
