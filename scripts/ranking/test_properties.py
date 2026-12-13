"""Exercise the regression checks without a production data file."""

import contextlib
import io
import json
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import register_properties as registers
import search_properties as live


class RegisterChecks(unittest.TestCase):
    def test_gain_does_not_hide_loss(self):
        before = {"r1": ("full", "exact"), "r2": ("full", "wrong")}
        after = {"r1": ("full", "near"), "r2": ("full", "correct")}
        for old in [before, dict(reversed(list(before.items())))]:
            flips = list(registers.changes(old, after))
            self.assertCountEqual([row[-1] for row in flips], ["gain", "loss"])

    def test_refactors_preserve_distances_even_when_both_answers_miss(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            row = {"cases": 1, "hit1": {"off": 1}, "median_distance_m": 705.2}
            data = {
                "cases": 1,
                "buckets_m": {"exact": 25, "correct": 100},
                "groups": {"r1/full/all": row},
            }
            (root / "planet-a-base.json").write_text(json.dumps(data))
            for bucket, distance, changed in [
                ("off", 705.2, False),
                ("off", 800, True),
                ("far", 61397.3, True),
            ]:
                row.update(hit1={bucket: 1}, median_distance_m=distance)
                (root / "planet-a-cand.json").write_text(json.dumps(data, sort_keys=True))
                with self.subTest(distance=distance), contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
                    self.assertFalse(registers.compare(root, root, "base"))
                    self.assertEqual(registers.compare(root, root, "base", unchanged=True), changed)

    def test_incompatible_rows_fail_closed(self):
        before = {"r1": ("full", "exact")}
        for after in [{}, {"r1": ("partial", "exact")}, {"r2": ("full", "exact")}]:
            with self.assertRaises(ValueError):
                list(registers.changes(before, after))

    def test_invalid_group_or_radius_cannot_count_as_a_pass(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "results.json"
            for radius, cases, counts in [
                (101, 1, {"exact": 1}),
                (100, 2, {"exact": 1}),
                (100, 1, {"exact": 1, "near": 1}),
                (100, 1, {"unknown": 1}),
                (100, 1, {"exact": 2, "near": -1}),
            ]:
                path.write_text(json.dumps({
                    "cases": cases,
                    "buckets_m": {"exact": 25, "correct": radius},
                    "groups": {"r1/full/all": {"cases": 1, "hit1": counts}},
                }))
                with self.subTest(radius=radius, cases=cases, counts=counts):
                    with self.assertRaises(ValueError):
                        registers.verdicts(path)


class LiveChecks(unittest.TestCase):
    def run_case(self, check, rows, endpoint="geocode"):
        out = io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(io.StringIO()):
            with patch.object(live, "cases", return_value=[(endpoint, {}, check)]):
                with patch.object(live, "fetch", side_effect=rows):
                    errors = live.run("unused", None)
        return errors, [json.loads(line)[2] for line in out.getvalue().splitlines()]

    def test_each_limit_protects_identity_mark_and_precision(self):
        first = dict(id="1", label="A", score=0.8, accuracy="rooftop")
        for change in [dict(id="2"), dict(fallback=True), dict(accuracy="centroid")]:
            errors, reasons = self.run_case("stable A", [[first]] * 4 + [[first | change]])
            self.assertEqual(errors, 1)
            self.assertIn("first answer changed", reasons[-1])

    def test_scores_can_rise_and_change_with_match_evidence(self):
        first = dict(id="1", label="A", score=0)
        second = dict(id="2", label="B", score=1)
        changed = second | {"score": 0.5, "match": {"street": "partial"}}
        for endpoint in ["geocode", "autocomplete", "places"]:
            pages = [[first, second], [first], [first, changed], [first, second], [first]]
            with self.subTest(endpoint=endpoint):
                errors, _ = self.run_case("stable A", pages, endpoint)
                self.assertEqual(errors, 0)

    def test_scores_follow_each_result_across_limits_and_positions(self):
        first = dict(id="1", label="A", score=0.2)
        second = dict(id="2", label="B", score=0.7, match={"street": "matched", "region": "partial"})
        third = dict(id="3", label="C", score=0.5)
        for endpoint in ["geocode", "autocomplete"]:
            for hit in [first, second]:
                changed = hit | {"score": 0.6}
                if hit is second:
                    changed["match"] = dict(reversed(list(second["match"].items())))
                last = [changed] if hit is first else [first, third, changed]
                pages = [[first], [first], [first, second, third], [first], last]
                with self.subTest(endpoint=endpoint, hit=hit):
                    errors, reasons = self.run_case("stable A", pages, endpoint)
                    self.assertEqual(errors, 1)
                    self.assertIn(f"score changed for {hit['id']}", reasons[-1])

    def test_every_score_is_a_finite_number_in_the_unit_interval(self):
        first = dict(id="1", label="A", score=0.8)
        for endpoint in ["geocode", "autocomplete"]:
            for value in [None, True, "0.5", float("nan"), float("inf"), -0.01, 1.01]:
                invalid = dict(id="2", label="B")
                if value is not None:
                    invalid["score"] = value
                with self.subTest(endpoint=endpoint, value=value):
                    errors, reasons = self.run_case("stable A", [[first]] * 4 + [[first, invalid]], endpoint)
                    self.assertEqual(errors, 1)
                    self.assertIn("invalid score for 2", reasons[-1])

    def test_empty_and_timed_out_answers_are_failures(self):
        errors, _ = self.run_case("stable A", [[], TimeoutError(), [], [], []])
        self.assertEqual(errors, 5)

    def test_marked_house_keeps_its_name_and_town(self):
        house = dict(id="1", name="100 Main Street", label="100 Main Street, Columbus",
                     fallback=True, score=0.4, context={"region": {"code": "US-PA"},
                                             "locality": {"name": "Columbus"}})
        self.assertTrue(live.holds("marked US-PA", house))
        self.assertFalse(live.holds("marked US-PA", house | {"name": "200 Main Street"}))
        errors, reasons = self.run_case("marked US-PA", [[house]] * 4 + [[house, house | {"id": "2"}]])
        self.assertEqual(errors, 1)
        self.assertIn("duplicate label", reasons[-1])


class AcceptanceChecks(unittest.TestCase):
    def test_same_id_different_query_remains_a_separate_case(self):
        rows = [dict(id="A", endpoint="geocode", params=query, kind="inside",
                     rule={"town": query}, cand="pass") for query in ("City", "Town")]
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "accept-cand.json").write_text(json.dumps(rows))
            issues = [{"meta": True}, {"key": "k", "verdict": "pass"}]
            (root / "ki-cand.jsonl").write_text("\n".join(map(json.dumps, issues)))
            before = registers.acceptance(root, "cand")
            self.assertEqual(len(before), 3)
            rows[1]["cand"] = "fail (name missing)"
            (root / "accept-cand.json").write_text(json.dumps(rows[::-1]))
            after = registers.acceptance(root, "cand")
            self.assertEqual(len(list(registers.changes(before, after))), 1)
            (root / "accept-cand.json").write_text(json.dumps(rows + rows))
            with self.assertRaises(ValueError):
                registers.acceptance(root, "cand")


class RegionSweep(unittest.TestCase):
    def test_misplaced_answer_requires_mark_and_missing_answer_fails(self):
        import sweep_properties as sweep
        cases = [{"kind": "swapped", "q": "A", "stated_region": "B"}]

        def result(region, fallback):
            return dict(key="A|swapped", status=200,
                        features=[dict(region=region, fallback=fallback)])

        for region, marked, expected in [("B", False, 0), ("C", True, 0), ("C", False, 1),
                                          (None, False, 1)]:
            self.assertEqual(len(list(sweep.failures(cases, [result(region, marked)]))), expected)
        for status in [200, 503]:
            rows = [dict(key="A|swapped", status=status, features=[])]
            self.assertEqual(len(list(sweep.failures(cases, rows))), 1)
        for rows in [[], [result("B", False)] * 2]:
            with self.assertRaises(ValueError):
                list(sweep.failures(cases, rows))


class ScoredChecks(unittest.TestCase):
    def test_both_forms_compare_independently_at_the_radius(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "rows.csv"
            path.write_text(
                "id,query,old text rank1_m,new text rank1_m,old structured rank1_m,new structured rank1_m\n"
                "example,q,100,100.1,inf,99.9\n"
            )
            before = registers.japan(path, "base")
            after = registers.japan(path, "cand")
            self.assertCountEqual([row[-1] for row in registers.changes(before, after)], ["loss", "gain"])

    def test_empty_missing_and_duplicate_outcomes_are_invalid(self):
        row = {"key": "one", "query": "a", "pass": True}
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "results.jsonl"
            for invalid in [[], [row, row], [row | {"pass": "false"}]]:
                path.write_text("\n".join(map(json.dumps, invalid)))
                with self.assertRaises(ValueError):
                    registers.scored(path, "cand")
            path.write_text(json.dumps(row))
            before = registers.scored(path, "base")
            path.write_text(json.dumps(row | {"query": "b"}))
            with self.assertRaises(ValueError):
                list(registers.changes(before, registers.scored(path, "cand")))
