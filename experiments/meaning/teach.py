"""Teach a small multilingual model what people want, from the hand-written files and real searches.

    python3 teach.py OUT --hold 0        # leave slice 0 out, to choose settings
    python3 teach.py OUT                 # everything, for the frozen tests

One encoder, one linear layer a question: the kind of place (hand-written), and the presets that have what a
text asks for. The second learns from the hand-written dishes, products and errands and from real searches
(POISS), whose answers are Overture categories; overture.txt says by hand which presets those are.
The frozen test files are never read here.
"""
import os
import argparse
import json
import sys
import time
from pathlib import Path

import torch

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / "fasttext"))
from heads import pairs
from shared import DATA, NOT_KINDS, read, slice_of, training

OG = Path(os.environ["OG_SOURCE"])
PRESETS = [p[0] for p in json.loads((OG / "catalog/categories.json").read_text(encoding="utf-8"))["presets"]]
KINDS = [k["kind"] for k in read("kinds.tsv")]


def things(hold):
    """(text, {preset: share}) from the food, product and errand lines; `none` is a target of its own."""
    out = []
    rows = [r for p in sorted((DATA / "train_things").glob("*.tsv")) for r in read(f"train_things/{p.name}")]
    listed = read("things.tsv") + read("needs.tsv") + read("goals.tsv")
    for r in rows:
        if slice_of(r) != hold:
            out += [(t, r["sold_at"]) for t in {r["query"], r["query"] if r["meant"] == "=" else r["meant"]}]
    out += [(r["word"], r["sold_at"]) for r in listed]
    names = {p: i for i, p in enumerate([*PRESETS, "none"])}
    shared = []
    for text, sold in out:
        at = [names[s] for s in sold.split("|") if s in names]
        # The first place named counts most: 1, 1/2, 1/3, made to add up to one.
        share = [1 / (i + 1) for i in range(len(at))]
        if at:
            shared.append((text, {a: s / sum(share) for a, s in zip(at, share)}))
    return shared, len(names)


def places(hold):
    """(text, {preset: share}) from the kind-of-place lines and words: a street, a town or a name is `none`."""
    from sought import WIDE

    at = {p: i for i, p in enumerate([*PRESETS, "none"])}
    preset = {k["kind"]: "none" if k["kind"] in NOT_KINDS else k["og preset"] for k in read("kinds.tsv")}
    exact = {(r["kind"], r["language"], r["word"]): r["presets"] for r in read("words_exact.tsv")} if (DATA / "words_exact.tsv").exists() else {}
    rows = [(t, preset[r["kind"]]) for r in training() if slice_of(r) != hold and r["kind"] not in WIDE
            for t in {r["query"], r["query"] if r["meant"] == "=" else r["meant"]}]
    for r in read("words.tsv"):
        named = exact.get((r["kind"], r["language"], r["word"]))
        if named or r["kind"] not in WIDE:
            rows.append((r["word"], named or preset[r["kind"]]))
    out = []
    for text, named in rows:
        got = [at[p] for p in named.split("|") if p in at]
        if got:
            out.append((text, {p: 1 / len(got) for p in got}))
    return out


def kinds(hold):
    rows = [r for r in training() if slice_of(r) != hold]
    return [(t, {KINDS.index(k): 1.0}, w) for t, k, w in pairs(rows, read("words.tsv"))], len(KINDS)


def searches(path, least=0.5):
    """(text, {preset: share}, about) of real searches; one mostly answered by unlisted categories is left out."""
    if not path:
        return []
    listed = {c: named for c, *named in map(str.split, (HERE / "overture.txt").read_text(encoding="utf-8").splitlines())}
    at = {p: i for i, p in enumerate(PRESETS)}
    kept = json.loads(Path(path).read_text(encoding="utf-8"))
    out = []
    for text, share, *about in kept["rows"]:
        got = {}
        for k, v in share.items():
            named = listed.get(kept["names"][int(k)], [])
            for i, p in enumerate(named):
                # The first preset of a category counts twice as much as each other one.
                got[at[p]] = got.get(at[p], 0) + v * (2 if i == 0 else 1) / (len(named) + 1)
        total = sum(got.values())
        if total >= least * sum(share.values()):
            out.append((text, {p: v / total for p, v in got.items()}, about))
    return out


