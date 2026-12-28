"""Press what the taught model knows into a small table: letters in, kinds out, no neural network to run.

    python3 student.py TEACHER OUT [--hold 0] [--searches real-train.json]

Each word is read as its letter runs of one to five, with marks at its two ends, and as itself. Every run has a
short vector in a hashed table; their mean goes through one linear layer. It learns the taught model's
own answers to every text, together with the hand-written labels.
"""
import os
import argparse
import functools
import json
import time
import unicodedata
from pathlib import Path

import numpy as np
import torch

from teach import KINDS, PRESETS, kinds, places, searches, things

BUCKETS, WIDTH = 1 << 16, 48


def latin():
    lines = (Path(__file__).resolve().parents[2] / "src/parse/lattice/data/latin_ascii.tsv").read_text(encoding="utf-8").splitlines()
    return dict(line.split("\t")[:2] for line in lines if line and not line.startswith("#"))


LATIN = latin()


def key(text):
    """og's own search key (src/util/fold.rs), with Korean syllables taken apart, as one is typed letter by letter."""
    text = unicodedata.normalize("NFC", unicodedata.normalize("NFKC", text).lower())
    out, word, roman = [], "", False
    for c in text:
        if word and unicodedata.category(c)[0] == "M":
            word += "" if roman else c
        elif not c.isalnum():
            out.append(word)
            word = ""
        elif c in LATIN:
            word, roman = word + LATIN[c], True
        else:
            word, roman = word + c, c.isascii() and c.isalpha() or "LATIN" in unicodedata.name(c, "")
    text = " ".join(filter(None, [*out, word]))
    return "".join(unicodedata.normalize("NFD", c) if "\uac00" <= c <= "\ud7a3" else c for c in text)


def beside():
    """The phrases og reads past at either end of a text: how a place should be, that it is near, that it is looked for."""
    og = Path(os.environ["OG_SOURCE"])
    asides = json.loads((og / "catalog/categories.json").read_text(encoding="utf-8"))["asides"]
    how = [phrase for phrase, (says, _) in asides.items() if says != "about"]
    near = [line for line in (og / "src/parse/lattice/data/near.txt").read_text(encoding="utf-8").splitlines() if line[:1] != "#"]
    return {key(w) for line in [*how, *near] for w in line.split("|")} - {""}


BESIDE = beside()
LONGEST = max(map(len, BESIDE))
UNSPACED = ("CJK UNIFIED", "HIRAGANA", "KATAKANA", "THAI", "LAO", "KHMER", "MYANMAR")


@functools.lru_cache(1 << 20)
def plain(text):
    """What is left of a text without those phrases at its ends (`plain` in src/categories.rs), or the text if nothing is."""
    rest = whole = key(text)
    ends = lambda c: c == " " or unicodedata.name(c, "").startswith(UNSPACED)
    while rest:
        cuts = [i for i in range(len(rest) + 1) if i in (0, len(rest)) or ends(rest[i - 1]) or ends(rest[i])]
        start = next((rest[i:].strip() for i in reversed(cuts) if i <= LONGEST + 1 and rest[:i].strip() in BESIDE), None)
        end = next((rest[:i].strip() for i in cuts if len(rest) - i <= LONGEST + 1 and rest[i:].strip() in BESIDE), None)
        left = [r for r in (start, end) if r is not None]
        if not left:
            break
        rest = min(left, key=len)
    return rest or whole


@functools.lru_cache(1 << 21)
def spot(run):
    """FNV-1a, its high bits folded in."""
    h = 0x811C9DC5
    for byte in run.encode():
        h = (h ^ byte) * 0x01000193 & 0xFFFFFFFF
    return h ^ h >> 15


def runs(text):
    words = key(text).split()
    out = []
    for word in words:
        marked = f"<{word}>"
        out += [marked] + [marked[i : i + n] for n in range(1, 6) for i in range(len(marked) - n + 1) if marked[i : i + n] not in "<>"]
    out += [f"{a} {b}" for a, b in zip(words, words[1:])]
    return np.array([spot(run) for run in out] or [0])


class Student(torch.nn.Module):
    def __init__(self, sizes, buckets=BUCKETS, width=WIDTH):
        super().__init__()
        self.buckets = buckets
        self.table = torch.nn.EmbeddingBag(buckets, width, mode="mean", sparse=True)
        torch.nn.init.normal_(self.table.weight, std=0.1)
        self.heads = torch.nn.ModuleList([torch.nn.Linear(width, n) for n in sizes])

    def forward(self, bags):
        starts = np.cumsum([0] + [len(bag) for bag in bags[:-1]])
        body = self.table(torch.from_numpy(np.concatenate(bags) % self.buckets), torch.from_numpy(starts))
        return [head(body) for head in self.heads]


class Teacher:
    def __init__(self, path, threads=4):
        from transformers import AutoModel, AutoTokenizer

        torch.set_num_threads(threads)
        kept = torch.load(Path(path) / "heads.pt", weights_only=True)
        self.names, self.prompt = kept["names"], kept["prompt"]
        self.reader = AutoTokenizer.from_pretrained(path)
        self.body = AutoModel.from_pretrained(path, dtype=torch.float32).eval()
        wide = self.body.config.hidden_size
        self.heads = torch.nn.ModuleList([torch.nn.Linear(wide, max(1, len(n))) for n in self.names])
        self.heads.load_state_dict(kept["heads"])

    @torch.no_grad()
    def answers(self, texts, tasks=(0, 1)):
        order = sorted(range(len(texts)), key=lambda i: len(texts[i]))
        out = [np.zeros((len(texts), len(self.names[t])), np.float32) for t in tasks]
        for i in range(0, len(order), 128):
            at = order[i : i + 128]
            x = self.reader([self.prompt + texts[j] for j in at], padding=True, truncation=True, max_length=40, return_tensors="pt")
            hidden = self.body(input_ids=x["input_ids"], attention_mask=x["attention_mask"]).last_hidden_state
            mask = x["attention_mask"][..., None]
            mean = (hidden * mask).sum(1) / mask.sum(1)
            for slot, t in enumerate(tasks):
                out[slot][at] = torch.softmax(self.heads[t](mean), 1).numpy()
        return out


