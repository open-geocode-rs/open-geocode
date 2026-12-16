import json
import unittest

from ci import expected, plan, verify


class Selection(unittest.TestCase):
    def selected(self, paths, event="pull_request", head=""):
        return {name for name, run in plan(paths, event, head).items() if run}

    def test_readme_change_does_not_rebuild_the_engine(self):
        for event in ("pull_request", "merge_group", "push"):
            self.assertEqual(self.selected(
                ["README.md", "bench/data/messy-streets/README.md"], event
            ), set())

    def test_tools_and_embedded_catalog_data_are_distinct(self):
        self.assertEqual(self.selected(["catalog/catalog.py"]), {"catalog"})
        self.assertEqual(self.selected(["bench/speed/report.py"]), {"bench"})
        self.assertEqual(self.selected(["catalog/regions.json", "bench/rideshare/run.sh"]),
                         {"engine", "arm", "windows", "mac", "catalog", "bench", "size"})
        self.assertEqual(self.selected(["about.hbs"]), {"deps"})

    def test_engine_and_tests_have_different_distribution_costs(self):
        self.assertEqual(self.selected(["src/search/mod.rs"]),
                         {"engine", "arm", "windows", "mac", "size"})
        self.assertEqual(self.selected(["tests/og_cli.rs"]),
                         {"engine", "arm", "windows", "mac"})
        self.assertEqual(self.selected(["src/http/server.rs"], "push"),
                         {"engine", "arm", "size"})

    def test_merge_queue_keeps_linux_and_adds_arm_for_storage(self):
        self.assertEqual(self.selected(["src/search/mod.rs"], "merge_group"), {"engine"})
        self.assertEqual(self.selected(["src/pack/mod.rs"], "merge_group"), {"engine", "arm"})

    def test_unrecognized_inputs_and_missing_history_fail_safe(self):
        for paths in ([], ["unrecognized"], ["Cargo.lock"], ["rust-toolchain.toml"],
                      ["README.md", "Cargo.toml"], [".github/workflows/ci.yml"]):
            self.assertEqual(self.selected(paths), {
                "engine", "arm", "windows", "mac", "size", "package", "deps",
                "catalog", "workflows", "bench",
            })

    def test_release_checks_are_mandatory_even_for_changelog_changes(self):
        for event in ("pull_request", "schedule", "workflow_dispatch"):
            flags = plan(["CHANGELOG.md"], event, "release-please--branches--main")
            self.assertTrue(all(expected(flags).values()))
            self.assertTrue(flags["package"] and flags["mac"])


class Gate(unittest.TestCase):
    def setUp(self):
        jobs = expected(plan(["src/lib.rs"], "pull_request"))
        self.needs = {job: {"result": "success" if enabled else "skipped"}
                      for job, enabled in jobs.items()}
        self.needs["changes"]["outputs"] = {"expected": json.dumps(jobs)}

    def test_intentional_skips_pass(self):
        verify(self.needs)

    def test_unexpected_outcomes_block_merging(self):
        for result in ("skipped", "failure", "cancelled"):
            self.needs["test-windows"]["result"] = result
            with self.assertRaises(SystemExit):
                verify(self.needs)

    def test_missing_required_job_blocks_merging(self):
        del self.needs["test-linux"]
        with self.assertRaises(SystemExit):
            verify(self.needs)
