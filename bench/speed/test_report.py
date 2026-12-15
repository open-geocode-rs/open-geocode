import csv
import unittest

from report import summarize


class ReportTest(unittest.TestCase):
    def setUp(self):
        with open("windows.csv") as f:
            self.rows = list(csv.DictReader(f))

    def test_archive(self):
        summary = list(summarize(self.rows))
        self.assertEqual(len(summary), 21)
        self.assertIn(
            ("og", "reverse", "confirm", "40000", 39985.637, 16.671, 0.249, 0), summary
        )

    def test_stale_pass_cannot_hide_late_dispatch(self):
        self.rows[-1]["lag99_ms"] = "2"
        with self.assertRaises(ValueError):
            list(summarize(self.rows))

    def test_missing_control(self):
        with self.assertRaises(ValueError):
            list(summarize([r for r in self.rows if r["engine"] != "control"]))

    def test_non_finite_lag(self):
        self.rows[-1]["lag99_ms"] = "NaN"
        with self.assertRaises(ValueError):
            list(summarize(self.rows))

    def test_incomplete_confirmation(self):
        self.rows.pop()
        with self.assertRaises(ValueError):
            list(summarize(self.rows))

    def test_late_client_invalidates_confirmation(self):
        self.rows[-1]["verdict"] = "client"
        with self.assertRaises(ValueError):
            list(summarize(self.rows))

    def test_mixed_rates(self):
        self.rows[-1].update(offered="151", sent="1510")
        with self.assertRaises(ValueError):
            list(summarize(self.rows))

    def test_repeated_start(self):
        for row in self.rows:
            if row["tag"] == "small2":
                row["tag"] = "small1"
        with self.assertRaises(ValueError):
            list(summarize(self.rows))
