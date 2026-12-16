"""Select CI work from the actual merge tree, including both sides of renames."""

import json
import os
from pathlib import Path
import re
import subprocess
import sys


def changed_paths(base):
    if not re.fullmatch("[0-9a-f]{40}", base):
        return []
    diff = subprocess.run(
        ["git", "diff", "--name-only", "--no-renames", "-z", base, "HEAD", "--"],
        stdout=subprocess.PIPE,
    )
    if diff.returncode:
        return []
    return [os.fsdecode(path) for path in diff.stdout.split(b"\0") if path]


def plan(paths, event, head=""):
    pr = event == "pull_request"
    queue = event == "merge_group"
    release = event in ("schedule", "workflow_dispatch") or (
        pr and head.startswith("release-please--")
    )
    full = release or not paths
    engine = deps = bench = catalog = workflows = size = arm = False
    for path in paths:
        if path in ("README.md", "CONTRIBUTING.md", "GLOSSARY.md", "REVIEW.md",
                    "DECISIONS.md", "AGENTS.md", "CHANGELOG.md") or (
            path.startswith(("bench/", "docs/", ".github/")) and path.endswith(".md")
        ):
            continue
        if path.startswith("bench/"):
            bench = True
        elif path.startswith("catalog/"):
            catalog = True
            if not (path.endswith(".py") or path.startswith("catalog/upstream/")
                    or path in ("catalog/requirements.txt", "catalog/README.md")):
                engine = size = arm = True
        elif path.startswith(("src/", "tests/", "examples/", "contract/", "fixtures/")):
            engine = True
            catalog |= path.startswith(("src/regions.rs", "src/categories.rs", "src/licences.rs",
                                        "src/builder/osm/poi.rs", "src/bin/og/regions.rs"))
            size |= path.startswith("src/")
            arm |= path.startswith(("src/pack/", "src/builder/", "src/extsort/"))
        elif path in ("about.toml", "about.hbs", "deny.toml", "LICENSE", "NOTICE"):
            deps = True
        elif path in ("Dockerfile", ".dockerignore"):
            continue
        elif path.startswith(".github/workflows/"):
            workflows = True
            if path.endswith(("/ci.yml", "/size.yml", "/release.yml", "/crate-publish.yml")):
                full = True
        elif path.startswith((".github/ISSUE_TEMPLATE/", ".github/PULL_REQUEST_TEMPLATE/")):
            continue
        else:
            full = True

    engine |= full
    flags = {
        "engine": engine,
        "arm": engine and (not queue or arm or full),
        "windows": engine and (pr or release),
        "mac": engine and (pr or release),
        "release": release,
        "deps": (deps or full) and not queue,
        "bench": bench or full,
        "catalog": catalog or full,
        "package": release or (pr and full),
        "workflows": workflows or full,
        "size": (size or full) and event in ("pull_request", "push"),
    }
    return flags


def expected(flags):
    return {
        "changes": True, "lint": True, "deny": flags["deps"], "licenses": flags["deps"],
        "test-linux": flags["engine"], "test-linux-arm": flags["arm"],
        "test-windows": flags["windows"], "test-macos-release": flags["release"],
    }


def verify(needs):
    required = json.loads(needs["changes"]["outputs"]["expected"])
    if set(needs) != set(required):
        sys.exit("The CI job list differs from the plan")
    for job, enabled in required.items():
        result = needs[job]["result"]
        if result != ("success" if enabled else "skipped"):
            sys.exit(f"{job} was {result}, expected to run: {enabled}")


if __name__ == "__main__":
    if sys.argv[1:] == ["plan"]:
        flags = plan(changed_paths(os.environ.get("BASE", "")),
                     os.environ["GITHUB_EVENT_NAME"], os.environ.get("GITHUB_HEAD_REF", ""))
        print(json.dumps(flags, indent=2))
        with Path(os.environ["GITHUB_OUTPUT"]).open("a", encoding="utf-8") as output:
            for key, value in flags.items():
                print(f"{key}={json.dumps(value)}", file=output)
            print(f"expected={json.dumps(expected(flags))}", file=output)
    elif sys.argv[1:] == ["verify"]:
        verify(json.loads(os.environ["NEEDS"]))
    else:
        sys.exit("Expected plan or verify")
