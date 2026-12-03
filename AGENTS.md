# AGENTS.md

Instructions for coding agents working in this repository.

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
- An `#[allow(...)]` or `#[expect(...)]` stays only when its lint is pedantic, style-only or wrong for this code.

Review checks what the lint cannot.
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
