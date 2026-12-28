# Handwritten search-box queries and a fastText trial

Status: experiment on branch `experiment/fasttext`, not for merge as it stands.

## How people use a map search box, and where og could use it

Places in og: **kind** = notice that words name a kind of place. **link** = the same kind across languages.
**spell** = a spelling variant of a known word. **parser** = the label of each word.

| Habit | Example | Helps |
|---|---|---|
| Stop halfway through a word, because a suggestion is already right | `flugha`, `farmacia de tur` | kind, parser |
| A trail of the same search as the list does not help yet | `gare` , `gare cen`, `gare centrale tu` | kind, parser |
| No accents, no capitals | `sao paulo rodoviaria`, `aeroport geneve` | spell |
| Script typed in Latin letters | `beijing nan zhan`, `mahattat`, `mandir ke paas`, `eki` | kind, link, spell |
| Wrong keyboard layout | `djrpfk` for `вокзал` | spell |
| Local short forms | `hbf`, `stn`, `r. augusta`, `av`, `jl`, `pst`, `st.`, `ул` | kind, parser |
| Words glued or split | `busstation`, `bus station`, `super markt`, `7eleven` | spell |
| Neighbour key, swapped or dropped letters | `hopsital`, `aiport`, `farmcia` | spell |
| Town first or town last | `köln dom`, `dom köln` | parser |
| "Near me" in the local language | `cerca de mi`, `рядом`, `terdekat`, `near by` | kind, parser |
| Brand and town | `lidl vaduz`, `oxxo centro` | parser |
| Airport codes | `cdg terminal 2`, `BOM t2` | kind |
| Nicknames and old names | `saigon station`, `bombay central`, `kiev` | parser |
| Tourist types English, or half remembers the local word | `bahnhoff munich`, `mercato florence` | kind, link, spell |
| Two languages in one query | `mall ke paas atm`, `farmacia near me` | kind, parser |
| Directions from a landmark, where streets have no names | `del ICE 200 sur`, `opposite total bonamoussadi` | parser |
| Junctions | `5th and pine`, `roundabout 6` | parser |
| Bus stops, gates, terminals, buildings | `gate 4 dubai mall`, `cho ray cong sau` | kind, parser |
| Dictated whole sentences | `navigate to the nearest petrol station` | kind, parser |
| Streets and towns that hold a kind word | `Bahnhofstraße 12`, `Station Road`, `Hospital` in Costa Rica | false alarms |
| Two kinds in one name | `hospital parking`, `airport hotel` | kind of the head word |

## Rules for the labels

- `kind` is what the words say the person looks for, whole or cut: `hosp` meant as `hospital` is `hospital`.
- A brand or an airport code counts when it stands for one kind: `shell` is fuel, `LHR` is airport.
- A sight known only by its name (`Eiffel Tower` has `tower`, `Colosseo` does not) is `attraction` with a kind word and `named_place` without one.
- The head word decides: `airport hotel` is a hotel, `Bahnhofstraße` a street, `bahnhof apotheke` a pharmacy.
- `address`, `street`, `junction`, `town`, `directions`, `named_place` and `none` are not kinds of place. An answer of any kind on those is a false alarm.
- Word labels follow og: kind, shop, landmark and filler words (`near me`, `in`, `de`) are `O`, a town inside a query is `L`, and a town inside the name of an institution is `O`.
- A cut word takes the label of the word it was going to be.
- In a script without spaces the whole run takes one label, or the line has `-` if the run mixes several.

## The test sets, frozen before any training line was written

2026-12-24. 1,574 lines in all 250 territories (311 that are not a kind of place), and 236 word pairs.

```
041e1ff4288f62bb55e534687f32a2bfc0c82ab08079d43f21005f5b5b35db2a  data/test.tsv
ec05a3e198021e9f7bbea85c9a4ef18c79ffe372f2214993b9f8716e9ad518f1  data/test_similar.tsv
```

Label fixes after this point, with the new hash after each: none so far.

## Things people want

People type the thing, not the kind of place: `banh mi`, `birthday cak`, `合鍵`. `data/test_things.tsv` holds
1,007 such lines from 187 territories; 162 are traps (`Sandwich kent`, `Buffalo ny`, `Salzstr`, `Turkey`) whose
`thing` and `sold_at` are `none`. `sold_at` lists preset ids of `catalog/categories.json`, best first.

