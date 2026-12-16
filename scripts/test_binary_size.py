import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


class BinarySize(unittest.TestCase):
    def run_check(self, sizes, accepted="false"):
        with tempfile.TemporaryDirectory() as directory:
            pair = Path(directory, "comparison")
            pair.write_text(sizes, encoding="ascii")
            script = Path(__file__).with_name("binary_size.py")
            return subprocess.run(
                [sys.executable, "-I", script, pair, accepted],
                env={**os.environ, "GITHUB_STEP_SUMMARY": str(Path(directory, "summary"))},
                capture_output=True,
                text=True,
            )

    def test_exactly_one_percent_passes(self):
        self.assertEqual(self.run_check("10000000\n10100000\n").returncode, 0)

    def test_one_byte_over_fails_even_when_the_display_rounds_to_one_percent(self):
        result = self.run_check("10000000\n10100001\n")
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout, "::error::Binary grew by more than 1%. Reduce it or request accept:space.\n")

    def test_accept_space_allows_growth(self):
        result = self.run_check("100\n102\n", "true")
        self.assertEqual(result.returncode, 0)
        self.assertEqual(result.stdout, "Growth accepted by the accept:space label.\n")

    def test_acceptance_cannot_override_invalid_measurements(self):
        for sizes in ("0\n120\n", "100\n", "100\n-1\n", "100\n120\n130\n"):
            with self.subTest(sizes=sizes):
                result = self.run_check(sizes, "true")
                self.assertEqual(result.returncode, 1)
                self.assertEqual(result.stderr, "::error::Expected two positive binary sizes in bytes.\n")
