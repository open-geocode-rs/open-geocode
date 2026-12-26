import os
from pathlib import Path
import subprocess
import tempfile
import unittest

SCRIPT = Path(__file__).with_name("publish-docs.sh")


class PublishDocs(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.repo = Path(temp.name, "repo")
        self.labels = Path(temp.name, "labels")
        tools = Path(temp.name, "bin")
        for directory in (self.repo, self.labels, tools):
            directory.mkdir()
        gh = tools / "gh"
        gh.write_text(f'#!/usr/bin/env bash\ncommit=${{2%/pulls}}\n[[ -e "{self.labels}/${{commit##*/}}" ]] && echo true || echo false\n')
        gh.chmod(0o755)
        self.env = {
            "PATH": f"{tools}{os.pathsep}{os.environ['PATH']}",
            "HOME": temp.name,
            "GITHUB_REPOSITORY": "owner/repo",
            "GIT_CONFIG_NOSYSTEM": "1",
            **{f"GIT_{role}_{key}": value for role in ("AUTHOR", "COMMITTER")
               for key, value in (("NAME", "Test"), ("EMAIL", "test@example.com"))},
        }
        self.git("init", "--quiet", "--initial-branch=main")
        self.first = self.merge("Release 1", {
            "docs/index.md": "one\ntwo\nthree\nfour\nfive\n", "docs/old.md": "old\n",
            "contract/openapi.json": "1\n", "contract/help/og.txt": "help\n",
            "CHANGELOG.md": "1\n", "src/lib.rs": "code\n",
        })
        self.git("tag", "v1.0.0")

    def git(self, *args):
        return subprocess.run(["git", *args], cwd=self.repo, env=self.env, check=True,
                              capture_output=True, text=True).stdout.strip()

    def merge(self, title, files, label=False):
        for name, text in files.items():
            path = self.repo / name
            if text is None:
                path.unlink()
            else:
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(text)
        self.git("add", "--all")
        self.git("commit", "--quiet", "--message", title)
        commit = self.git("rev-parse", "HEAD")
        if label:
            (self.labels / commit).touch()
        return commit

    def publish(self, *args):
        result = subprocess.run([SCRIPT, *args], cwd=self.repo, env=self.env, capture_output=True, text=True)
        self.git("switch", "--quiet", "--force", "main")
        return result

    def live(self):
        return {name: self.git("show", f"docs-live:{name}")
                for name in self.git("ls-tree", "-r", "--name-only", "docs-live").splitlines()}

    def test_a_release_replaces_the_live_docs_with_its_own(self):
        self.assertEqual(self.publish("release", "v1.0.0").returncode, 0)
        self.assertEqual(self.live(), {
            "docs/index.md": "one\ntwo\nthree\nfour\nfive", "docs/old.md": "old",
            "contract/openapi.json": "1", "CHANGELOG.md": "1",
        })
        self.merge("Release 2", {"docs/old.md": None, "docs/new.md": "new\n", "CHANGELOG.md": "2\n"})
        self.git("tag", "v2.0.0")
        self.assertEqual(self.publish("release", "v2.0.0").returncode, 0)
        self.assertEqual(self.live(), {
            "docs/index.md": "one\ntwo\nthree\nfour\nfive", "docs/new.md": "new",
            "contract/openapi.json": "1", "CHANGELOG.md": "2",
        })
        self.assertEqual(self.git("log", "--format=%s", "docs-live"), "docs: v2.0.0\ndocs: v1.0.0")

    def test_publishing_the_same_release_again_changes_nothing(self):
        self.publish("release", "v1.0.0")
        before = self.git("rev-parse", "docs-live")
        self.assertEqual(self.publish("release", "v1.0.0").returncode, 0)
        self.assertEqual(self.git("rev-parse", "docs-live"), before)

    def test_only_the_labelled_docs_edit_goes_live_between_releases(self):
        self.publish("release", "v1.0.0")
        self.merge("Unreleased", {"docs/index.md": "one\ntwo\nthree\nfour\nunreleased\n"})
        fixed = self.merge("Fix a typo", {
            "docs/index.md": "ONE\ntwo\nthree\nfour\nunreleased\n", "contract/openapi.json": "2\n",
        }, label=True)
        self.assertEqual(self.publish("on-merge", self.first, fixed).returncode, 0)
        self.assertEqual(self.live()["docs/index.md"], "ONE\ntwo\nthree\nfour\nfive")
        self.assertEqual(self.live()["contract/openapi.json"], "1")
        self.assertEqual(self.git("log", "-1", "--format=%s", "docs-live"), "Fix a typo")

    def test_unlabelled_docs_wait_for_the_release(self):
        merged = self.merge("Reword", {"docs/index.md": "reworded\n"})
        self.assertEqual(self.publish("on-merge", self.first, merged).returncode, 0)
        self.assertEqual(self.git("branch", "--list", "docs-live"), "")

    def test_an_edit_to_unreleased_docs_is_refused(self):
        self.publish("release", "v1.0.0")
        before = self.git("rev-parse", "docs-live")
        self.merge("Unreleased page", {"docs/next.md": "draft\n"})
        fixed = self.merge("Fix the unreleased page", {"docs/next.md": "fixed\n"}, label=True)
        result = self.publish("on-merge", self.first, fixed)
        self.assertEqual(result.returncode, 1)
        self.assertIn(f"::error::{fixed} edits docs the last release does not have.", result.stdout)
        self.assertEqual(self.git("rev-parse", "docs-live"), before)