- A shop named after what it sells counts as the thing (`crumbl` is cookies). `cookies dispensary` does not.
- A dish belongs to the kitchen it comes from. og has no Lebanese, Ethiopian, Peruvian, Filipino or Indonesian
  restaurant preset, so those dishes say `amenity/restaurant`; `cuisine` in `data/things.tsv` keeps the kitchen.
- `sure` is `n` where a sensible reader could take the line another way.

Frozen on 2026-12-25, before the first training line for things was written:

    b98216c232ebfc240b3223c35d63d59712f9300295a3b0e34c37e1bc32474175  data/test_things.tsv

Label fixes after this point: none.

Rows of `things.tsv` changed after the test was scored, all by hand:

- `groceries`: a word for a small food shop (`épicerie`, `abarrotes`, `продукты`) leads to `shop/convenience` first,
  a word for the goods or the errand (`Lebensmittel`, `boodschappen`) to `shop/supermarket` first and then the small
  shop, a word for a supermarket only to supermarkets.
- Words that `words.tsv` sends to a kind with nothing in common: 53 rows were too narrow or wrong and now name both
  or the better kind (`Therme`, `papelería`, `ładowarka`). The 27 clashes that are left are right as they stand:
  a parcel locker is no post office, and `drogaria` is a paint shop in Portugal and a pharmacy in Brazil.
- `drinking water`, `tubig`, `น้ำดื่ม`, `water refill` lead to a public tap first; bottled water does not.

## Needs: a problem, an occasion or a mood

People also type the situation: `flat tire`, `i have a toothache`, `rainy day activities`, `lost my passport`.
`data/needs.tsv` has the columns of `things.tsv`: `thing` is the need, `word` is the phrase as typed, and `sold_at`
lists the places that serve it, best first. og can read both files as one list.

- A word stands in one of the two files. 92 words moved from `things.tsv` to `needs.tsv`, because the answer here is
  the better one (`Grillplatz` leads to a public barbecue, `Waschsalon` to a self-service laundry).
- A row with a country holds only there (1,240 rows). It is used where the need is met elsewhere: a bill at a convenience
  store in Mexico, a new passport at the police in Spain, a revenue stamp at a tobacconist in Italy, a parcel at a
  newsagent in Belgium.
- A bare brand or a single office (`servipag`, `detran`) stands in `things_not.tsv`: a search by name finds it. Names
  for a kind of office with many branches stay (`мфц`, `okmányiroda`, `huduma centre`).
- og keeps some kinds without a name, though the catalog has no preset for them: toilets, drinking water, water
  points, cash machines, post boxes, public barbecues, recycling points, defibrillators, picnic tables. `sold_at` may
  name them; the list is `UNNAMED` in `shared.py`. `atm` and `toilets` in `kinds.tsv` point to them as well.
- Towing, a leaking roof at night and other calls have no place to walk to. The nearest place that does the work
  stands there (towing: `shop/car_repair`).
- An emergency leads to a hospital or the police. The list is no advice: a search box should show the emergency
  number first for `chest pain` or `fire`.

`data/test_needs.tsv`: 502 lines from 100 territories in 59 languages, 65 of them traps. Frozen on 2026-12-25, before
the first line of `needs.tsv` was written:

    3b34a344821f0c437ce7b04d4f0ce54764ac9e63d11e0ad85184b3d150adf3e0  data/test_needs.tsv

The unnamed kinds were allowed after that day's freeze, so the scoring counts them beside the older kind
(`NEWER` in `evaluate.py`). The file itself stays as it was.

## The word lists, and how og is meant to use them

- `data/things.tsv` (thing, language, country, word, sold_at, cuisine, note): og looks up the whole typed text and
  shows the nearest places of the kinds in `sold_at`, the place most people mean first. A place that only sometimes
  sells the thing is left out: `banh mi` leads to Vietnamese restaurants, not to every sandwich shop. `country` is
  filled only where the meaning is local (`chips` in GB and US). Whole words only; og completes them itself.
- `data/things_not.tsv` (word, language, why): words that look like a thing and are mostly a town, a person or a
  brand (`hamburg`, `turkey`). No word stands in both lists for one language.
