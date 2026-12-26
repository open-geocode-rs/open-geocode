#!/usr/bin/env bash
# Moves the docs the site shows, on the docs-live branch, and leaves the push to the caller.
#   scripts/publish-docs.sh release v2.0.0              takes every docs file from the release
#   scripts/publish-docs.sh on-merge <before> <after>   adds the docs edits of merged pull requests labelled docs:publish-on-merge
set -euo pipefail

mode=$1
shift

commit() {
  git diff --cached --quiet || git commit --quiet --message "$1"
}

case $mode in
  release)
    tag=$1
    git switch --quiet docs-live 2>/dev/null || git switch --quiet --orphan docs-live
    git rm -r --quiet --ignore-unmatch .
    git checkout --quiet "$tag" -- docs contract/openapi.json CHANGELOG.md
    commit "docs: $tag"
    ;;
  on-merge)
    commits=$(git rev-list --reverse "$1..$2" -- docs)
    for merged in $commits; do
      labelled=$(gh api "repos/$GITHUB_REPOSITORY/commits/$merged/pulls" --jq 'any(.[].labels[]; .name == "docs:publish-on-merge")')
      [[ $labelled == true ]] || continue
      git switch --quiet docs-live
      if ! git diff --binary "$merged^" "$merged" -- docs | git apply --index --3way; then
        echo "::error::$merged edits docs the last release does not have. It goes live with the next release."
        exit 1
      fi
      commit "$(git log -1 --format=%s "$merged")"
    done
    ;;
  *)
    echo "Expected release or on-merge, got $mode" >&2
    exit 2
    ;;
esac
