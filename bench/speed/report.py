import csv
import sys
from pathlib import Path
from statistics import mean, median

ENGINES = ("og", "photon", "pelias")
OPS = {"forward": "Forward", "reverse": "Reverse", "complete": "Autocomplete"}
START = "engine,tag,cpus,mib,cpuset,ready_ms,ready,exit,oom"
WINDOW = "engine,tag,op,phase,target,seconds,ok,errors,p50_ms,p99_ms,peak_bytes"


def read(path):
    with path.open() as file:
        return list(csv.DictReader(file))


def rate(row):
    return int(row["ok"]) / float(row["seconds"])


def passes(row):
    ok, errors, target = (int(row[k]) for k in ("ok", "errors", "target"))
    seconds, p50, p99 = (float(row[k]) for k in ("seconds", "p50_ms", "p99_ms"))
    return (target > 0 and seconds >= 10 and 0 <= p50 <= p99 < 100
            and rate(row) >= target * .99 and 0 <= errors * 1000 <= ok + errors)


def clean(start):
    return (start["ready"], start["exit"], start["oom"]) == ("1", "0", "0")


def size(start):
    return int(start["cpus"]), int(start["mib"])


def confirmed(rows):
    group = rows[-3:]
    if (len(group) != 3 or len({r["target"] for r in group}) != 1
            or not all(r["phase"] == "confirm" and passes(r) for r in group)):
        raise ValueError("Need three consecutive passing windows at one rate")
    return (median(map(rate, group)), median(float(r["p50_ms"]) for r in group),
            max(float(r["p99_ms"]) for r in group))


def floor(starts, rows):
    trials = {}
    for r in rows:
        if r["phase"] != "floor":
            continue
        start = starts[r["tag"]]
        if clean(start) and r["target"] == "100" and passes(r):
            trials.setdefault(size(start), set()).add(r["tag"])
    cpu, ram = min((c, m) for (c, m), tags in trials.items()
                   if tags == {f"floor-{c}x{m}-{i}" for i in (1, 2, 3)})
    memory = f"{ram // 1024} GiB" if ram % 1024 == 0 else f"{ram} MiB"
    return f"{cpu} vCPU{'s' if cpu > 1 else ''} / {memory}"


def summary(folder, engine):
    starts = {r["tag"]: r for r in read(folder / "starts.csv") if r["engine"] == engine}
    windows = [r for r in read(folder / "windows.csv") if r["engine"] == engine]
    runs = [starts[tag] for tag in ("search", "reverse")]
    if not all(clean(r) and size(r) == (16, 65536) and int(r["ready_ms"]) >= 0 for r in runs):
        raise ValueError(f"Invalid throughput starts for {engine}")
    result = {"Ready after start": f"{mean(int(r['ready_ms']) for r in runs)/1000:.2f} s"}
    peak = max(int(r["peak_bytes"]) for r in windows if r["tag"] == "search")
    result["Peak RAM (forward and autocomplete)"] = f"{peak / 2**30:.2f} GiB"
    for op, name in OPS.items():
        rows = [r for r in windows if r["op"] == op]
        tag = "reverse" if op == "reverse" else "search"
        rps, p50, p99 = confirmed([r for r in rows if r["tag"] == tag])
        result[name] = f"{rps:,.0f} req/s"
        result[name + " p50 / p99"] = f"{p50:.2f} / {p99:.2f} ms"
        result["floor " + name] = floor(starts, rows)
    return result


def table(folder):
    builds = {r["engine"]: r for r in read(folder / "imports.csv")}
    data = []
    for engine in ENGINES:
        build = builds[engine]
        minutes, seconds = divmod(round(int(build["elapsed_ms"]) / 1000), 60)
        data.append({"Index size": f"{int(build['index_bytes']) / 1e9:.3f} GB",
                     "Import time (8 vCPUs)": f"{minutes} min {seconds:02d} s",
                     **summary(folder, engine)})
    yield "| | **open-geocode** | Photon | Pelias |"
    yield "|---|---:|---:|---:|"
    for section, keys in (
        ("Build and startup", ["Index size", "Import time (8 vCPUs)", "Ready after start"]),
        ("Tested ceiling · 16 vCPUs, 64 GiB RAM", ["Peak RAM (forward and autocomplete)",
         *OPS.values(), *(name + " p50 / p99" for name in OPS.values())]),
        ("Floor at 100 req/s", ["floor " + name for name in OPS.values()]),
    ):
        yield f"| **{section}** | | | |"
        for key in keys:
            a, b, c = (record[key] for record in data)
            yield f"| {key.removeprefix('floor ')} | **{a}** | {b} | {c} |"


if __name__ == "__main__":
    folder = Path(sys.argv[1]) if len(sys.argv) > 1 else Path(__file__).parent
    print(*table(folder), sep="\n")