- `data/words.tsv` (kind, language, country, word, note): every way to say one of the kinds of `data/kinds.tsv`.
- `data/words_exact.tsv` (kind, language, country, word, presets): the words of `words.tsv` that mean something
  narrower than the preset of their kind (`synagogue`, `hostel`, `tyre shop`). `none` tells og to stay silent.
  A word without a row uses its kind's preset.

Rules used for `words_exact.tsv`:

- Brands, agencies and single named places are `none`: a search by name finds them, a search by kind must not.
- `none` also where the catalog has no preset: waterfall, square, promenade, harbour, night market.
- A lake word leads to `natural/water/lake`. Lakes that OSM tags with only `natural=water` are missed.
- A word wider than its preset gets a row too: `Unterkunft` and `noclegi` cover hotel, guest
  house, hostel and apartment.
- `temple` in a European language leads to Hindu, Buddhist, Taoist and Shinto places, never to churches.

## fastText: how it was set up

Built from facebookresearch/fastText at 1142dc4 (MIT, archived), command line only, one thread, so a run repeats
exactly. Settings were compared on two slices of the training set, never on the test. Right at 1 / within 3:

| Setting | Result |
|---|---|
| first try: softmax | 66.8 / 77.7 |
| no pieces of words | 58.2 / 68.1 |
| one-against-all loss (chosen) | 68.5 / 78.2 |
| only the queries, no word list | 46.1 / 57.8 |
| only the word list, no queries | 60.8 / 71.5 |
| size, rate, epochs, word pairs, buckets | within 1.5 points |

Chosen: pieces of 1 to 6 letters, 32 numbers a word, rate 0.5, 25 epochs, word pairs, 400,000 buckets,
one-against-all; lines that are no kind of place count four times. A score threshold is the lowest one that lets
through 5% of the lines without a place, measured on five slices of the training set.

## Results on the frozen test sets

Right at 1 / right within 3 / false alarms. The threshold for false alarms comes from the training slices.
Full tables: `results/fasttext-test.txt`, `results/things-test.txt`, `results/needs-test.txt`, `results/parser.txt`.

| | Kind of place: 1,263 lines, 311 without a kind | Thing: 845 lines, 162 without | Need: 437 lines, 65 without |
|---|---|---|---|
| Word list, whole words | 848 / 869 / 12 | | |
| Word list, only the whole typed text (og's plan) | | 345 / 367 / 11 | 170 / 178 / 1 |
| Word list, anywhere, also beginnings | 1007 / 1047 / 14 | 514 / 565 / 21 | 252 / 283 / 3 |
| Nearest entry by shared trigrams | 984 / 1124 / 13 | 589 / 680 / 15 | 324 / 380 / 4 |
| fastText | 1042 / 1146 / 17 | 538 / 647 / 9 | 236 / 308 / 7 |
| Word list, then fastText | 1045 / 1146 / 12 | 596 / 672 / 30 | 296 / 348 / 10 |

- For the needs, "word list" is `things.tsv` with `needs.tsv`. Without `needs.tsv` the same two rows are 18 and 81 right.
- Each set was scored once with fastText. After the last list corrections the lists and trigrams were scored again
  without retraining: things 349, 514 and 588 right, needs unchanged.
- The word list carries most of the value. fastText adds 3 points on kinds and loses to trigrams on things and needs.
- Trigrams rank well and are a poor judge of their own certainty: at the threshold they answer under half the lines.
- fastText does not link languages by meaning: on pairs of kind words from two languages its word vectors score
  0.35 where 0.5 is guessing. A word it never saw gets a kind only by its spelling.
- The author of the lists also wrote the tests, so the absolute numbers flatter every rival, the lists most.

The parser: hand-written rows added to two small Packs. In Luxembourg 494 rows of its own countries raise the words
labelled right on 90 test lines from 200 to 214 of 267 (whole queries 52 to 56, p = 0.22). In Washington DC nothing
changes. og's own held-out rows lose 0.6 to 1.4 points. The gain is in the `other` label. A small Pack knows few towns
of the test, so this says little about a planet build.

The two shrunk models stand in `models/` (1.3 MB each); `train.py` and `things_trial.py` build the full ones.
