# What a text asks for

How the lists and the table og reads searches with, on the branch `feat/places-by-kind`, were made and scored.
Nothing og ships was made up: each phrase was met in real searches or comes from a published list, and the table was taught on those only.

## Sources

| Source | Used for | Licence |
|---|---|---|
| POISS: 309,386 real searches for points of interest in 7 languages, with what personal data they held removed (Maritan et al., EMNLP 2026, https://aclanthology.org/2026.emnlp-main.2497/) | which phrases are real, teaching, all tests of searches | Apache-2.0 |
| iD tagging schema and Organic Maps | words for each kind of place, near me and opening hours in all their languages | ISC, Apache-2.0 |
| Unicode CLDR | the word for and | Unicode-3.0 |
| Natural Earth | names of towns and regions, as texts that ask for no kind | public domain |
| Overture Maps, addresses | names of streets, likewise | by source |

What POISS is not: its answers come from Google Maps and a search of its authors and were judged by a language model, so they are not what people clicked.
It holds whole searches only; the letters typed one by one in our tests are ours.

What the papers found, and what og does with it:

- Half of the searches name a place and half ask for a kind (POISS). A name leads wherever a place nearby has it, and `placed.py` guards that.
- Searches for a kind are the hard half (POISS). They want quality too, which og has no data for, so it goes by kind and distance.
- 12.5% of clicks on local results are within 1 km and 30% within 2 km (Microsoft, CIKM 2011), and in POISS the nearest branch of a chain is the best answer for 71%. Kinds and branches stand nearest first.
- People add hours, menu, reviews, phone and address to a name (POISS; COSIT 2026 on Bing). og reads past them to the name.

## Files

| File | What it does |
|---|---|
| `attested.py` | Keeps the phrases of a list that three searches hold and that led to the kinds it names: og's `catalog/sought.tsv`. Its second form finds the words of the map makers that searches speak against |
| `asides.py`, `asides.txt` | The same for words beside a search, such as open now: og's `catalog/asides.tsv` |
| `searches.py` | Turns the POISS files into searches with the kinds of place that answered them, without a test search that was taught |
| `somewhere.py`, `streets.py` | Names of towns and of streets |
| `table.py`, `teach.py`, `student.py` | Teach the table og ships, score it on what was left out, and set from where it is sure |
| `press.py` | Writes the table and its check file for og |
| `placed.py`, `geo.py` | Ask real searches where they were asked, of two servers side by side, and count which places are right first, won and lost, apart for names and kinds |
| `typed.py`, `elsewhere.txt` | Type real searches and names of the map letter by letter |
| `cuts.py`, `guess.py` | Score a table after each letter, alone and with the phrases a text may become |
| `score.py`, `heads.py`, `embed.py`, `things.py`, `together.py`, `asked.py`, `sought.py` | Older trials, on the hand-written files in `../fasttext/data`. og ships nothing of them |

## Order

`OG_SOURCE` is a checkout of `feat/places-by-kind`, and `OG_EXPERIMENT_DATA` the folder that holds the downloaded POISS and Natural Earth files.

    python3 attested.py SOUGHT.tsv POISS REAL-TRAIN.json CATALOG/sought.tsv
    python3 asides.py POISS CATALOG/asides.tsv
    python3 table.py REAL-TRAIN.json REAL-TEST.json NAMES.json STREETS.json FOLDER 17:64:5:2:2
    python3 press.py FOLDER/17-64-5-2-2.pt CATALOG/asks
    python3 placed.py dc POISS main=PORT new=PORT
    python3 typed.py dc MAP.jsonl main=PORT new=PORT            # --final adds the half kept aside, once

Settings were chosen on one half of the real test searches (`crc32` of the text, even).

## Scores of the table

On texts kept out of the teaching: it is sure of 79.9% of 3,178 real searches for a kind and right on 65.2% of all, its likeliest kind is right for 77.2%, and it takes 2.1% of 4,000 towns and 1.9% of 4,000 streets for a kind.

## What was tried and left

- The hand-written lists: 65,014 phrases, of which 2,738 were met in three searches, and 561 words beside a search, of which 233 were. Taught on them the table was right on 78.5% instead of 77.2%, but on phrases nobody types.
- The published words counted eight times: sure of 73% instead of 80%.
- fastText as it is learns spelling, and was behind runs of letters on every set.
- `potion-multilingual-128M` and `multilingual-e5-small` on top: right on 1 to 3 points more of the phrases no list holds, and on no more of the things people look for.
- A table of width 96 taught on four cuts for five rounds: 0 to 1 point more than width 64 with two cuts for three rounds, and half as large again.
- "How" as an answer of the table's own (best, cheap, near me) left it unsure of nine in ten such texts, so a list of words says them.
