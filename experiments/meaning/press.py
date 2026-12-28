"""Write a taught letter table as the file og reads, with a fixture that proves og reads it the same.

    python3 press.py TABLE.pt OUT-FOLDER        # asks.bin.zst and asks-check.tsv
"""
import subprocess
import sys
from pathlib import Path

import torch

import student
from score import PRESETS
from shared import DATA, read, training
from table import LEVELS


def load(path):
    """The table, the names of its answers, and how sure it must be."""
    state = torch.load(path, weights_only=True)
    ids, least = state.pop("ids").tolist(), state.pop("least")
    buckets, width = state["table.weight"].shape
    model = student.Student([len(ids)], buckets, width)
    model.load_state_dict(state)
    return model.eval(), [[*PRESETS, "none"][k] for k in ids], least


def main():
    path, out = sys.argv[1], Path(sys.argv[2])
    model, names, least = load(path)
    small = student.pressed(model, 0, LEVELS)
    student.write(small, names, least, out / "asks.bin")
    subprocess.run(["zstd", "-19", "-q", "-f", "--rm", str(out / "asks.bin"), "-o", str(out / "asks.bin.zst")], check=True)
    # Lines it was taught on, never the frozen tests: this proves the reader, not the table.
    lines = [r["query"] for p in sorted((DATA / "train_things").glob("*.tsv")) for r in read(f"train_things/{p.name}")]
    texts = list(dict.fromkeys(student.plain(t) for t in lines[::31] + [r["query"] for r in training()][::200]))
    got = student.shares(small, texts)
    told = [f"{t}\t{names[g.argmax()]}\t{g.max():.3f}" for t, g in zip(texts, got)]
    (out / "asks-check.tsv").write_text("\n".join(told) + "\n", encoding="utf-8")
    print(f"{len(names)} answers, {len(texts)} texts to check, sure from {least:.4f}, {(out / 'asks.bin.zst').stat().st_size / 1e6:.2f} MB")


if __name__ == "__main__":
    main()
