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
