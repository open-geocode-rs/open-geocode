# Review rules

How to review a pull request in this repository, for any reviewer, human or AI.
The code rules live in [`AGENTS.md`](AGENTS.md), and this file does not repeat them.

## What to check

Check the diff against every section of `AGENTS.md` except "Working in this repository", which is for authors only.

## What to flag

- Only what the diff adds or changes.
  A problem that was already there is flagged only when the diff makes it worse or builds on it.
- Only what you are sure is real.
  When unsure, read more of the code, and if still unsure, leave it out.
- Every finding names the `AGENTS.md` rule it breaks, the exact lines and the change that fixes it.
- Before flagging reuse, search the whole repository, not only the diff.
  Name the existing code to use, by file and line.
- Before asking to merge two pieces, confirm they mean the same thing.
- On a refactor, compare error paths, defaults, conditions and ordering against the old code.

## What not to flag

- Anything the required checks already enforce, such as formatting, Clippy, the comment lint, the contract snapshots and the tests.
- Taste that no rule in `AGENTS.md` covers.
- A point already answered on the pull request, unless the code changed since.

## Resolving findings

Every finding is a review thread, and an open thread blocks the merge.
A thread closes when the code is fixed, or when a reply says why it stays.
