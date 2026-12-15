# Benchmarks

| Benchmark | What it measures |
| --- | --- |
| [Speed](speed/) | Forward, reverse and autocomplete throughput on Utrecht addresses |
| [Rideshare](rideshare/) | Deadline compliance under a synthetic US and Canada workload |
| [Messy Streets](data/messy-streets/) | The 3,000 gold rows used for the README accuracy table |

## Reverse correctness

[Grade reverse answers by level](reverse/) against official Dutch records and OpenStreetMap outlines.
The grader and speed client use the same [engine endpoints](endpoints.json).
Neither throughput nor proximity to the original address determines this grade.

## Earlier Netherlands speed results

The [original country-scale harness](https://github.com/open-geocode-rs/open-geocode/tree/1d0d2654a025c9695065ff5cb423166c9c043fc6/bench) documents the November 2026 Netherlands comparison on 16 vCPUs and 64 GiB.
Its rates and memory figures use a different workload from Utrecht.
