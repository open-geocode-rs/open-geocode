"""What train.py and evaluate.py share: reading, folding, the rivals, the fastText program."""
import csv
import hashlib
import math
import os
import re
import subprocess
import unicodedata
from collections import Counter, defaultdict
from pathlib import Path

HERE = Path(__file__).resolve().parent
DATA = HERE / "data"
FASTTEXT = os.environ.get("FASTTEXT", "fasttext")
NOT_KINDS = {"address", "street", "junction", "town", "directions", "named_place", "none"}
# Kinds of place that og keeps even without a name. The catalog has no preset for them.
UNNAMED = ["amenity/toilets", "amenity/drinking_water", "amenity/water_point", "amenity/atm", "amenity/post_box", "amenity/bbq",
           "amenity/recycling", "emergency/defibrillator", "leisure/picnic_table"]
LETTERS = str.maketrans({"ı": "i", "ł": "l", "ø": "o", "đ": "d", "ð": "d", "ß": "ss", "æ": "ae", "œ": "oe", "þ": "th",
                         "'": "", "’": "", "ʻ": "", "ʼ": "", "`": "", "״": "", "׳": ""})
# Scripts written without spaces: a listed word counts wherever it stands in the run.
RUN = re.compile(r"[\u0e00-\u0eff\u1000-\u109f\u1780-\u17ff\u3040-\u30ff\u3400-\u9fff]")


def fold(text):
    """Lower case, no accents on Latin, Greek and Cyrillic, Korean taken apart into letters."""
    text = unicodedata.normalize("NFKD", text.casefold()).translate(LETTERS)
    text = re.sub("[\u0300-\u036f\u200b-\u200f]", "", text)
    text = "".join(c if c.isalnum() or unicodedata.category(c)[0] == "M" else " " for c in text)
    return " ".join(text.split())


def read(name):
    with open(DATA / name, encoding="utf-8", newline="") as file:
        return list(csv.DictReader(file, delimiter="\t", quoting=csv.QUOTE_NONE))


def training():
    return [row for path in sorted((DATA / "train").glob("*.tsv")) for row in read(f"train/{path.name}")]


def slice_of(row, parts=5):
    """The same part for every spelling of one wanted text, so a cut line and its whole stay together."""
    text = row["query"] if row["meant"] == "=" else row["meant"]
    return int(hashlib.sha1(fold(text).encode()).hexdigest(), 16) % parts


def script(text):
    names = Counter(unicodedata.name(c, "?").split()[0] for c in text if c.isalpha())
    top = names.most_common(1)[0][0] if names else "digits"
    return {"CJK": "Chinese/Japanese", "HIRAGANA": "Chinese/Japanese", "KATAKANA": "Chinese/Japanese",
            "HANGUL": "Korean"}.get(top, top.capitalize())


class Lookup:
    """A plain word list: the longest listed word standing in the query.

    `prefix` also lets the last typed word be the beginning of a listed one.
    The score is the share of the typed letters that the listed word explains.
    """

    def __init__(self, words, prefix):
        self.prefix = prefix
        self.kinds = defaultdict(Counter)
        for row in words:
            self.kinds[fold(row["word"])][row["kind"]] += 1
        self.runs = [word for word in self.kinds if RUN.search(word)]
        self.starts = defaultdict(Counter)
        if prefix:
            for word, kinds in self.kinds.items():
                for end in range(3, len(word)):
                    self.starts[word[:end]].update(kinds)

    def rank(self, query):
        text = fold(query)
        found = defaultdict(float)
        split = text.split(" ")
        letters = max(1, len(text.replace(" ", "")))

        def add(word, kinds, whole):
            share = len(word.replace(" ", "")) / letters - (0 if whole else 0.01)
            total = sum(kinds.values())
            for kind, count in kinds.items():
                found[kind] = max(found[kind], share * (0.9 + 0.1 * count / total))

        for i in range(len(split)):
            for j in range(i + 1, len(split) + 1):
                part = " ".join(split[i:j])
                if part in self.kinds:
                    add(part, self.kinds[part], True)
                elif self.prefix and j == len(split) and part in self.starts:
                    add(part, self.starts[part], False)
        if RUN.search(text):
            for word in self.runs:
                if word in text:
                    add(word, self.kinds[word], True)
        return sorted(found.items(), key=lambda x: -x[1])


class Trigrams:
    """The nearest entry by the character trigrams it shares, rare trigrams counting more."""

    def __init__(self, entries):
        self.kinds = [kind for _, kind in entries]
        grams = [self.cut(fold(text)) for text, _ in entries]
        seen = Counter(gram for one in grams for gram in one)
        self.weight = {gram: math.log(1 + len(entries) / count) for gram, count in seen.items()}
        self.at = defaultdict(list)
        self.size = []
        for i, one in enumerate(grams):
            self.size.append(math.sqrt(sum(self.weight[g] ** 2 for g in one)) or 1)
            for gram in one:
                self.at[gram].append(i)

    @staticmethod
    def cut(text):
        text = f" {text} "
        return {text[i : i + 3] for i in range(max(1, len(text) - 2))}

    def rank(self, query):
        dots = defaultdict(float)
        grams = [g for g in self.cut(fold(query)) if g in self.weight]
        size = math.sqrt(sum(self.weight[g] ** 2 for g in grams)) or 1
        for gram in grams:
            for i in self.at[gram]:
                dots[i] += self.weight[gram] ** 2
        best = defaultdict(float)
        for i, dot in dots.items():
            best[self.kinds[i]] = max(best[self.kinds[i]], dot / size / self.size[i])
        return sorted(best.items(), key=lambda x: -x[1])


def run(*args, text=""):
    done = subprocess.run([FASTTEXT, *map(str, args)], input=text, capture_output=True, text=True, check=True)
    return done.stdout


class FastText:
    def __init__(self, model):
        self.model = model

    def rank_all(self, queries, k=64):
        out = run("predict-prob", self.model, "-", k, text="".join(fold(q) + "\n" for q in queries)).splitlines()
        assert len(out) == len(queries), (len(out), len(queries))
        ranked = []
        for line in out:
            cells = line.split()
            ranked.append([(name.removeprefix("__label__"), float(p)) for name, p in zip(cells[::2], cells[1::2])])
        return ranked

    def vectors(self, texts):
        out = run("print-sentence-vectors", self.model, text="".join(fold(t) + "\n" for t in texts)).splitlines()
        assert len(out) == len(texts), (len(out), len(texts))
        return [[float(x) for x in line.split()[-self.width(line, text) :]] for line, text in zip(out, texts)]

    @staticmethod
    def width(line, text):
        return len(line.split()) - (len(fold(text).split()) if line.startswith(fold(text)) and fold(text) else 0)


def cosine(a, b):
    size = math.sqrt(sum(x * x for x in a) * sum(y * y for y in b))
    return sum(x * y for x, y in zip(a, b)) / size if size else 0.0


def place(ranked):
    """The best kind of place in a ranking and its score; no kind when a non-kind stands first."""
    if not ranked or ranked[0][0] in NOT_KINDS:
        return None, 0.0
    return ranked[0]
