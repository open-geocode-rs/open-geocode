# AGENTS.md

The rules for every change to this repository, whoever writes it.
Review checks every section except "Working in this repository", as [`REVIEW.md`](REVIEW.md) sets out.

## Scope

- One problem per pull request.
  Count underlying problems, not linked issues.
  A side cleanup or a second fix gets its own pull request.
- A refactor lands in its own pull request, before the behavior change that needs it.
- A refactor is a behavior change until shown otherwise.
  It keeps every error path, default, condition and ordering, and it never edits or deletes an existing assertion.

## Comments

A comment stays only when it ships to a reader outside the code or a tool checks it.
`scripts/comment_lint.py` enforces this on the whole tree in the required `Lint` job.
Run it before you commit.

```sh
python3 -m venv .venv && .venv/bin/pip install tree-sitter==0.25.2 tree-sitter-rust==0.24.2
.venv/bin/python scripts/comment_lint.py
```

These stay, and nothing else.

- `// SAFETY:` on every `unsafe` block, stating the invariant that makes it sound.
  Clippy `undocumented_unsafe_blocks` enforces it.
- `///` docs that become OpenAPI.
  These are handler docs under `#[utoipa::path]` and docs on `ToSchema`, `IntoParams`, `ToResponse` and `OpenApi` types, fields and variants.
- `///` docs that become `--help`.
  These are docs on clap `Parser`, `Args`, `Subcommand` and `ValueEnum` types, fields and variants.
- `///` docs on the library's public API, which docs.rs shows.
  Only `open_geocode::api` and `open_geocode::Error` are public.
  Every other library module is `#[doc(hidden)]`, because it is public only for og's own binaries.
  A public function's doc carries an example, which `cargo test` runs.

Everything else fails the lint.
That includes plain `//` comments, `//!` module docs, license notes (attribution lives in `NOTICE`), and docs on private, `pub(crate)` or hidden items.

A doc that stays is a contract, and a test keeps it true.

- `contract/openapi.json` is committed and `cargo test contract` fails when the spec drifts.
- The help of `og` and `open-geocode` is committed under `contract/help/` and a snapshot test fails when it drifts.
  Regenerate both with `OG_UPDATE_CONTRACT=1 cargo test --all-features contract`.
- A public function's example runs as a doctest.
- `cargo doc` runs in `Lint`, so a public doc that links to a private item fails before it breaks docs.rs.

What a comment used to explain moves into code.

- Behavior forced by something we cannot reshape, such as a platform, a dependency, a vendor format or a protocol, gets a test that pins it.
  Name the test for the fact, so it fails the day the fact changes.
  `tower_http_compression_still_polls_bodies_past_their_end` in `src/http/server.rs` is the model.
- Our own surprising code gets a rename, an extracted function or a type that makes it obvious.
  When that fix is out of scope, name the symbol as `MUST KILL` in the pull request.
- `IMPORTANT`, `do not remove` and `do not change` claims become a type, a test or a check.
- Why a design was chosen over the alternatives tried, with the evidence, goes in [`DECISIONS.md`](DECISIONS.md).
  Change or delete its entry in the same pull request that changes the code.

A doc that stays must still say what the code does after the change.

## API summaries

First line of a handler's `///` doc comment becomes its OpenAPI `summary`: the
page title, sidebar label and overview row on the docs site. Write a label, not a
sentence. Verb and object, sentence case, at most 6 words, no trailing period.
Detail goes in the paragraphs below it.

Tag names are the sidebar's group labels: sentence case, `Geocoding`, not
`geocoding`.

```rust
/// Search addresses
/// Reverse geocode a point
/// Get a job
```

Not:

```rust
/// Geocode many addresses whose parts are already apart in one request.
```

## Code shape

- Reuse before writing.
  Search `src/` and `src/util/` for an existing function, constant, type or test helper, then the standard library and the crates already in `Cargo.lock`.
- One implementation of each idea.
  A second copy of a block becomes one helper used at every site.
  No second path to a result the code already computes, such as another parser, formatter, rounding, unit conversion or error mapping.
- Merge two pieces only when they mean the same thing.
  Their error text, NaN ordering, clamping, trimming and edge cases must match.
- A value is built from an existing constructor, `Default` or struct update syntax when one gives the same thing.
- Inline a single-use helper unless it hides a genuinely complex rule or has a clear name of its own.
  A wrapper that only forwards a call or renames it goes.
- No speculative code.
  No guard, option, parameter or edge case that nothing needs yet.
- A rule that keeps growing special-case branches, or a second boolean that must stay in sync with the first, becomes a domain type.
- Iterators, `?`, `let ... else` and `Option` or `Result` combinators replace hand-written loops and nesting that say the same thing.
- No clone or allocation that exists only to satisfy the borrow checker, above all in `src/search`, `src/parse` and the `src/pack` readers.
- Delete code the change makes dead, in the same pull request.
  No compatibility shim and no old and new path side by side, unless the public API needs one.
