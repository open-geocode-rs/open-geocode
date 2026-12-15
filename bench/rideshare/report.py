import csv
import itertools
import json
import sys
from math import ceil
from pathlib import Path
from urllib.parse import quote

DEADLINES = {"autocomplete": 100, "geocode": 150, "place_search": 150, "reverse": 50}
ROUTES = {"/autocomplete": (0, "autocomplete"), "/geocode": (1, "geocode"),
          "/places": (1, "place_search"), "/reverse": (2, "reverse")}
HEADER = (
    "serving_vcpus load_qps seed endpoint seconds requests offered_qps http_200 failures "
    "empty_200 invalid_200 deadline_ms on_time_200 valid_nonempty_on_time p50_ms p99_ms "
    "response_body_bytes og_mean_cores cgroup_limit_bytes stack_peak_bytes_since_launch pass"
).split()


def check(condition, message):
    if not condition:
        raise ValueError(message)


def schedule(run, pre, seconds, rate):
    with Path(__file__).with_name("cases.tsv").open(encoding="utf-8") as f:
        cases = list(csv.DictReader(f, delimiter="\t"))
    check(rate in (2670, 5340) and pre >= 0 and seconds > 0, "invalid trial")
    expected = [n * (rate // 2670) for n in (883, 252, 1535)]
    counts = {s: [0, 0, 0] for s in range(-pre, seconds)}
    slots = {}
    with (run / "schedule.tsv").open() as f:
        for i, row in enumerate(csv.DictReader(f, delimiter="\t")):
            ix, t = int(row["case_index"]), int(row["sched_us"])
            check(int(row["seq"]) == i and 0 <= ix < len(cases), f"bad schedule row {i}")
            url = row["path"]
            stream, op = ROUTES[url.partition("?")[0]]
            if stream == 1:
                case = cases[ix]
                route = "geocode" if case["kind"] == "addr" else "places"
                query = quote(case["lookup_text"], safe="")
                check(url.startswith(f"/{route}?q={query}&"), f"wrong lookup {i}")
            check(stream == 2 or url.endswith("&limit=5"), f"wrong limit {i}")
            counts[t // 1_000_000][stream] += 1
            slots[i] = (stream, t, ix, op)
    check(all(c == expected for c in counts.values()), "wrong per-second mix")
    return slots


def machine(run, total, seconds, hz):
    def counters(stamp):
        lines = (run / f"{stamp}.envoy").read_text().splitlines()
        return {key: int(value) for key, value in (line.split(": ") for line in lines)}

    start, end = counters("before"), counters("after")
    for key in ("cluster.og.upstream_rq_total", "http.ridegen.downstream_rq_total"):
        check(end[key] - start.get(key, 0) == total, f"{key} mismatch")
    retry = "cluster.og.upstream_rq_retry"
    check(end.get(retry, 0) == start.get(retry, 0), "proxy retried")
    lines = (run / "after.system").read_text().splitlines()
    check("oom_kill 0" in lines, "stack OOM")
    with (run / "cpu.csv").open() as f:
        samples = [(int(r["t_us"]), int(r["server_ticks"])) for r in csv.DictReader(f)]

    def ticks(at):
        for (t0, a), (t1, b) in itertools.pairwise(samples):
            if t0 <= at <= t1 and t1 > t0:
                return a + (at - t0) / (t1 - t0) * (b - a)
        raise ValueError("CPU samples do not span the trial")

    cores = (ticks(seconds * 1_000_000) - ticks(0)) / hz / seconds
    return [round(cores, 4), int(lines[2]), int(lines[1])]


class Metrics:
    def __init__(self):
        self.latencies = []
        self.success = self.empty = self.invalid = self.on_time = self.valid = self.size = 0

    def add(self, elapsed, status, validation, size, deadline):
        self.latencies.append(elapsed)
        self.size += size
        if status == "200":
            self.success += 1
            self.empty += validation == "empty"
            self.invalid += validation == "invalid"
            if elapsed <= deadline * 1000:
                self.on_time += 1
                self.valid += validation == "ok"

    def passed(self):
        return self.success == len(self.latencies) > 0 and self.on_time * 100 >= 99 * self.success

    def fields(self, seconds, op):
        self.latencies.sort()
        n = len(self.latencies)
        check(n, f"missing {op}")

        def percentile(p):
            pos = (n - 1) * p / 100
            left, right = self.latencies[int(pos)], self.latencies[ceil(pos)]
            return round((left + (right - left) * (pos - int(pos))) / 1000, 3)

        return [n, round(n / seconds, 3), self.success, n - self.success, self.empty,
                self.invalid, DEADLINES.get(op, ""), self.on_time, self.valid,
                percentile(50), percentile(99), self.size]


def report(run):
    meta = json.loads((run / "meta.json").read_text())
    rate, seconds = meta["target_qps"], int(meta["window_s"])
    slots = schedule(run, int(meta["pre_s"]), seconds, rate)
    first, last = (run / "affinity").read_text().split()[-1].split("-")
    cpus = int(last) - int(first) + 1
    stack = machine(run, len(slots), seconds, meta.get("tick_hz", 100))
    groups = {name: Metrics() for name in ["all", *DEADLINES]}
    with (run / "requests.csv").open() as f:
        reader = csv.reader(f)
        next(reader)
        for ep, t, sent, done, status, ix, seq, op, validation, size in reader:
            expected = slots.pop(int(seq), None)
            check(expected == (int(ep), int(t), int(ix), op), f"unmatched request {seq}")
            check(int(done) >= int(sent) >= int(t), f"bad timestamp {seq}")
            if int(t) >= 0:
                for group in (groups[op], groups["all"]):
                    group.add(int(done) - int(t), status, validation, int(size), DEADLINES[op])
    check(not slots, f"{len(slots)} missing completions")
    for op, group in groups.items():
        passed = group.passed()
        if op == "all":
            passed = all(groups[name].passed() for name in DEADLINES)
        yield [cpus, rate, meta["seed"], op, seconds, *group.fields(seconds, op),
               *(stack if op == "all" else [""] * 3), int(passed)]


if __name__ == "__main__":
    if len(sys.argv) < 2:
        sys.exit("usage: python3 report.py RUN [RUN ...]")
    rows = sorted(row for path in sys.argv[1:] for row in report(Path(path)))
    writer = csv.writer(sys.stdout, lineterminator="\n")
    writer.writerow(HEADER)
    writer.writerows(rows)
