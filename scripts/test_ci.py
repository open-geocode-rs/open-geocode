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

    def test_docs_change_does_not_rebuild_the_engine(self):
        paths = ["docs/quickstart.md", "docs/guides/typescript.mdx"]
        self.assertEqual(self.selected(paths), {"docs"})
        for event in ("merge_group", "push"):
            self.assertEqual(self.selected(paths, event), set())

    def test_contract_change_asks_for_docs_on_the_pull_request(self):
        paths = ["contract/openapi.json"]
        self.assertEqual(self.selected(paths), {"docs", "engine", "rust", "arm", "desktop"})
        self.assertEqual(self.selected(paths, "merge_group"), {"engine", "rust"})
        self.assertEqual(self.selected(paths, "push"), {"engine", "rust", "arm"})

    def test_tools_and_embedded_catalog_data_are_distinct(self):
        self.assertEqual(self.selected(["catalog/catalog.py"]), {"catalog"})
        self.assertEqual(self.selected(["bench/speed/report.py"]), {"bench", "rust"})
        self.assertEqual(self.selected(["catalog/regions.json", "bench/rideshare/run.sh"]),
                         {"engine", "rust", "arm", "desktop", "catalog", "bench", "size"})
        self.assertEqual(self.selected(["about.hbs"]), {"deps"})

    def test_embedded_license_is_checked_as_code_and_license_metadata(self):
        self.assertEqual(
            self.selected(["LICENSE"]),
            {"engine", "rust", "arm", "desktop", "deps", "size"},
        )
        self.assertEqual(self.selected(["LICENSE"], "merge_group"), {"engine", "rust"})
        self.assertEqual(self.selected(["LICENSE"], "push"),
                         {"engine", "rust", "arm", "deps", "size"})

    def test_catalog_sources_used_by_rust_tests_do_not_trigger_binary_comparison(self):
        for file in ("geofabrik-outlines.json", "openaddresses.json"):
            with self.subTest(file=file):
                paths = ["catalog/upstream/" + file]
                self.assertEqual(self.selected(paths),
                                 {"engine", "rust", "arm", "desktop", "catalog"})
                self.assertEqual(self.selected(paths, "merge_group"),
                                 {"engine", "rust", "catalog"})

    def test_benchmark_rust_gets_repository_lints_without_engine_builds(self):
        for event in ("pull_request", "merge_group", "push"):
            self.assertEqual(self.selected(["bench/rideshare/src/main.rs"], event),
                             {"bench", "rust"})

    def test_xtask_uses_its_own_suite_without_rebuilding_the_engine(self):
        paths = ["tools/xtask/src/pool.rs"]
        self.assertEqual(self.selected(paths), {"rust", "tooling", "tooling_windows"})
        self.assertEqual(self.selected(paths, "merge_group"), {"rust", "tooling"})
        self.assertEqual(self.selected(paths + ["src/main.rs"]), {
            "engine", "rust", "desktop", "arm", "size", "tooling", "tooling_windows",
        })

    def test_mixed_changes_preserve_every_selected_check_in_either_order(self):
        paths = ["catalog/upstream/openaddresses.json", "LICENSE", "bench/rideshare/src/main.rs"]
        checks = {"engine", "rust", "arm", "desktop", "catalog", "deps", "size", "bench"}
        self.assertEqual(self.selected(paths), checks)
        self.assertEqual(self.selected(paths[::-1]), checks)

    def test_engine_and_tests_have_different_distribution_costs(self):
        self.assertEqual(self.selected(["src/search/mod.rs"]),
                         {"engine", "rust", "arm", "desktop", "size"})
        self.assertEqual(self.selected(["tests/og_cli.rs"]),
                         {"engine", "rust", "arm", "desktop"})
        self.assertEqual(self.selected(["src/http/server.rs"], "push"),
                         {"engine", "rust", "arm", "size"})

    def test_merge_queue_keeps_linux_and_adds_arm_for_storage(self):
        self.assertEqual(self.selected(["src/search/mod.rs"], "merge_group"), {"engine", "rust"})
        self.assertEqual(self.selected(["src/pack/mod.rs"], "merge_group"), {"engine", "rust", "arm"})

    def test_unrecognized_inputs_and_missing_history_fail_safe(self):
        for paths in ([], ["unrecognized"], ["Cargo.lock"], ["rust-toolchain.toml"], [".cargo/config.toml"],
                      ["README.md", "Cargo.toml"], [".github/workflows/ci.yml"]):
            self.assertEqual(self.selected(paths), {
                "engine", "rust", "arm", "desktop", "size", "package", "deps", "docs",
                "catalog", "workflows", "bench", "tooling", "tooling_windows",
            })

    def test_release_checks_are_mandatory_even_for_changelog_changes(self):
        for event in ("pull_request", "schedule", "workflow_dispatch"):
            flags = plan(["CHANGELOG.md"], event, "release-please--branches--main")
            skipped = {job for job, run in expected(flags).items() if not run}
            self.assertEqual(skipped, set() if event == "pull_request" else {"docs"})
            self.assertTrue(flags["package"] and flags["desktop"])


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
