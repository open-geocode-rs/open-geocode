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