- Names use full words and the terms in [`GLOSSARY.md`](GLOSSARY.md), such as `reading`, `subject`, `stated_area` and `pass`.
  One name per thing.
  A name that needs a comment gets renamed.
- A magic number or code becomes a named constant, derived from what it depends on.
- A new dependency states why the standard library or an existing dependency is not enough.

## Types

- A tuple or array whose positions mean something becomes a struct with named fields.
- A `bool` or `Option` parameter whose meaning the call site cannot show becomes an enum or a named method.
- An invariant is checked when the value is built, so nothing checks it again later.
- A rule that only a comment or the caller's care enforces becomes a type, so the wrong order does not compile.
- Text becomes a `String` only where text is needed.
- Visibility is the narrowest that compiles.

## Errors

- Never swallow an error or report success on a failure.
  No `let _ =` on a `Result`, no catch-all returning a default and no fallback without a stated reason.
- The library returns `open_geocode::Error` through `thiserror`.
  Binaries and tooling use `anyhow`.
- The real error propagates through a typed error, never a sentinel value.
  Use `IoPathExt::at` or `Error::io_path` for path errors.
  `scripts/construct_lint.py` checks that only the error module constructs `Error::IoPath`.
- A message names what failed, the value rejected, the cause and the fix.
- A query, a CLI argument, an HTTP parameter or a Pack file returns an error and never panics.
  Panics are for broken internal invariants only, through an `expect` that names the invariant.
  Clippy denies `unwrap_used` and `panic` outside tests.

## Correctness

- Fix the whole class in one pull request.
  Grep every sibling site, such as the strict, street and lenient passes, forward and reverse, and the build and read side of a Pack section.
- Empty, zero and missing are three different states.
- Every added line is live.
  A new field has a reader, and a new flag is set somewhere.
  Rust denies dead code, unused variables and unreachable code.
- Verify what a helper does by reading it, never from its name.
- One source of truth.
  The Pack writer and reader share one definition, and a change to a serialized format bumps its version.
  `the_schema_moves_with_every_section` checks Pack section versions.
- Cache keys cover every input that shapes the output.
- Answers are deterministic.
  No `HashMap` iteration order reaches a result, and ties break on a stated key.

## Architecture

- Fix at the layer that owns the broken invariant, not where the symptom shows.
  Explain the mechanism, since "the failure went away" is not a cause.
- One implementation, in the module that owns the concept.
  No copies between the build and read sides.
- Validate untrusted input once, at its boundary.
  Inside, trust the types, with no second validation.
- Store state on the object whose lifetime matches it.
- Use the simplest mechanism the invariants allow.
  When a heuristic keeps collecting exceptions, redesign it.

## Unsafe and memory

- Every `unsafe` block has a `// SAFETY:` comment that states the invariant making it sound.
  Prefer a safe API when one exists.
- Every acquisition has its release at the same site, through a guard (`Drop`), armed before any fallible call.
- Every allocation has one owner, freed once.
  `every_stage_of_a_build_holds_its_memory_within_the_budget` checks the build stages against the memory budget.
- Sizes, offsets and counts from a Pack, a PBF or a register are adversarial.
  Check the total length before reading fields, check again after every re-slice, and widen before multiplying.
  Use `checked_*` and `try_from`, never a bare `as` on a size.
  These checks survive release builds, so `debug_assert!` does not count.
- No slice or pointer outlives its memory.
  Nothing borrowed from an mmapped Pack, a growable `Vec` or a reused buffer is held past it.
- Shared counters are atomics.
  A lock only counts if every accessor takes it.

## Security

- Validate untrusted input before any allocation or side effect, such as HTTP parameters, batch CSV and Pack headers.
- Clamp user-controlled limits, including negative, NaN and infinite values.
- A path from user input rejects empty, `.`, `..`, NUL and absolute paths.
- Security checks fail closed.

## Tests

- A test fails on main and passes with the change.
  Deleting any load-bearing line of the fix breaks at least one test.
- Every assertion can fail.
  Assert exact values, such as the exact record, error variant and message, never "is_ok" or "contains".
- Cover the variant matrix.
  That means every entry point the fix touches (`/geocode`, `/places`, `/reverse`, `/autocomplete`, batch, CLI), empty and zero and missing input, and limit boundaries (at the limit passes, one past fails).
- Add new cases beside existing tests; never change an existing test's input to the new case.
- Tests are hermetic.
  They use no network, and they clean up temp files even when an assertion fails.
  Write them under a `test_support::TempDir`.
- A test does not repeat a case another test already covers.
- Never delete, skip or loosen a test without a stated reason.
  Never route a test around a bug it exposed.
