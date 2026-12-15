import csv
import math
import sys
from pathlib import Path
from statistics import median


def judge(row, killed=False):
    sent = int(row["sent"])
    failed = int(row["errors"]) + int(row["malformed"])
    if not all(
        math.isfinite(float(row[k])) and float(row[k]) >= 0
        for k in ("achieved", "p99_ms", "lag99_ms")
    ):
        raise ValueError("invalid timing or rate")
    reasons = []
    if float(row["lag99_ms"]) >= 2:
        reasons.append("client")
    if float(row["p99_ms"]) >= 100:
        reasons.append("latency")
    if failed * 1000 > sent:
        reasons.append("response")
    if float(row["achieved"]) < int(row["offered"]) * 0.99:
        reasons.append("rate")
    if int(row["changed"]) * 1000 > sent:
        reasons.append("changed")
    if killed:
        reasons.append("oom")
    return "+".join(reasons) or "pass"


def check_windows(windows, seconds, tags, target=None):
    if [r["tag"] for r in windows] != tags:
        raise ValueError(f"Expected trials {tags}")
    rate = int(windows[0]["offered"]) if target is None else target
    for row in windows:
        if (
            rate <= 0
            or int(row["offered"]) != rate
            or int(row["seconds"]) != seconds
            or int(row["sent"]) != rate * seconds
            or row["verdict"] != "pass"
            or judge(row) != "pass"
        ):
            raise ValueError(
                f"Invalid {row['engine']} {row['op']} {row['phase']} at {rate} req/s"
            )


def summarize(rows):
    for tag, rate in (("reduced", 22000), ("full", 42000)):
        controls = [
            r
            for r in rows
            if r["engine"] == "control" and r["phase"] == "headroom" and r["tag"] == tag
        ]
        check_windows(controls, 6, [tag] * 3, rate)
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
                check_windows(last, 6 if floor else 10, tags, 100 if floor else None)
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
