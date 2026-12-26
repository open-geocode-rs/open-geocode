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


def affected(path):
    """Classify one input independently of which event triggered CI."""
    if path in {
        "README.md", "CONTRIBUTING.md", "GLOSSARY.md", "REVIEW.md",
        "DECISIONS.md", "AGENTS.md", "CHANGELOG.md", "Dockerfile", ".dockerignore",
    } or (path.startswith(("bench/", ".github/")) and path.endswith(".md")):
        return set()
    if path.startswith((".github/ISSUE_TEMPLATE/", ".github/PULL_REQUEST_TEMPLATE/")):
        return set()
    if path.startswith("docs/"):
        return {"docs"}
    if path.startswith("contract/"):
        return {"docs", "tests"}
    if path.startswith("tools/xtask/"):
        return {"tooling"}
    if path.startswith("bench/"):
        return {"bench"}
    if path == "LICENSE":
        return {"binary", "deps"}
    if path in {"about.toml", "about.hbs", "deny.toml", "NOTICE"}:
        return {"deps"}
    if path.startswith("catalog/"):
        if path.endswith(".py") or path in {"catalog/requirements.txt", "catalog/README.md"}:
            return {"catalog"}
        if path.startswith("catalog/upstream/"):
            return {"catalog", "tests"}
        return {"catalog", "binary", "storage"}
    if path.startswith(("tests/", "examples/", "fixtures/")):
        return {"tests"}
    if path.startswith("src/"):
        components = {"binary"}
        if path.startswith(("src/pack/", "src/builder/", "src/extsort/")):
            components.add("storage")
        if path in {
            "src/regions.rs", "src/categories.rs", "src/licences.rs",
            "src/builder/osm/poi.rs", "src/bin/og/regions.rs",
        }:
            components.add("catalog")
        return components
    if path.startswith(".github/workflows/") and not path.endswith(
        ("/ci.yml", "/size.yml", "/release.yml", "/crate-publish.yml")
    ):
        return {"workflows"}
    return {"full"}


def plan(paths, event, head=""):
    """Apply event policy to the union of all changed inputs."""
    components = set()
    for path in paths:
        components.update(affected(path))

    pr = event == "pull_request"
    queue = event == "merge_group"
    release = event in ("schedule", "workflow_dispatch") or (
        pr and head.startswith("release-please--")
    )
    full = release or not paths or "full" in components
    binary = full or "binary" in components
    engine = binary or "tests" in components
    bench = full or "bench" in components
    tooling = full or "tooling" in components
    return {
        "engine": engine,
        "rust": engine or bench or tooling,
        "tooling": tooling,
        "tooling_windows": tooling and (pr or release),
        "arm": engine and (not queue or "storage" in components or full),
        "desktop": engine and (pr or release),
        "release": release,
        "docs": (full or "docs" in components) and event != "push",
        "deps": (full or "deps" in components) and not queue,
        "bench": bench,
        "catalog": full or "catalog" in components,
        "package": release or (pr and full),
        "workflows": full or "workflows" in components,
        "size": binary and event in ("pull_request", "push"),
    }


def expected(flags):
    return {
        "changes": True, "lint": True, "docs": flags["docs"], "deny": flags["deps"], "licenses": flags["deps"],
        "minimum-rust": flags["engine"],
        "test-linux": flags["engine"], "test-linux-arm": flags["arm"],
        "tooling-windows": flags["tooling_windows"],
        "test-windows": flags["desktop"], "test-macos-release": flags["release"],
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
