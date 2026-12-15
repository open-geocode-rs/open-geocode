import csv
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

from report import HEADER, Metrics, report


class ReportTests(unittest.TestCase):
    def test_deadline_includes_boundary_and_counts_empty_separately(self):
        group = Metrics()
        for _ in range(98):
            group.add(50_000, "200", "ok", 1, 50)
        group.add(50_000, "200", "empty", 1, 50)
        group.add(50_001, "200", "ok", 1, 50)
        self.assertTrue(group.passed())
        self.assertEqual((group.on_time, group.valid), (99, 98))
        group.add(100, "503", "error", 0, 50)
        self.assertFalse(group.passed())

    def test_one_late_place_fails_even_when_the_total_meets_99_percent(self):
        operations = ["autocomplete"] * 97 + ["reverse", "geocode", "place_search"]
        slots = {i: (0, 0, i, op) for i, op in enumerate(operations)}
        with TemporaryDirectory() as directory:
            run = Path(directory)
            (run / "meta.json").write_text('{"target_qps":100,"window_s":1,"pre_s":0,"seed":1}')
            (run / "affinity").write_text("17-31")
            with (run / "requests.csv").open("w") as f:
                f.write("ep,sched_us,sent_us,done_us,status,case_index,seq,op,validation,bytes\n")
                for i, op in enumerate(operations):
                    elapsed = 150001 if op == "place_search" else 1
                    f.write(f"0,0,0,{elapsed},200,{i},{i},{op},ok,1\n")
            with patch("report.schedule", return_value=slots), patch("report.machine", return_value=[1, 2, 3]):
                rows = {row[3]: dict(zip(HEADER, row, strict=True)) for row in report(run)}
        self.assertEqual(rows["all"]["on_time_200"], 99)
        self.assertEqual(rows["all"]["pass"], 0)
        self.assertEqual(rows["place_search"]["pass"], 0)

    def test_archive(self):
        with Path(__file__).with_name("results.csv").open() as f:
            reader = csv.DictReader(f)
            self.assertEqual(reader.fieldnames, HEADER)
            trials = {}
            for row in reader:
                key = tuple(int(row[k]) for k in ("serving_vcpus", "load_qps", "seed"))
                trial = trials.setdefault(key, {})
                self.assertNotIn(row["endpoint"], trial)
                trial[row["endpoint"]] = row
        self.assertEqual(len(trials), 16)
        for (_, rate, _), trial in trials.items():
            total = trial.pop("all")
            self.assertEqual(set(trial), {"autocomplete", "geocode", "place_search", "reverse"})
            self.assertEqual(int(total["requests"]), 60 * rate)
            for field in ("requests", "http_200", "failures", "on_time_200", "response_body_bytes"):
                self.assertEqual(sum(int(r[field]) for r in trial.values()), int(total[field]))
            self.assertEqual(total["pass"], min(r["pass"] for r in trial.values()))
