import csv
import os
import subprocess as sp
import sys
import tempfile
import time
from contextlib import ExitStack
from pathlib import Path

import numpy as np

engine, tag = sys.argv[1:3]
cpu_sets = os.getenv("LOAD_CPUS", "2-3 4-5 6-7").split()
root = Path(os.environ["RESULTS"]) / engine
root.mkdir(exist_ok=True, parents=True)
log = root / "windows.csv"
group = Path("/sys/fs/cgroup") / (
    {"og": "utog", "photon": "utphoton", "pelias": "utrechtbench", "control": "utog"}[
        engine
    ]
    + ".slice"
)


def cpu():
    if engine == "control":
        return 0
    return int((group / "cpu.stat").read_text().split()[1])


def memory():
    if engine == "control":
        return 0
    return int((group / "memory.current").read_text())


def oom():
    if engine == "control":
        return 0
    return int(
        dict(
            line.split() for line in (group / "memory.events").read_text().splitlines()
        )["oom_kill"]
    )


def window(op, q, s, phase):
    url_file = (
        root.parent / "control.urls" if engine == "control" else f"{engine}-{op}.urls"
    )
    with ExitStack() as stack:
        files = [stack.enter_context(tempfile.TemporaryFile()) for _ in cpu_sets]
        epoch = time.time_ns() + 300000000
        procs = [
            sp.Popen(
                [
                    "taskset",
                    "-c",
                    cpus,
                    "target/release/shard",
                    url_file,
                    *map(str, [q, s, k, len(cpu_sets), epoch]),
                ],
                stdout=f,
            )
            for k, (cpus, f) in enumerate(zip(cpu_sets, files))
        ]
        time.sleep(max(0, (epoch - time.time_ns()) / 1e9))
        c = cpu()
        t = time.monotonic()
        mem = memory()
        while any(p.poll() is None for p in procs):
            time.sleep(0.025)
            mem = max(mem, memory())
        codes = [p.wait() for p in procs]
        if any(codes):
            raise RuntimeError(codes)
        cores = (cpu() - c) / 1e6 / (time.monotonic() - t)
        for f in files:
            f.seek(0)
        data = np.concatenate([np.fromfile(f, dtype="<u8") for f in files]).reshape(
            -1, 5
        )
    index, lag, us, status, h = data[data[:, 0].argsort()].T
    sent = q * s
    assert np.array_equal(index, np.arange(sent))
    http = ((status >= 200) & (status < 300)).sum()
    valid = (h != 0).sum()
    path = root / (op + ".ref")
    if phase == "base":
        assert sent == 4096 and valid == sent, (engine, op, valid)
        h.tofile(path)
    changed = 0
    if phase != "warm":
        ref = np.fromfile(path, dtype="<u8")
        changed = ((h != 0) & (h != ref[index % len(ref)])).sum()
    achieved = http / max(s, (index / q + us / 1e6).max())
    p50, p95, p99 = np.percentile(us, [50, 95, 99], method="inverted_cdf") / 1000
    dispatch = np.percentile(lag, 99, method="inverted_cdf") / 1000
    reason = []
    if dispatch >= 2:
        reason.append("client")
    if p99 >= 100:
        reason.append("latency")
    if valid < sent * 0.999:
        reason.append("response")
    if achieved < q * 0.99:
        reason.append("rate")
    if changed > sent * 0.001:
        reason.append("changed")
    if oom() != initial:
        reason.append("oom")
    verdict = "+".join(reason) or "pass"
    cols = [
        "engine",
        "tag",
        "op",
        "phase",
        "offered",
        "seconds",
        "sent",
        "achieved",
        "p50_ms",
        "p95_ms",
        "p99_ms",
        "lag99_ms",
        "cores",
        "peak_mib",
        "errors",
        "transport",
        "timeout",
        "http_4xx",
        "http_5xx",
        "malformed",
        "changed",
        "verdict",
    ]
    line = [
        engine,
        tag,
        op,
        phase,
        q,
        s,
        sent,
        round(achieved, 3),
        p50,
        p95,
        p99,
        dispatch,
        round(cores, 3),
        round(mem / 2**20, 1),
        sent - http,
        (status == 0).sum(),
        (status == 1).sum(),
        ((status >= 400) & (status < 500)).sum(),
        (status >= 500).sum(),
        http - valid,
        changed,
        verdict,
    ]
    with log.open("a") as f:
        w = csv.writer(f)
        if f.tell() == 0:
            w.writerow(cols)
        w.writerow(line)
    print(*line, flush=True)
    if "oom" in reason:
        raise MemoryError(tag)
    if p99 >= 100 or http < sent:
        time.sleep(2)
    return verdict


def speed(op):
    window(op, 512, 12, "warm")
    window(op, 512, 8, "base")

    def probe(q):
        verdict = window(op, q, 5, "probe")
        if "client" in verdict:
            time.sleep(1)
            verdict = window(op, q, 5, "retry")
        return verdict == "pass"

    rates = (1000, 2000, 4000, 8000, 16000, 32000, 40000)
    low, high = 0, rates[-1]
    for q in rates:
        if not probe(q):
            high = q
            break
        low = q
    while high - low > max(100, low * 0.09):
        q = ((low + high) // 100) * 50
        if probe(q):
            low = q
        else:
            high = q
    while low >= 100:
        for _ in range(2):
            for _ in range(3):
                verdict = window(op, low, 10, "confirm")
                if verdict != "pass":
                    break
            else:
                return
            if "client" not in verdict:
                break
            time.sleep(1)
        if "client" in verdict:
            raise RuntimeError(f"client could not confirm {op} at {low} req/s")
        low -= max(50, round(low * 0.08 / 50) * 50)
    raise RuntimeError("no valid rate")


initial = oom()
if engine == "control":
    window("reverse", 512, 8, "base")
    for _ in range(3):
        if window("reverse", int(sys.argv[3]), 6, "headroom") != "pass":
            raise RuntimeError("load generator failed control")
elif tag == "smoke":
    for op in ("forward", "reverse", "complete"):
        window(op, 512, 8, "base")
elif tag == "wide":
    for op in sys.argv[3:]:
        speed(op)
else:
    for op in ["forward", "reverse"]:
        window(op, 100, 5, "warm")
    good = [window(op, 100, 6, "floor") == "pass" for op in ["forward", "reverse"]]
    if not all(good):
        raise RuntimeError("100 req/s check failed")
    if tag == "small3":
        for op, q in zip(["forward", "reverse"], map(int, sys.argv[3:])):
            for _ in range(3):
                if window(op, q, 10, "capacity") != "pass":
                    raise RuntimeError(f"{op} failed at {q} req/s")