def main():
    ask = argparse.ArgumentParser()
    ask.add_argument("out")
    ask.add_argument("--model", default="intfloat/multilingual-e5-small")
    ask.add_argument("--prompt", default="query: ")
    ask.add_argument("--hold", type=int, default=-1)
    ask.add_argument("--searches")
    ask.add_argument("--rounds", type=float, default=3)
    ask.add_argument("--rate", type=float, default=6e-5)
    ask.add_argument("--threads", type=int, default=4)
    a = ask.parse_args()
    from transformers import AutoModel, AutoTokenizer

    torch.manual_seed(1)
    torch.set_num_threads(a.threads)
    kind, n_kind = kinds(a.hold)
    sold, n_sold = things(a.hold)
    real = searches(a.searches)
    sold += places(a.hold)
    rows = [(t, 0, share, w) for t, share, w in kind] + [(t, 1, share, 1.0) for t, share in sold] + [(t, 1, share, 0.5) for t, share, _ in real]
    print(f"kinds {len(kind)}, things {len(sold)}, real searches {len(real)}", flush=True)
    reader = AutoTokenizer.from_pretrained(a.model)
    body = AutoModel.from_pretrained(a.model, dtype=torch.float32)
    # The word table is most of the weights and is good already; teaching the layers above it is far quicker.
    body.get_input_embeddings().weight.requires_grad_(False)
    wide = body.config.hidden_size
    heads = torch.nn.ModuleList([torch.nn.Linear(wide, n) for n in (n_kind, n_sold)])
    groups = [{"params": [p for p in body.parameters() if p.requires_grad], "lr": a.rate}, {"params": heads.parameters(), "lr": 2e-3}]
    opt = torch.optim.AdamW(groups, weight_decay=0.01)
    size = 64
    ids = [reader(a.prompt + t, truncation=True, max_length=40)["input_ids"] for t, *_ in rows]
    steps = int(len(rows) * a.rounds / size)
    plan = torch.optim.lr_scheduler.OneCycleLR(opt, [a.rate, 2e-3], total_steps=steps + 1, pct_start=0.1)
    done, started = 0, time.time()
    while done < steps:
        order = torch.randperm(len(rows)).tolist()
        # Lines of like length side by side waste no work on padding.
        blocks = [sorted(order[i : i + size * 50], key=lambda j: len(ids[j])) for i in range(0, len(order), size * 50)]
        batches = [b[i : i + size] for b in blocks for i in range(0, len(b), size)]
        for at in torch.randperm(len(batches)).tolist():
            if done >= steps:
                break
            batch = batches[at]
            longest = max(len(ids[j]) for j in batch)
            x = torch.tensor([ids[j] + [reader.pad_token_id] * (longest - len(ids[j])) for j in batch])
            mask = torch.tensor([[1] * len(ids[j]) + [0] * (longest - len(ids[j])) for j in batch])
            hidden = body(input_ids=x, attention_mask=mask).last_hidden_state
            mean = (hidden * mask[..., None]).sum(1) / mask.sum(1, keepdim=True)
            loss = 0.0
            for task in range(2):
                mine = [i for i, j in enumerate(batch) if rows[j][1] == task]
                if not mine:
                    continue
                goal = torch.zeros(len(mine), heads[task].out_features)
                for i, m in enumerate(mine):
                    for k, v in rows[batch[m]][2].items():
                        goal[i, k] = v
                weight = torch.tensor([rows[batch[m]][3] for m in mine])
                each = torch.nn.functional.cross_entropy(heads[task](mean[mine]), goal, reduction="none", label_smoothing=0.05)
                loss = loss + (each * weight).sum() / len(batch)
            opt.zero_grad()
            loss.backward()
            torch.nn.utils.clip_grad_norm_(body.parameters(), 1.0)
            opt.step()
            plan.step()
            done += 1
            if done % 100 == 0:
                spent = time.time() - started
                print(f"{done}/{steps} loss {loss.item():.3f}, {done * size / spent:.0f} lines a second, {spent / done * (steps - done) / 60:.0f} min left", flush=True)
    out = Path(a.out)
    out.mkdir(parents=True, exist_ok=True)
    body.save_pretrained(out)
    reader.save_pretrained(out)
    torch.save({"heads": heads.state_dict(), "names": [KINDS, [*PRESETS, "none"]], "prompt": a.prompt}, out / "heads.pt")
    print("saved", flush=True)


if __name__ == "__main__":
    main()
