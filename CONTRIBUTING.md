# Contributing to og

Submit fixes, performance improvements, documentation and maintenance changes directly, but get maintainer approval in a GitHub issue before submitting a new feature.

Every og pull request states what it changes and how it moves accuracy, time and space against main.

## Writing a pull request

- Put one sentence on each line.
- Use plain words.
  Name the query, the function, the Pack section; never "improves search".
- Start from what a user sees, then explain the mechanism that causes it.
- Say what you did not check.
  An honest gap is worth more than a vague pass.
- Title: a conventional commit in plain words, such as `fix(search): a house number with a letter finds its address`.
  release-please builds the changelog from it.
- Use the words in [`GLOSSARY.md`](GLOSSARY.md): Pack, record, layer, reading, subject, stated area, pass, typo tier.

## Choosing a template

Pick the template that matches the title's type.
Open the pull request with `?template=<name>.md` added to the compare URL, or paste the template by hand from [`.github/PULL_REQUEST_TEMPLATE/`](.github/PULL_REQUEST_TEMPLATE/).

| Type | Use it when | Impact block |
| --- | --- | --- |
| `fix` | An answer, an error or a crash is wrong | Yes |
| `feat` | A user can do something they could not before | Yes |
| `perf` | Answers stay the same; time or space changes | Yes |
| `refactor` | Code moves; answers, time and space stay the same | Yes |
| `chore` | CI, docs, fixtures, the catalog, or a dependency off the query path | No |

A change to the builder or the Pack format uses `fix`, `feat` or `perf`, and sets **Rebuild needed** to yes.
A dependency bump that touches the query path, such as `fst`, uses `perf`, not `chore`.

## Impact and Downsides

Every template except `chore` ends with these two sections.
Every row is filled.
A row that does not change says so, and why.
The numbers come from main and the pull request run on the same Pack, the same machine and the same fixture registers.
Any numbers stated in an issue or a pull request give every build and run flag with its value.
That means the input `.osm.pbf` files and their date, whether OpenAddresses was included (`--openaddresses` or `--openaddresses-zip`), `--qrank`, `--memory-budget-mb`, the threads (`RAYON_NUM_THREADS`) and the og commit.
Give each flag with its value, and state any flag not used as absent, for example `--memory-budget-mb 8192`, `--qrank` absent.
OSM alone is thin on addresses, so leaving the OpenAddresses flag off changes the results drastically.
Numbers without their flags cannot be compared.

## Docs

The pages at [opengeocode.com/docs](https://opengeocode.com/docs/) are the Markdown files in [`docs/`](docs/).
Change them in the same pull request as the code they describe.
They wait on main and go live together, once a release has its binaries.

A pull request that changes the HTTP API or a command's help also changes `docs/`, or the `Docs` check fails.
Rewording an API description does not count, because the site makes the API reference from `contract/openapi.json`.
A maintainer can add `accept:no-docs` when there is nothing to write, then rerun the check.

A maintainer adds `docs:publish-on-merge` before merging a docs fix that should not wait for a release.
Only that pull request's edits under `docs/` go live, on top of the docs of the last release.

To read your pages on the site before you push, clone [open-geocode-live](https://github.com/open-geocode-rs/open-geocode-live) and run this in its `site/` directory.

```sh
bun install
ENGINE_DIR=/path/to/open-geocode bun run sync
bun run dev
```

## Code rules

Every change follows the rules in [`AGENTS.md`](AGENTS.md), whoever writes it.

## What CI runs

Use a conventional title such as `fix(search): match accented town names`.
Editing the title reruns the title check without rebuilding the engine.
First-time contributors still need approval before their pull request workflows run.

`CI passed` checks that each job selected by [the change planner](scripts/ci.py) succeeded.
Documentation alone skips the engine matrix.
Changes to `docs/` or `contract/` build the site from them and check its links.
Changes confined to `tools/xtask/` run the repository Rust lints and tooling checks on Linux, with separate Windows tooling tests on pull requests.
Changes to `.cargo/config.toml` trigger full validation because Cargo reads it for the entire repository.
Catalog files embedded in Rust still run it.
Engine pull requests test Linux x86_64, Linux ARM64 and Windows x86_64, with a separate advisory run on Apple Silicon.
The merge queue checks the combined tree on Linux and adds ARM64 for storage, builder and shared build changes.
Nightly runs, manual CI runs and release-please pull requests require all four platforms.
Intel Mac users can build from source, but releases no longer include an Intel Mac archive.

Local builds, CI, releases and the Docker image all use the Rust version in [`rust-toolchain.toml`](rust-toolchain.toml).
Dependabot proposes each new version, and that pull request also fixes the lints it adds.
The minimum Rust for people who install from crates.io is separate: it is `rust-version` in [`Cargo.toml`](Cargo.toml), and CI compiles og on it.
Raise it in the pull request whose code needs the newer version.

`Binary size` compares the Linux musl distribution with the pull request base.
Growth above 1% needs a maintainer to add `accept:space`.
Adding or removing that label checks the saved measurements again.
If the base, head or toolchain has changed, or the measurements have expired, CI rebuilds the missing measurements automatically.
Other labels do not restart builds.

The End to end workflow reports warm HTTP lookup times on the Monaco smoke fixture.
Use the [benchmark suites](bench/) for performance claims.

## Atom producer tests

The atom producer tests require `osmium` 1.19.0 with libosmium 2.23.0 on `PATH`.
On Ubuntu, install `libboost-program-options-dev`, `libbz2-dev`, `libexpat1-dev`, `liblz4-dev`, `nlohmann-json3-dev`, and `zlib1g-dev`.
On macOS, install `boost` and `nlohmann-json` with Homebrew.
On Windows, use the x64 vcpkg libraries and CMake options in [the CI workflow](.github/workflows/ci.yml).
With a C++ compiler, CMake and Python 3.12 or later, run `python3 scripts/install_test_osmium.py /path/to/osmium` and add that directory's `bin` to `PATH` before running the tests.

## Review

CodeRabbit reviews every pull request that is ready for review, as [`REVIEW.md`](REVIEW.md) sets out.
A draft is not reviewed until it is marked ready.
Every finding is a review thread, and an open thread blocks the merge until the code is fixed or a reply says why it stays.
Then a maintainer reviews it.

## Licence

open-geocode is licensed under the [Apache License 2.0](LICENSE).
By opening a pull request, you agree that your contribution is licensed under it too.
