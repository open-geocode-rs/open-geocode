import csv
import sys
from pathlib import Path
from statistics import median


def summarize(rows):
    for engine in ("og", "photon", "pelias"):
        for op in ("forward", "reverse", "complete"):
            for phase in ("confirm", "floor", "capacity"):
                if op == "complete" and phase != "confirm":
                    continue
                selected = [
                    r
                    for r in rows
                    if (r["engine"], r["op"], r["phase"]) == (engine, op, phase)
                ]
                last = selected[-3:]
                floor = phase == "floor"
                tags = (
                    ["small1", "small2", "small3"]
                    if floor
                    else ["wide" if phase == "confirm" else "small3"] * 3
                )
                if (
                    [r["tag"] for r in last] != tags
                    or len({r["offered"] for r in last}) != 1
                    or any(
                        r["verdict"] != "pass"
                        or int(r["seconds"]) != (6 if floor else 10)
                        or int(r["sent"]) != int(r["offered"]) * int(r["seconds"])
                        for r in last
                    )
                    or (floor and last[0]["offered"] != "100")
                ):
                    raise ValueError(f"Missing three passes for {engine} {op} {phase}")
                yield (
                    engine,
                    op,
                    phase,
                    last[0]["offered"],
                    median(float(r["achieved"]) for r in last),
                    max(float(r["p99_ms"]) for r in last),
                    max(float(r["lag99_ms"]) for r in last),
                    sum(int(r["errors"]) for r in last),
                )


if __name__ == "__main__":
    rows = []
    for path in sys.argv[1:] or ["windows.csv"]:
        with Path(path).open() as f:
            rows.extend(csv.DictReader(f))
    results = list(summarize(rows))
    out = csv.writer(sys.stdout)
    out.writerow(
        [
            "engine",
            "op",
            "phase",
            "offered",
            "median_achieved",
            "worst_p99_ms",
            "worst_lag99_ms",
            "errors",
        ]
    )
    out.writerows(results)
