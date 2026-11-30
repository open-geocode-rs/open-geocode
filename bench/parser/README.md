# Parser comparison

The parser comparison from [PR #241](https://github.com/open-geocode-rs/open-geocode/pull/241) uses frozen Common Crawl inputs, blind annotations, and archived predictions from the default and Senzing libpostal models.

Extract `og-parser-benchmark.tar.zst`. It contains the corpus, predictions, scoring scripts, pinned Python requirements, and a checksum manifest. Use a Pack containing the parser weights to evaluate.

Bundle SHA-256 `8974b343d982ff35a308a0b59d98a8742b4077e1508f78d5ab5adf8f513b021f`.

    cargo build --release --locked --example bench_embedded
    og_runner="$PWD/target/release/examples/bench_embedded"
    pack=/absolute/path/to/pack.ogp
    cd /path/to/og-parser-benchmark
    sha256sum -c SHA256SUMS
    python3 -m venv .venv
    .venv/bin/python -m pip install -r requirements.txt
    OG_BENCH_PYTHON="$PWD/.venv/bin/python" bash run.sh "$og_runner" "$pack" "$PWD/results"

The runner verifies that the parser uses the Pack’s embedded weights before labelling the inputs. The archived predictions let the same scorer compare all three systems without installing libpostal. See `results/score/results.json` for the available-annotation scores and `results/blind.json` for the blind-review estimates.

For a custom token-level benchmark, use `open-geocode parse bench --pack PACK --gold DIR` and add `--predictions DIR` to score stored baselines on the same rows.
