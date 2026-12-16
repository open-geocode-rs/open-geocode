# Messy Streets

[og d8af9e05](https://github.com/open-geocode-rs/open-geocode/commit/d8af9e05122542d236b4debfc5ba6fb33038d385) used a 33.74 GB planet index with 715.6 million records and a 0.93 GB place table.
After warm-up, each of the 959 distinct inputs went to `/geocode` as free text.
Two inputs exceeded the default one-second lookup limit and were retried with `--lookup-timeout-ms 20000`.
Each response counted wherever its input appeared in the [3,000 gold rows](gold.jsonl).
CRR counts each row with at least one candidate.
The geohash scores use the first candidate.
