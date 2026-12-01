# Parser comparison

The parser comparison from [PR #241](https://github.com/open-geocode-rs/open-geocode/pull/241) uses frozen Common Crawl inputs, blind annotations, and archived predictions from the default and Senzing libpostal models.

The archived Common Crawl replay requires a copy of `og-parser-benchmark.tar.zst`. The repository does not provide a public download link for this bundle. If you have a copy, verify the digest below before extracting it. It contains the corpus, predictions, scoring scripts, pinned Python requirements, and a checksum manifest. Use a Pack containing the parser weights to evaluate.

For a comparison you can run from this checkout with your own structured data, use the [exact field scorer](#exact-field-comparison-on-structured-sources).

Bundle SHA-256 `8974b343d982ff35a308a0b59d98a8742b4077e1508f78d5ab5adf8f513b021f`.

    cargo build --release --locked --example bench_embedded
    og_runner="$PWD/target/release/examples/bench_embedded"
    pack=/absolute/path/to/pack.ogp
    cd /path/to/og-parser-benchmark
    sha256sum -c SHA256SUMS
    python3 -m venv .venv
    .venv/bin/python -m pip install -r requirements.txt
    OG_BENCH_PYTHON="$PWD/.venv/bin/python" bash run.sh "$og_runner" "$pack" "$PWD/results"

The runner verifies the embedded weights and reports the runtime transition profile before labelling the inputs. The archived predictions let the same scorer compare all three systems without installing libpostal. For an OG diagnostic baseline on the same Pack, pass `--embedded-only` to the native runner to use the serialized weights without the runtime profile. See `results/score/results.json` for the available-annotation scores and `results/blind.json` for the blind-review estimates.

For a custom token-level benchmark, use `open-geocode parse bench --pack PACK --gold DIR` and add `--predictions DIR` to score stored baselines on the same rows.

## What the numbers mean

The web benchmark scores spans against field annotations from the source pages.
A website can put an entire civic address, including house number or unit, in
one street field. Recovery of the finer roles cannot be measured on those spans.
Dictionary coverage is a separate diagnostic. It looks up the supplied street name without removing digit-bearing words. When a page combines the street and house number, a coverage miss means the combined field did not match a dictionary name.
The runner's `--coverage` mode reads `id<TAB>street<TAB>town<TAB>region`.

The headline in `blind.json` estimates exact matches for displayed addresses
using the archived semantic review and equally weighting the 23 included
countries. The available-annotation scores are a separate measure. Runs on
this corpus that inform weight selection are development results. A separate
corpus is needed to verify generalization.

Report both aggregate and per-country changes, with counts of previously
correct parses that broke. Report coordinate-scored geocoding and latency
separately from parser accuracy. Use the same Pack and query set for coordinate
comparisons. Repeat close results and report the observed range when the first
result varies across runs.

## Exact field comparison on structured sources

Use `score_fields.py` with Python 3.11 or newer. Each gold row is an
independently structured source record rendered as a query.
The OG runner reads `id<TAB>query` and writes one top-ranked parse per JSON line.

    {"id":"register:17","query":"12 King Street, Bristol","source":"example-register","form":"comma","fields":{"house_number":"12","street":"King Street","locality":"Bristol"},"absent":["unit"]}

Use these field names where the source supports them: `house_number`, `unit`,
`street`, `locality`, `region`, `postcode`, and `country`. Supply a field only
if it is written and known from the source. List fields in `absent` only when
the query is known to omit them. An unknown field contributes no score.
Explicit absence has its own denominator. A whole-query exact match requires
that every supplied field and absence check succeeds.

OG is scored using its emitted pieces. The libpostal output maps `road` to
`street`, `city` to `locality`, and `state` to `region`. For `au-council`,
`suburb` can supply locality. For `jp-abr`, `city_district` can supply locality
and `suburb` can supply the register's `street` slot for town/chōme. Use those
source names only when the reference has that meaning. Matching folds case,
width, Latin accents, and punctuation. It preserves combining marks in other
scripts, including Japanese voicing marks and Indic vowel signs. Labels are compared as emitted, without
inferring hidden components from a coarser output field.

    python3 bench/parser/score_fields.py jobs gold.jsonl > jobs.tsv
    "$og_runner" --pack "$pack" < jobs.tsv > og.jsonl
    "$default_python" bench/parser/run_libpostal.py < jobs.tsv > default.jsonl
    "$senzing_python" bench/parser/run_libpostal.py < jobs.tsv > senzing.jsonl
    python3 bench/parser/score_fields.py score gold.jsonl \
      --model og og og.jsonl \
      --model libpostal-default libpostal default.jsonl \
      --model libpostal-senzing libpostal senzing.jsonl

Point the two Python variables at environments with their respective libpostal
builds and model data. Record the corpus hash, Pack fingerprint, OG revision
and runtime profile, and both libpostal builds and model versions. Freeze the
source records, known fields, and query forms before comparing predictions.
To measure regressions against a prior OG run, pass it as another `--model`
and name it with `--baseline`. The scorer requires every model to return a
prediction row for every gold ID and reports hashes, counts by source and
format, and paired fixes and regressions.