- A test checks what a caller sees, such as an answer, an error, a Pack section a reader decodes or a CLI exit.
  Driving a private planner, scorer or encoder with hand-built input is no test of a rule an end-to-end test already covers.
- Nothing pins internals.
  No byte counts, run counts, section or schema versions, private constants, table padding or record row ids, unless those bytes are the contract a reader depends on.
- No test of a derive, a constant, a one-line wrapper or a dependency's own behaviour.
- No `#[ignore]` probe that only prints.
  A measurement belongs in the bench tooling, not the test suite.
- A flaky test is fixed or deleted with a reason, never retried.

## Test corpora

- A test module builds each Pack once, in a `LazyLock`, and every test that only reads it shares it.
- A test builds its own Pack only when the build is what it tests, such as resume, spill, refusal, cancellation, calibration or changed inputs.
- A test that changes a Pack, a jobs directory or app state opens its own state over the shared Pack, or copies the Pack directory.
  It never rebuilds for that.
- In a shared corpus each test owns its ids, its spot on the map and its names.
  It asserts on its own records, never on counts over the whole Pack.
- A fixture holds the fewest records that show the behaviour.
  A size that is the point, such as a chunk boundary or a memory budget, comes from a test-only constant, not thousands of generated records.

## Test speed

- A test runs in under 1 s in a debug build, and a module's tests in under 10 s.
  A slower test needs a reason, and the reason is the work it checks, not its setup.
  A shared corpus counts toward its module, not toward the test that happens to build it first.
- No sleeps to wait for a state.
  Wait on the signal itself, and bind servers to port 0.
- Nightly, manual and release-please checks run the full engine suite on every supported platform.
  Engine pull requests run it on Linux x86_64, Linux ARM64 and Windows x86_64, with advisory coverage on Apple Silicon.
  The merge queue runs the selected Linux checks on the combined tree.
  Floating point maths and file handling differ between systems, so no module counts as the same everywhere.

## Lints

- `cargo fmt` and `cargo clippy --all-targets --all-features` pass.
- Every lint denies or is off.
  Nothing warns, because a warning is never fixed.
- A new lint is picked on its own, never enabled as a whole group.
- A justified exception is `#[expect(lint, reason = "...")]`, never `#[allow(...)]`.
  Clippy denies `allow_attributes` and `allow_attributes_without_reason`.

## Working in this repository

These are for authors only, and review does not check them.

- og uses edition 2024, minimum Rust 1.88, on the Rust version `rust-toolchain.toml` pins.
- Before you commit, run `cargo fmt`, both Clippy runs, `cargo test --all-features` and the comment lint.
- A pull request uses the template that matches its title's type, as [`CONTRIBUTING.md`](CONTRIBUTING.md) sets out.
- If you used AI, end the pull request with one `Models used:` line listing each distinct model, including those used by subagents.
  Copy the full model name, version and variant from the session or model selector.
  If you cannot verify the exact model, ask the contributor before posting.
  Never guess, shorten the name or substitute a tool or model family.
  After posting, verify the line against the confirmed names.
- Do not list AI agents as commit co-authors.
- Omit generated-by signatures, agent credits and promotional links from commits and pull requests.
- Before submitting a feature pull request, get maintainer approval in a GitHub issue.

### Build storage

- Check `git worktree list` before creating a worktree and reuse a suitable idle checkout when safe.
  Never disturb another task's edits or builds.
- For ordinary library tests run `cargo xtask test <filter>` from the root, or `cargo xtask test` for all library tests.
  Linked worktrees share a dependency pool while each checkout gets a distinct library test executable.
  The pool skips debug symbols and incremental compilation but keeps test assertions.
- Use ordinary Cargo with the checkout's own default target for binaries, integration tests, feature changes, debugging, path dependencies and required pre-commit checks.
  Those builds can still duplicate dependencies across worktrees.
  Never point ordinary Cargo commands at another checkout or the test pool.
  Explain any necessary custom target.
- Reuse datasets, fixtures and indexes unless independent inputs are part of the test.
  Keep experiments under `out/` in a task-specific directory.
- After a build, test or temporary worktree, run `cargo xtask storage audit` before handing off.
  Report local and shared sizes, any extra targets and cleanup candidates, including when there are none.
  Report custom paths separately.
- When retiring work, use `cargo xtask storage clean` to preview local package cleanup.
  Once all pool users are idle, `cargo xtask storage retire` previews retiring OG test outputs across the pool while keeping dependencies.
  When retiring an entire cache, use `cargo xtask storage reset local` or `cargo xtask storage reset pool` to preview all files including dependencies.
  All four commands are previews.
  Confirm every user of the selected directory is idle and review all listed files, including unrelated outputs.
  Show the exact command and targets and obtain explicit approval before deleting anything.
  Never clean another active worktree.
