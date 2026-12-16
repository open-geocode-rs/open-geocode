import unittest
from pathlib import Path

from measure import record
from report import confirmed, floor, passes, table


class ReportTests(unittest.TestCase):
    row = dict(phase="confirm", target="100", seconds="10", ok="999", errors="1",
               p50_ms="1", p99_ms="99")

    def test_window_limits(self):
        self.assertTrue(passes(self.row))
        self.assertTrue(passes(dict(self.row, ok="990", errors="0")))
        for change in (dict(p99_ms="100"), dict(p99_ms="nan"), dict(seconds="9.9"),
                       dict(errors="2"), dict(ok="989", errors="0")):
            self.assertFalse(passes(self.row | change), change)

    def test_missing_latency_and_transport_errors(self):
        data = {"summary": {"total": 10}, "statusCodeDistribution": {"200": 1000, "500": 1},
                "errorDistribution": {"timeout": 1}, "latencyPercentiles": {"p50": .001}}
        row = record("og", "search", "forward", "confirm", 100, data, 0)
        self.assertEqual(row["errors"], 2)
        self.assertFalse(passes(dict(row, errors=0)))

    def test_consecutive_windows(self):
        self.assertEqual(confirmed([self.row] * 2 + [dict(self.row, p99_ms="88")]), (99.9, 1, 99))
        for change in (dict(target="99"), dict(phase="sample"), dict(errors="9")):
            with self.assertRaises(ValueError):
                confirmed([self.row, self.row, self.row | change, self.row])

    def test_floor_needs_three_clean_starts_at_one_size(self):
        starts = {f"floor-1x512-{i}": dict(cpus="1", mib="512", ready="1", exit="0", oom="0")
                  for i in (1, 2, 3)}
        rows = [dict(self.row, phase="floor", tag=tag) for tag in starts]
        self.assertEqual(floor(starts, rows), "1 vCPU / 512 MiB")
        with self.assertRaises(ValueError):
            floor(starts, rows[:2] + rows[:1])
        for change in (dict(oom="1"), dict(exit="1"), dict(ready="0"), dict(mib="768")):
            tag = rows[0]["tag"]
            with self.assertRaises(ValueError):
                floor(starts | {tag: starts[tag] | change}, rows)

    def test_recorded_results(self):
        report = list(table(Path(__file__).parent))
        for name in ("Forward", "Reverse", "Autocomplete"):
            rows = [line for line in report if line.startswith(f"| {name} |")]
            self.assertEqual(len(rows), 2)
            self.assertEqual(rows[0].count("req/s"), 3)
            self.assertEqual(rows[1].count("vCPU"), 3)
