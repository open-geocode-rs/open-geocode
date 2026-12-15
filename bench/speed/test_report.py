import csv
import unittest

from report import summarize


class ReportTest(unittest.TestCase):
    def setUp(self):
        with open("windows.csv") as f:
            self.rows = list(csv.DictReader(f))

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