def train(texts, soft, hard, sizes, rounds=12, seed=1, buckets=BUCKETS, width=WIDTH, weight=None):
    """`soft` is the teacher's answer to each text, or None; `hard` its written label where it has one.
    `weight` is how much each text counts."""
    torch.manual_seed(seed)
    weight = torch.ones(len(texts)) if weight is None else torch.tensor(weight, dtype=torch.float32)
    model = Student(sizes, buckets, width)
    bags = [runs(t) for t in texts]
    told = 0.6 if soft else 1.0
    goals = []
    for task, size in enumerate(sizes):
        goal = torch.from_numpy(soft[task]).clone() if soft else torch.zeros(len(texts), size)
        for (of, j), share in hard.items():
            if of == task:
                goal[j] *= 1 - told
                goal[j, torch.tensor(list(share))] += told * torch.tensor(list(share.values()), dtype=torch.float32)
        goals.append(goal)
    opts = [torch.optim.SparseAdam(model.table.parameters(), lr=8e-3), torch.optim.Adam(model.heads.parameters(), lr=8e-3)]
    size = 512
    steps, done = rounds * (len(texts) // size + 1), 0
    for _ in range(rounds):
        for at in torch.randperm(len(texts)).split(size):
            # Up for the first tenth, then down to nothing.
            rate = 8e-3 * min(10 * (done + 1) / steps, (steps - done) / (0.9 * steps), 1)
            done += 1
            for opt in opts:
                opt.param_groups[0]["lr"] = rate
                opt.zero_grad()
            loss = 0.0
            for out, goal in zip(model([bags[j] for j in at.tolist()]), goals):
                each = torch.nn.functional.cross_entropy(out, goal[at], reduction="none")
                loss = loss + (each * weight[at]).sum() / weight[at].sum()
            loss.backward()
            for opt in opts:
                opt.step()
    return model.eval()


@torch.no_grad()
def answers(model, texts):
    return [torch.softmax(out, 1).numpy() for out in model([runs(t) for t in texts])]


def pressed(model, head, levels=3):
    """The table and one layer as whole numbers of a byte, with the one scale that turns them back. The table keeps only
    `levels` steps to each side of nothing: more runs with rough numbers beat fewer with fine ones for the same bytes."""
    table, layer = model.table.weight.detach().numpy(), model.heads[head].weight.detach().numpy()
    steps = [np.quantile(np.abs(table), clip) / levels for clip in (0.9999, 0.999, 0.99, 0.97)]
    a = min(steps, key=lambda a: ((np.clip(np.round(table / a), -levels, levels) * a - table) ** 2).mean())
    b = np.abs(layer).max() / 127
    whole = lambda x, by, most: np.clip(np.round(x / by), -most, most).astype(np.int8)
    return whole(table, a, levels), whole(layer, b, 127), float(a * b), model.heads[head].bias.detach().numpy()


def shares(pressed, texts):
    """What og computes from the file, so that it can be scored here."""
    table, layer, scale, bias = pressed
    out = np.zeros((len(texts), len(bias)), np.float32)
    for i, t in enumerate(texts):
        at = runs(t) % len(table)
        out[i] = layer.astype(np.float32) @ table[at].astype(np.float32).sum(0) * scale / len(at) + bias
    out = np.exp(out - out.max(1, keepdims=True))
    return out / out.sum(1, keepdims=True)


def write(pressed, names, least, path):
    """The file src/asks.rs reads: four counts, two numbers, the biases, the names, the layer, the table."""
    table, layer, scale, bias = pressed
    told = "\n".join(names).encode()
    head = np.array([len(table), table.shape[1], len(bias), len(told)], "<u4").tobytes() + np.array([least, scale], "<f4").tobytes()
    Path(path).write_bytes(head + bias.astype("<f4").tobytes() + told + layer.tobytes() + table.tobytes())


def main():
    ask = argparse.ArgumentParser()
    ask.add_argument("teacher")
    ask.add_argument("out")
    ask.add_argument("--hold", type=int, default=-1)
    ask.add_argument("--searches")
    a = ask.parse_args()
    teacher = Teacher(a.teacher)
    kind, sold, real = kinds(a.hold)[0], places(a.hold) + things(a.hold)[0], searches(a.searches)
    at = {t: i for i, t in enumerate(dict.fromkeys([t for t, *_ in kind] + [t for t, _ in sold] + [t for t, *_ in real]))}
    hard = {(0, at[t]): share for t, share, _ in kind} | {(1, at[t]): share for t, share, _ in real} | {(1, at[t]): share for t, share in sold}
    started = time.time()
    soft = teacher.answers(list(at))
    print(f"{len(at)} texts answered by the taught model in {time.time() - started:.0f} s", flush=True)
    started = time.time()
    model = train(list(at), soft, hard, [len(KINDS), len(PRESETS) + 1])
    out = Path(a.out)
    out.mkdir(parents=True, exist_ok=True)
    torch.save(model.state_dict(), out / "student.pt")
    (out / "names.json").write_text(json.dumps([KINDS, [*PRESETS, "none"]]), encoding="utf-8")
    print(f"student taught in {time.time() - started:.0f} s; as bytes {(BUCKETS * WIDTH + WIDTH * (len(KINDS) + len(PRESETS) + 1)) / 1e6:.1f} MB")


if __name__ == "__main__":
    main()
