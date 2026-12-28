# Progress

- [x] PLAN.md, data/kinds.tsv, put.py, check.py
- [x] data/test.tsv and data/test_similar.tsv, frozen (hashes in PLAN.md)
- [x] data/train/*.tsv and data/words.tsv
- [x] train.py, evaluate.py; the frozen test was run once: results/fasttext-test.txt
- [x] **data/test_things.tsv is FROZEN** (1,007 lines, sha256 b98216c2…4175). Safe to read and score against.
- [x] scoring for any model: `score_answers(name, predictions, least)` in evaluate.py
- [x] data/train_things/*.tsv, 5,931 lines, one file a region
- [x] data/things.tsv (20,472 rows) and data/things_not.tsv (346)
- [x] data/words_exact.tsv (4,462 rows; 478 `none`)
- [x] check.py covers all of them: 0 faults
- [x] things_trial.py; frozen test run once: results/things-test.txt
- [x] parser trial: results/parser.txt (the experiment-only hook: results/parser-hook.patch)
- [x] **data/test_needs.tsv is FROZEN** (502 lines, 65 of them traps), before any line of data/needs.tsv was written:
      sha256 3b34a344821f0c437ce7b04d4f0ce54764ac9e63d11e0ad85184b3d150adf3e0
- [x] data/needs.tsv (14,280 rows, 200 needs, 61 languages, 1,237 rows of one country)
- [x] things_trial.py --needs; frozen test scored once: results/needs-test.txt
- [x] list corrections (notes, ambulance stations, drinking water, groceries, clashes with words.tsv); check.py: 0 faults
