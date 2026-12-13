# Search regression checks

Run `cargo test --all-features` on a normal checkout.
These tests build small Packs from synthetic records.
They vary the inputs that used to change the result, including field breaks, omitted and matching units, postcodes, directional suffixes, script variants and page sizes.
They also check name lookups, ordered cell ranges and repeated access to grouped addresses.
The tests do not need a server or a production Pack.

## Live checks

Run the following command against an already running local server with the December 8 planet Pack.
Use the port assigned to the run.
The example uses the candidate port on lane A.

```sh
python3 scripts/ranking/search_properties.py http://127.0.0.1:19812 > properties.jsonl
```

Each line contains the endpoint, the submitted parameters, a list of failures and the first label or error.
The check exits unsuccessfully for any failure, including an empty response or timeout.
Every result from `/geocode`, `/places` and `/autocomplete` must have a finite numeric score from 0 through 1.
A later result can have a higher score than an earlier one.
When only the requested limit changes, the same record ID with the same `match` evidence must keep its score, including the first result.
The check tracks records across positions and compares by ID alone when the response omits `match`.
Use `--group region`, `--group block` or another group from `--help` to isolate failures.
Run a full pass after a targeted fix.
Keep the server budget and Pack identifier with the results.
With a different data release, check the stored records and geography before updating expectations.

## Per-row checks

Use the same fixtures, row order and Pack for both runs.
Generate the per-row results once with the usual geocode bench tooling.
Keep main's frozen results read-only.
The first command checks the candidate against main.
The second protects improvements that main never had.

```sh
python3 scripts/ranking/register_properties.py "$MAIN_RESULTS" "$CANDIDATE_RESULTS"
python3 scripts/ranking/register_properties.py --source cand "$LAST_RESULTS" "$CANDIDATE_RESULTS"
```

The directories contain `planet-<register>-base.json` for main and `planet-<register>-cand.json` for each candidate.
Each case must have its own cohort.
The tab-separated output identifies register, row, form, old and new distance buckets and whether the row gained or lost.
A gain never cancels a loss.
A missing register, changed row set, changed form or incompatible radius also fails the check.
Recheck changed rows one at a time and record the actual first result.
An unresolved loss means this gate is still red.
Do not replace the reference with a worse run.

For a refactor, also compare every per-row metric, including top-five outcomes and the distance of a miss.
The default 100 m comparison cannot distinguish a nearby miss from an answer many kilometres away.
The following command reports both metric objects and exits unsuccessfully on any difference.

```sh
python3 scripts/ranking/register_properties.py --unchanged --source cand "$LAST_RESULTS" "$CANDIDATE_RESULTS"
```

## Town and issue checks

Keep the paired acceptance JSON and issue JSONL files in each run's planet directory.
Run both comparisons after the live suites finish.

```sh
python3 scripts/ranking/register_properties.py --acceptance "$MAIN_PLANET" "$CANDIDATE_PLANET"
python3 scripts/ranking/register_properties.py --acceptance --source cand "$LAST_PLANET" "$CANDIDATE_PLANET"
```

A case that passed and now fails, times out or gets skipped blocks the comparison.
The query, endpoint and rule distinguish town cases sharing an ID.
A comparison only protects cases that passed in the reference.
Inspect existing misses and errors separately.
CI exercises the checkers with synthetic inputs using `python3 -I -m unittest discover -s scripts/ranking`.
The live data stays outside CI.

## Region swaps

Run `python3 scripts/ranking/sweep_properties.py --exclude-country KR "$SWAP_CASES" "$PLANET/sweep-cand.jsonl"` with the source cases from `region-swap/main.jsonl`.
Every swapped query needs a nonempty reply with the requested region or an explicit fallback.
The checker rejects incomplete and duplicate result sets.
The country exclusion matches the frozen planet harness.

## Japan and other scored runs

The Japan score CSV contains the reference and candidate in one file.
Check the reference against the candidate by passing that file twice.
Check an earlier candidate by using its score CSV as the first file with `--source cand`.
Each form is judged independently at 100 metres, using the recorded first-answer distance.
The CSV reports a missing answer as infinity.

```sh
python3 scripts/ranking/register_properties.py --japan "$ROWS" "$ROWS"
python3 scripts/ranking/register_properties.py --japan --source cand "$PRIOR_ROWS" "$ROWS"
python3 scripts/ranking/register_properties.py --scored "$REFERENCE" "$RESULTS"
```

For other scored runs, export each harness verdict as one JSON object per line.
Use the same scorer, fixture and request arguments on both sides.
Supply a unique `key`, the `query` and a boolean `pass`.
Keep the fixture and response files for diagnosis.
A loss in any form fails the comparison, even when the total rises.
