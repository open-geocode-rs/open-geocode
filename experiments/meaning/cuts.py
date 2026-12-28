"""What the letter table knows after each letter that is typed.

    python3 cuts.py TABLE.pt ...

Scored on the half of the real test searches that settings are chosen by, none of which names a place, and on names of the
maps of Washington and Luxembourg.
"""
import os
import sys
import zlib
from pathlib import Path

import numpy as np
import torch

import student
import typed
from press import load
from score import NONE
from table import LEVELS, ask

HOME = Path(os.environ["OG_EXPERIMENT_DATA"])


def tests():
    asked = [r for r in typed.real(("en", "fr", "de")) if zlib.crc32(r[0].encode()) % 2 == 0]
    called = [n for m in ("dc", "lu") for n in typed.names(HOME / f"mind/{m}.jsonl", typed.MAPS[m][0], 500)]
    return asked, called


def report(name, small, ids, asked, called):
    print(f"{name}   ({len(asked)} searches, {len(called)} names)")
    for how in typed.CUTS:
        a = ask(small, ids, [student.plain(typed.cut(t, how)) for t, _ in asked])
        b = ask(small, ids, [student.plain(typed.cut(t, how)) for t in called])
        right = np.array([int(t) in w for t, (_, w) in zip(a[:, :NONE].argmax(1), asked)])
        three = np.array([bool(set(t) & w) for t, (_, w) in zip(np.argsort(-a[:, :NONE], 1)[:, :3].tolist(), asked)])
        sure, false = 1 - a[:, NONE], 1 - b[:, NONE]
        cells = []
        for let in (0.02, 0.05, 0.1, 0.2):
            least = np.quantile(false, 1 - let)
            cells.append(f"{(right & (sure > least)).mean():4.0%}")
        print(f"   {how:6} right first {right.mean():4.0%} in three {three.mean():4.0%} | right and sure, with 2, 5, 10, 20% of names taken for a kind: {' '.join(cells)}", flush=True)


def main():
    torch.set_num_threads(4)
    asked, called = tests()
    for path in sys.argv[1:]:
        model, told, _ = load(path)
        index = {p: i for i, p in enumerate([*typed.PRESETS, "none"])}
        report(path.split("/")[-1], student.pressed(model, 0, LEVELS), [index[n] for n in told], asked, called)


if __name__ == "__main__":
    main()
