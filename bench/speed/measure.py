import csv
import json
import os
import subprocess
import sys
from pathlib import Path
from urllib.request import urlopen

from report import START, WINDOW, passes, rate

RESULTS = Path(os.environ.get("RESULTS", "."))
HERE = Path(__file__).resolve().parent
SIZES = {
    "og": [(1, 512), (1, 768), (1, 1024), (2, 1024), (2, 2048)],
    "photon": [(1, 4096), (2, 4096), (3, 4096), (4, 4096), (6, 6144), (8, 8192)],
    "pelias": [(1, 6144), (2, 6144), (3, 6144), (4, 8192), (6, 8192),
               (8, 8192), (8, 12288), (8, 16384)],
}


def record(engine, tag, op, phase, target, data, peak):
    counts = data["statusCodeDistribution"]
    ok = counts.get("200", 0)
    errors = sum(counts.values()) - ok + sum(data["errorDistribution"].values())
    times = data["latencyPercentiles"]
    values = (engine, tag, op, phase, target, data["summary"]["total"], ok, errors,
              *(times[k] * 1000 if times.get(k) is not None else float("nan") for k in ("p50", "p99")), peak)
    return dict(zip(WINDOW.split(","), values, strict=True))


def window(engine, tag, op, phase, seconds, target=0):
    floor = phase.startswith("floor")
    connections = 256 if phase == "confirm" else 64
    args = ["taskset", "-c", os.environ["LOADSET"], "oha", "--no-tui",
            "--worker-threads", "2" if floor else "8", "--output-format", "json",
            "--disable-compression", "-H", "Accept-Encoding: identity",
            "--urls-from-file", f"{engine}-{op}.urls", "-w", "-z", f"{seconds}s",
            "-c", str(connections), "-t", "2s" if floor else "10s"]
    if target:
        args += ["--latency-correction", "-q", str(target)]
    peak = 0
    memory = Path(os.environ["CGROUP"]) / "memory.current"
    with subprocess.Popen(args, stdout=subprocess.PIPE) as proc:
        while True:
            try:
                output, _ = proc.communicate(timeout=.05)
                break
            except subprocess.TimeoutExpired:
                peak = max(peak, int(memory.read_text()))
        if proc.returncode:
            raise subprocess.CalledProcessError(proc.returncode, args)
    row = record(engine, tag, op, phase, target, json.loads(output), peak)
    with (RESULTS / "windows.csv").open("a", newline="") as f:
        csv.writer(f, lineterminator="\n").writerow(row.values())
    print(engine, tag, op, phase, target, round(rate(row), 1), flush=True)
    return row


def measure(engine, tag, *ops):
    for op in ops:
        if tag.startswith("floor-"):
            window(engine, tag, op, "floor-warm", 8, 100)
            window(engine, tag, op, "floor", 10, 100)
            continue
        with open(f"{engine}-{op}.urls") as urls:
            for _ in range(3):
                with urlopen(next(urls).strip(), timeout=10) as response:
                    features = json.load(response)["features"]
                if not isinstance(features, list) or len(features) > (5 if op == "complete" else 1):
                    raise ValueError(f"Unexpected {engine} {op} response")
                if op == "reverse":
                    props = features[0]["properties"]
                    if props.get("layer", props.get("type")) not in ("address", "house"):
                        raise ValueError("Expected one address at the sample point")
        if tag == "smoke":
            row = window(engine, tag, op, "smoke", 2, 100)
            if row["errors"] or not row["ok"]:
                raise RuntimeError(f"Smoke request failed for {engine} {op}")
            continue
        window(engine, tag, op, "warm", 8)
        sample = rate(window(engine, tag, op, "sample", 5))
        step = 50 if sample < 10000 else 500
        target = max(step, round(.95 * sample / step) * step)
        for _ in range(7):
            if all(passes(window(engine, tag, op, "confirm", 10, target)) for _ in range(3)):
                break
            target -= max(step, round(.06 * target / step) * step)
            if target <= 0:
                raise RuntimeError(f"No passing rate for {engine} {op}")
        else:
            raise RuntimeError(f"No passing rate for {engine} {op}")


def find_floor(engine):
    pending = ["reverse", "forward", "complete"]
    for cpu, ram in SIZES[engine]:
        active = pending.copy()
        for trial in (1, 2, 3):
            tag = f"floor-{cpu}x{ram}-{trial}"
            result = subprocess.run(["bash", HERE / "engine.sh", engine, tag, str(cpu), str(ram), *active])
            if result.returncode == 3:
                active = []
                break
            result.check_returncode()
            with (RESULTS / "windows.csv").open() as f:
                active = [r["op"] for r in csv.DictReader(f) if r["engine"] == engine
                          and r["tag"] == tag and r["phase"] == "floor" and passes(r)]
            if not active:
                break
        pending = [op for op in pending if op not in active]
        if not pending:
            return
    raise RuntimeError(f"No passing size for {engine}: {pending}")


if __name__ == "__main__":
    if sys.argv[1] == "init":
        (RESULTS / "starts.csv").write_text(START + "\n")
        (RESULTS / "windows.csv").write_text(WINDOW + "\n")
    elif sys.argv[1] == "floor":
        find_floor(sys.argv[2])
    else:
        measure(*sys.argv[1:])
