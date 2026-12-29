# What a text asks for

`asks.bin.zst` is the table `src/asks.rs` reads when no listed phrase matches a search: runs of one to five letters in, kinds of place out.
`asks-check.tsv` holds texts with the answer the table gave where it was taught, and a test reads each again in Rust.
og reads past the words of `../asides.tsv` before it looks for names, the list or the table.

Everything it was taught comes from a published source.
None of it was written for og, and none of it is collected from the people who use og.

- The training part of POISS: real searches for points of interest in 7 languages with what personal data they held removed (`amazon/poiss` on Hugging Face, Apache-2.0).
  Its terms ask to cite: Maritan et al., "POISS: A Large-Scale Multilingual Dataset for Point-of-Interest Search", EMNLP 2026.
- The words map makers wrote for each kind of place, in the iD tagging schema and in Organic Maps, and the phrases of `../sought.tsv`, which are those of them and of POISS that people searched with.
- Names that ask for no kind: towns and regions in all languages of Natural Earth, which is in the public domain, and names of streets in the addresses of Overture Maps.

Every text was also taught cut off at two places drawn at random, with the answers of the whole, since most searches og sees are half typed.
What a beginning was taught is then the mean of all it may become.
A town counts the more the more often the real searches hold its name, up to 80 times, since those searches always put it beside a kind.

A text surely asks for a kind when all kinds together have the share at which 2% of towns and streets it was not taught are taken for one, and the likeliest has a tenth.

The scripts are on the branch `experiment/fasttext`, in `experiments/meaning`.
`table.py` teaches and scores on searches that were left out, and `press.py` writes these two files.
