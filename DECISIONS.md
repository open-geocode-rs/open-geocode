# Decisions

Why parts of og are built the way they are, and what was tried before.
Each entry names the code it governs, says what og does, lists what was rejected and why, and keeps the evidence that decided it.
Change or delete an entry in the same pull request that changes its code.

## Search invariants

### Equivalent spelling variants share a listing attempt

Where. `listing_attempts` in `src/search/listing.rs`.

A small area can be written with or without its field marker.
Both readings may ask for exactly the same stored streets and number.
Counting the spelling variants before skipping duplicates could exhaust the four attempts before the parent lot was tried.
For Sōja the query without a prefecture fell back to the city centre while a fielded request found number 923.
Addresses and parcels now count distinct street and number lookups in the original order, preserving the same work limit.

### A longer town name and a different street type leave both parts uncertain

Where. `src/search/names.rs`.

A longer place name can explain a shortened town when the street itself agrees.
A different street type removes that corroboration.
For a recognized street and locality with no placed match, the requested locality leads as a marked alternative.
Pairing Lambton Drive with Bishop Auckland displaced Auckland for a query about Lambton Quay.
Synthetic towns check both street types, the longer town and the short town with and without punctuation.

### A fallback house can leave several towns with the same name

Where. `stated_after` in `src/search/answer.rs`.

When the house, street and town agree but the region differs, the house stays first and marked.
Street alternatives in other namesake towns can have identical labels even though the towns are different.
A matching street without the requested house represents its locality once, unless a better answer already represents it.
Comparing rendered labels would discard distinct towns and retaining the streets would repeat the same suggestion.
The permutation test changes which town has the house and which has just the street, then checks every small page size.
A stated place or namesake town added this way obeys the bounding box, the layer and the countries of the request, as every other answer does.

### A small page is a prefix of the default address search

Where. `TextSearcher::search_at` in `src/search/mod.rs`.

A caller asking for fewer than ten answers receives the requested prefix after the ordinary search has ranked, marked and deduplicated the candidates.
Taking one extra candidate before applying the minimum window gave ten candidates at limits one through nine but eleven at limit ten.
That difference selected Nantes instead of Toulouse on the same street and changed the street in Belém.
Changing only the HTTP route would leave the library and its other callers ranking different sets.
The same-name postcode fixture checks the returned prefix and the planet properties compare the first record, fallback mark and accuracy at several limits.

### Street words and unit fields need independent evidence

Where. `readings.rs`, `plan.rs`, `judging.rs`, `names.rs` and `structured_search.rs` under `src/search`.

A street type followed by an abbreviated title can introduce a street name if the dictionary holds the full name.
Expanding every occurrence of St as street lost the stated town in a Paris address.
An attached direction after a street type stays with the street, while a field break preserves a separate place.
A numbered street with a consistent town reading takes precedence over a reading that consumes the whole numbered street as a unit.
Discarding all readings with an unusual unit split would sometimes leave no interpretation.
A unit or street type alone also cannot supply a place name in front of a town and region.
In the Litchfield query the house number and Drive matched an unrelated address after the parser treated the street name as an unmatched unit.
The house needs street evidence beyond that type when its unit is unmatched.
Where the only context is postal, the structured index can supply the location from its existing postcode keys.
Searching the street alone had lost the correct number among same-named streets.

### A named place keeps its geographic meaning

Where. `placement.rs` and `place_search.rs` under `src/search`.

Splitting a written multiword region must preserve the already resolved region.
A region is evidence of its own identity even if it has no parent at the same level.
On place search a bare name with no recorded prominence can also name a business exactly.
Bypassing the area lookup for all bare names lost the ranked region and the two Columbus towns in the router tests.
Those tests and the shared-name business property exercise both sides of the decision.

### A listed block belongs to the address

Where. `number_reading.rs` and `text_search.rs` under `src/search`.

When a numbered block matches a stored street, the address reading can recover the number and distinguish the block from the locality that precedes it.
Treating the block as another town removed the Kawasaki address from the search area.
Listing the parent before the written small area selected its neighbour even when a closer house was available in the requested subdivision.
The small-area property checks several nearby numbers with and without a prefecture.

### Repeated candidates share lookup work within a query

Where. `names.rs`, `answer.rs`, `placement.rs` and `rank_window.rs` under `src/search`, and `src/pack/places.rs`.

A name part retains the area layers and name decisions for the duration of one query.
A row can stand for a street and for an estimate, so the cache key includes the layer.
Caching by row alone changed the estimate's name fit.
Place lookup reads the row key during binary search, and identity can establish membership without testing every extent.
House number matching considers ordinary and abbreviated matches ahead of units in a single traversal.
Repeating parent and name reads for every candidate made common names costly.
The cost tests grow the set of namesakes and check that repeated placements do not need repeated reads.

## Parsing queries

### A bare pair of whole numbers is not a position

Where. `decimal` in `src/compat/position.rs`.

A decimal query needs a decimal point in both numbers to count as a latitude and longitude.
A bare whole number pair is a house number or a postcode more often than a degree.

Rejected.

- **Accept any two numbers in range as a position.** Whole numbers are far more often a house number or a postcode than a degree.

### A district that is also a city is written as a locality in training rows

Where. `context` in `src/builder/training.rs`.

A district between a record's locality and region goes on the region side only when its name names no locality.
Gütersloh is a city as well as its Kreis, and a query naming it means the city.
A district with no locality below it is the locality an address names, as with a kreisfreie Stadt.
A city that is a region of its own, such as Berlin or Hamburg, is the locality of the records in it that lie in no other.

Rejected.

- **Always write a district on the region side.** A name like Gütersloh would be labelled as a region when queries mean the city.

Evidence.

Gütersloh, Berlin, Hamburg, kreisfreie Stadt.
The same rule is applied in the PlaceLayer::Region and PlaceLayer::District branches.

### Training takes the suburb of a row from the layer of an area, not from its tier

Where. `Suburbs` in `src/builder/training.rs`.

A rendered row gets a suburb when its address states none, in three rows of ten.
The suburb is the smallest named area around the record whose own layer is neighbourhood, on whatever tier the chain names it.
The tier of an area depends on what else covers the point, so an area of the sublocality layer can stand on the neighbourhood tier.
That says how to list the areas of one point, and not how people write addresses.
In Bulgaria housing estates moved to that tier when the districts of Sofia took the sublocality, and an estate is written in the place of a street, with the block after it.

`a_suburb_is_an_area_of_the_neighbourhood_layer_on_whatever_tier_it_is_named` checks every record of a generated map.

Rejected.

- **Take the area on the neighbourhood tier.** The parser learned estates as suburbs, and `ж.к. Надежда 1 бл. 115` answered the estate instead of the block.
- **Teach no suburb.** It reads the most Bulgarian block numbers, but it loses addresses in Île-de-France.

Evidence.

Right first results, within 100 m, as the mean over the training seeds.
Before is the code below the ordered tiers.
The spread is the standard deviation between seeds, and the largest of the four columns is given.

| Queries | Before | Tier | Layer | No suburb | Spread |
|---|---|---|---|---|---|
| Bulgaria, 1,000 with a block number | 842.8 | 784.0 | 859.2 | 894.8 | 17.8 |
| Luxembourg, 4,000 | 3,869.0 | 3,868.5 | 3,869.0 | 3,869.2 | 1.2 |
| Valencia, 492 | 147.6 | 144.6 | 146.5 | 146.5 | 3.5 |
| Île-de-France, 376 | 164.0 | 161.0 | 164.0 | 158.8 | 5.8 |
| Vienna, 652 | 616.8 | 618.2 | 617.8 | 617.8 | 1.9 |

Every mean is over at least four seeds.
The columns Before and Layer have five in Bulgaria, eight in Valencia, and ten and twelve in Île-de-France.
So the layer gains in Bulgaria, and its other differences from before are smaller than the spread.

### A query is decoded only under its candidate countries, never against a global reading

Where. `countries` and `best` in `src/parse/lattice/decode.rs`.

When dictionary hits and postcode matches point to a country, the lattice is read with that country's evidence and transitions only.
The global fallback is used alone when the query points to no country.
Each labelling is kept once, under the country that scores it best.
Postcode shape alone does not pick the country, since five digits such as 72100 are valid in DE, FR, US, IT and ES.

Rejected.

- **Also score against a global reading.** A global reading leaves the country's evidence out.

Evidence.

72100 matches DE, FR, US, IT and ES but not CA.

### A written number sign makes the number a flat or suite, never the house

Where. `after_number_sign` and `is_number_in_parts` in `src/parse/lattice.rs`.

A number written after "#" and after some other word ("District Ave #300") numbers a flat or suite, never the house, even though the search key drops the sign and leaves a bare number.
Numbers written in parts ("993.5", "1384 1/2") are one house number, joined by dot or slash.
Commas are a feature of the parse, never its rule.

Rejected.

- **Rely on the search key alone to read a number.** It drops the # sign so a suite number would look like a house number.

### Admin aliases and numbered forms are only trusted where they are unambiguous

Where. `finish`, `MIN_NUMBERED_NAMES` and `admin_types` in `src/parse/lattice/dictionary.rs`.

An alias of admin areas without their type word joins the names of one field, unless it is already the name of an area of another field or names areas of two ('京都' of '京都府' and '京都市' is neither).
Levels of one field count as one label, so 'ōta' of the ward 'ōta ku' and of the city 'ōta shi' is a locality either way, and the rest of the address tells the places apart.
Names that only records state ('addr:city=東京') are no areas and are often the very area the alias names.
A numbered form shared by at least 5 area names (MIN_NUMBERED_NAMES) is a kind of area ('#丁目'), not one name with a numeral in it ('四日市市'), so '5丁目' is still a place of a kind when the Pack lacks it by number.
A name that also names a neighbourhood or block is dropped from the place lists, because the Pack holds every country, region, district and city but neighbourhoods and blocks only here and there ('中島町' of one city, '5丁目' of hundreds), so the address check cannot hold such a name to the rest of an address.
A libpostal qualifier of an unspaced script or Hangul attaches after the name.
Any other is a word after the name and never before it, because a word before a name cannot be told from the end of the field before it ('2 chome taitoku' is no 'taitoku' chome).

Rejected.

- **Treat a word before a name as its type.** It cannot be told from the end of the previous field, so 'chome' in '2 chome taitoku' would wrongly type 'taitoku'.
- **Check addresses against names that also name neighbourhoods or blocks.** The Pack does not hold those levels completely, so the check would wrongly reject real addresses.

Evidence.

Examples from the comments are 京都 (京都府 and 京都市), ōta (ward ōta ku and city ōta shi), 中島町 of one city versus 5丁目 of hundreds, and 2 chome taitoku.

### Glued street types need a stem of three letters

Where. `MIN_GLUED_STEM_CHARS`, `Abbreviations::split_glued` and `Abbreviations::unglued` in `src/parse/lattice/abbreviations.rs`.

Abbreviations are read both ways, so a query's str also looks up straße and training writes straße as str some of the time.
In languages that glue the street type onto the name, a glued type is read off a word only when the stem keeps at least 3 characters, so hauptstr counts and estr does not.
Phrases of several words are left out because they are written as words of their own.
No code names a language, so every list is read the same way.

Rejected.

- **Read a glued type off any word ending in a variant.** A short stem like estr would be taken for a street type.

Evidence.

hauptstr versus estr.

### Punctuation only separates words, and a listed abbreviation is one more reading

Where. `split` in `src/util/fold.rs`, `abbreviation_texts` in `src/parse/lattice.rs`, `Abbreviations::rewritten` in `src/parse/lattice/abbreviations.rs`, `TextSearcher::abbreviation_texts` in `src/search/fields.rs`, `FormKind::Abbreviation` in `src/search/readings.rs` and `suggest` in `src/search/mod.rs`.

What we do.

- **One rule cuts every name and every query, in every script and country, and it reads no list.**
  Every character that is not a letter, a digit or a mark ends a word: hyphen, dot, slash, apostrophe, U+2011, en dash and space alike.
  "пр-кт", "пр.кт", "пр кт" and "пр-кт." are the words "пр" and "кт" on both sides, so a stored street is always found by its own text and by any other punctuation of it.
- **Knowing that "пр-кт" means "проспект" is a dictionary's work, and it only adds readings.**
  A form of a street type that is several words long ("пр кт", "b dul") is replaced by its full form, and a one-word full form by its listed forms of several words.
  The rewritten query is one more form of the written address, as in "Another form of the written address is a reading, never a second search".
  It runs only when no answer reads the street, and the house when one is asked for, and its answer joins only when it reads them, so the text as written always has its say first.
  Autocomplete completes a rewritten query only when the text as written completes nothing.
- **The Pack decides which rewrites count.**
  A rewrite is read only when the text index holds every word it puts in, and at most four are read.

What we do not do.

- **Cut or join words by a list.** The first fix for #195 joined "пр-кт" into "пркт" in the query when a list named it.
  Streets stored as "пр-кт Победы" were then no longer found by "пр-кт Победы 7", nor "B-dul Decebal" by its own name, and "C/Le Corbusier" lost its "Le" to the Italian "c.le".
  Joining in the index as well needs every Pack rebuilt and leaves each unlisted country with the old behaviour.
- **Index the joined and the split form together.** Names cut only at punctuation already agree on both sides, so the joined form would add postings for every hyphenated name and find nothing new.
- **Read a rewrite beside the text when the text already found its street.** Lists of many languages share forms, so "c le" is also "cortile".
- **Match abbreviations by subword embeddings such as fastText.** A vector gives a degree of likeness, and an abbreviation is a yes or a no.
  By fastText's own subwords (3 to 6 letters), "б-р" and "бульвар" share none, while "просека" and "просек", two different road types, have a cosine of 0.70 against 0.11 for "пр-кт" and "проспект".
  No model was trained, but training places words by their contexts, and "улица", "проспект" and "проезд" share theirs, so it should draw different road types closer.
- **Mine the pairs from the build yet.** The lists stay the source until the design below is measured.

Long-term design for the dictionary.

The lists cover what libpostal and one Russian order name, and no list will cover every country.
The build sees the same street written twice: a house's `addr:street` and the `name` of the way beside it, and `name`, `alt_name` and `short_name` on one way.
Dropping the words both share leaves a pair such as "av" and "avenida".
A trial matched `addr:street` against way names by shared words over three Geofabrik extracts downloaded on 23 December 2026, keeping pairs seen on two or more streets whose short side is a subsequence of the full side with the same first letter.
Northern Brazil gave "av" avenida (30 streets), "ala" alameda (26), "r" rua (8), "tv" travessa (5) and "rod" rodovia (2), and Moldova "ул" улица (131), "пер" переулок (16) and "str" strada (6).
Moldova also gave "strada" stradela (42), which are two streets, and "m" mihai (8), which is a given name, and Kaliningrad gave nothing but "ул" and one wrong pair, so "пр-кт" would still need the list there.
A sound version therefore pairs a house only with the way it stands on, refuses a pair when both sides name streets of one town, keeps only a full side that the Pack already counts as a street type, and asks for support across several towns.
It would write the pairs per country into a Pack section that feeds this same reading, so a wrong pair could still only add a reading that must then match a stored street.
It needs a Pack format change and a measured false-pair rate on several countries, which is a feature of its own.

Official abbreviations libpostal's list lacks are kept in og's own `official_street_types.txt` beside it, which names their source, so an update from libpostal cannot drop them.

Evidence.

"город москва, пр-кт ломоносовский, 18" answered 18 улица Космонавтов and "город москва, б-р ореховый, 3" answered Москва (#195).
`src/search/punctuation_tests.rs` holds the properties: generated names in Latin, Cyrillic, Greek, Georgian and Arabic are cut alike and found under every punctuation, and the dictionary never takes an answer away.

### Hand transliteration tables for kana, Cyrillic and Greek

Where. `to_latin` in `src/util/transliterate.rs`.

Latin forms of names in kana, Cyrillic and Greek come from small hand tables read sound by sound.
Kana use Hepburn with long vowels written short as signs and maps write them (とうきょう is tokyo).
Han characters have no one reading, so a name holding any is left alone, as is a name of any script without a table.
The result is folded to ASCII like every other Latin name.

Rejected.

- **CLDR script-to-Latin transforms.** They write scholarly forms nobody types (selkovo for щёлково, athḗna, toukyou), read Japanese kanji as Mandarin, and have no Thai or any-script form.

Evidence.

selkovo for щёлково, athḗna, toukyou, and kanji read as Mandarin.

### Lattice parser reads the span as written before other spellings and limits fuzzy matching

Where. `LatticeTagger::lookup`, `MIN_FUZZY_CHARS`, `MIN_FUZZY_POI_CHARS`, `SpanKey::edits` and `is_unspaced` in `src/parse/lattice.rs`.

A span is looked up as written first, and another spelling of it (the name without its type word, an abbreviation in full) is read only when the span names nothing, so "verwaltungsgemeinschaft stockach" is the district it names, not the city "stockach".
Fuzzy lookup is skipped for spans under 4 characters because one edit turns most two- and three-letter words into many others, and for a one-token POI span under 6 characters because POI names are many and a short word is one edit from many venues.
A span with a digit is never corrected, a span of all known words is no typo, and scripts written without spaces are never fuzzy because every character is a word so one edit names another place rather than a typo of this one.
Fuzzy names must start with the key's first character, which typing errors seldom change.
Scripts without spaces are split to one unit per character so "東京都千代田区" reads the same with spaces between its names, without them, or with a space after every character, and unit detection uses Unicode Script_Extensions so the prolonged sound mark "ー" and iteration mark "々" count while a digit does not.

Rejected.

- **Try all spellings of a span with equal priority.** "verwaltungsgemeinschaft stockach" would resolve to the city "stockach" instead of the district.
- **Fuzzy lookup on short spans, POIs of one short word, or unspaced scripts.** One edit reaches many other names or places.

### Fuzzy dictionary lookup carries edit distances down the trie instead of building an automaton

Where. `Dictionaries::fuzzy`, `EditDistance` and `Walk` in `src/parse/lattice/dictionary.rs`.

The parser looks up every misspelt span of a query, and of every training row, in every dictionary that could hold it.
The walk keeps one band of five edit distances for each letter it has read, so a lookup allocates nothing for the word it looks for.
It also stops at any branch that can no longer be as near as the nearest name found, which a finished automaton cannot know.
The answers are the automaton's own, so a Pack trains to the same weights.

Rejected.

- **Build a Levenshtein automaton for each span.** A state is a 1 KiB table, so a two-edit automaton for a street name takes 270 to 880 KB and 70 to 370 µs to build, and is dropped after one use.
- **Cache the automata, as ranking does.** The cache would hold megabytes for each thread and still build one automaton for each new misspelling.

### Parser training uses an 85,000-row basis and one epoch

Where. `ROWS_PER_COUNTRY` and `EPOCHS` in `src/builder/training.rs`.

The basis scales the sampling quotas for each record type in a country. Smaller samples use the rows available. The Pack trains once and embeds the resulting weights.

On the saved planet sample, the 85,000 basis with the smaller typed-query mix presented 11,077,457 rows. With the French suffix retry, the one-epoch experiment scored 92,396 first results within 100 m out of 96,000 and trained in 16m 38s. The 200,000-basis, five-epoch reference scored 92,405 with the same retry and trained in 55m 58s. This experiment varied the recipe using the same saved geographic data.

### Rows with no country are skipped when the Pack has countries

Where. `train` in `src/builder/training.rs`.

Records that lie in no country stand for a country only in a Pack that has none, such as a city extract cut inside its country's boundary.
In a Pack that has countries they are only the strip an extract takes past a border, so their drawn rows are skipped.

Rejected.

- **Train on the no-country records beside the country ones.** They would take a whole country's share of rows, though they are only a border strip.

Evidence.

The skip is the in_countries check, which continues past the None country.

### Every Pack trains on the typed queries of its own countries

Where. `rows` and `Corpus` in `src/builder/training/typed.rs`, `train` in `src/builder/training.rs`, the release asset `typed-queries-2026-11.tsv.zst`.

Besides the rows the writer renders from the Pack's records, every build trains on queries written the way people type them, with the label of each word.
A line is taken when it was written in one of the countries the Pack's sample draws from, matched by the country's code or by the name of its country record.
A planet Pack takes every line, and a city Pack the lines of its country.
A Pack with no country records, such as a city cut inside its country's boundary, takes the countries that at least a tenth of its rendered rows are read in, as their addresses state them.
A stable hash gives a whole query five or six presentations and a cut autocomplete query two or three. This retains the source examples and puts typed queries at about a third of the planet training rows.
A word the labels tie to nothing may take any label but postcode, a filler word beside a number may be a name of nothing, a house number or a unit, and a word of the near list may be a name of nothing, a unit or a street.
A row whose own country is among a query's candidate countries is read right only in that country.
The file is a release asset of this repository, pinned by its size and SHA-256.
A build downloads it into `<PACK>/typed-queries` before its first step, so a failed download stops the build before any work, and later builds read that copy.
The build trains from the bytes it checked against the pin, never from a second read of the file.
The release lists every source data set with its line count and licence.
Tests train on a checked-in sample of every US line and 256 lines of each other country, which the crate does not ship.
The build writes the version, checksum, source data sets, line counts and available licence metadata into the Pack section `parse/typed_queries` and into the build report.
The lines come only from records outside the sealed and dev test folds of the parser evaluation, so those folds stay a fair test of every Pack.

Rejected.

- **Align the raw queries in every build.** The labels come from tying each query word to a field of the record it was written from, which reads the planet Pack and the record fields that a regional build has not got. The parts an unspaced word is cut into also depend on the Pack's dictionaries, so a regional Pack would label the same query another way. The labelled file is made once and read the same way by every build.
- **Compile the file into the crate.** At 6.1 MB it took the 1.1.0 crate past the 10 MiB crates.io upload limit, and every library user downloaded and compiled training data only a build reads.
- **Train on the rendered rows alone.** On the dev fold that gained A1 +1.7, A2 +4.2, A3 +1.6 and A4 +3.3 word accuracy over the weights trained before, against +6.5, +5.0, +6.5 and +8.8 with the typed queries.
- **Typed rows once each beside 200,000 rendered rows a country.** Three times over at that size they scored A1 +5.6 and A4 +7.6 on the dev fold against +6.2 and +10.0 at a fifth of the size, because 16.6 million rendered rows drown 1.8 million typed ones.

Evidence.

Dev fold of the parser evaluation, word accuracy, planet Pack built from `planet-261026` with OpenAddresses, against the weights it shipped with.
Weights trained by `train` on that Pack's sample are byte for byte the weights of the evaluation's own training run, A1 93.35 (+6.53), A2 95.21 (+4.98), A3 90.89 (+6.53), A4 87.65 (+8.82).
Regional Packs built with this code, scored on the dev fold of their countries against the planet Pack with the same weights.
Japan, `japan-261120` with the OpenAddresses Japan data sets, A1 +9.2, A2 +1.3, A3 +3.3, A4 +6.5.
Monaco with OpenAddresses, A1 +0.0, A2 +0.0, A3 +3.8, A4 +6.5.
The Monaco cut without OpenAddresses trained with 301 rendered rows and 25,668 typed rows. Its scores against the planet Pack changed by −6.4, +0.0, −0.8 and −1.9. With the same cut and F8 weights the changes were −9.5, −9.9, −3.3 and −7.2.
Estonia, Latvia and Luxembourg in one Pack without OpenAddresses, A1 +1.5, A2 +0.8, A3 +1.4, A4 +2.0 over the three and Lithuania.

### Golden queries gate every trained parser and hard queries fix its misreadings

Where. `Readings`, `HARD_SHARE_PER_MILLE` and `applies` in `src/builder/training/readings.rs`, `train_with` in `src/builder/training.rs`, `src/parse/lattice/data/golden_readings.tsv` and `src/parse/lattice/data/hard_readings.tsv`.

The weights are learned again from each Pack's own records, so a reading fixed in one Pack can flip in the next.
Two checked-in files keep a fixed reading fixed, and both give each query its country, the label of each word and the issue or commit it came from.
After training, the build reads every golden query with the new weights, and if one best reading has other labels or another country the build fails and names it.
Every build trains on the hard queries beside the rendered and typed rows, and never holds one out, so a reading the parser got wrong is learned again at every training.
The hard queries a Pack holds share one per mille of its other training rows between them, and each is trained at least once.
A share keeps their weight the same against the rest of a training at any Pack size, where a fixed count of copies would swamp a small Pack and vanish in the planet one.
One per mille is about 11,000 rows on the planet Pack's 11 million, over a thousand copies of each of the 7 hard queries, and 2 rows on a test Pack of 2,000, so it is felt in a large training and barely moves a small one.
The share is not yet measured, since no Pack has been built with it, and is to be confirmed at the next real Pack training.
A parser bug is fixed by adding its query to the hard queries, and the golden queries guard it once a training reads it right.
A line counts in a Pack that holds its country, if it states one, and names every street, locality, region and country it labels, because a Pack without those names cannot read the query right.
Hard rows do not count toward the 1,000 rows a Pack needs before it trains.

Rejected.

- **A fixed number of copies of each hard query.** The same count weighs differently in every Pack, so 32 copies of 7 queries are a tenth of a 2,000-row test Pack and lost among the planet Pack's 11 million rows.
- **Edit a trained weight by hand.** The next training overwrites it, and nothing shows the edit is still needed.
- **A postcode shape feature for each country.** The parser already has one, the `postcode_country` feature from `postcodes.tsv`, and "6049 EA" matches only NL there.
- **Check every golden line in every Pack.** A Pack of one state or city cannot read a query naming places it lacks, so its build would fail for no fault of the weights.

Evidence.

On the planet Pack `planet-37044d9f`, all 15 golden queries read right and all 7 hard queries read wrong.
"Hoofdstraat 37, 6049 EA Herten" reads as DE with "ea" as a word of nothing, and with ", Netherlands" it reads as NL.
On the shared test Pack "10/1367 Eruera Street" read 1367 as a postcode, since four digits have the postcode shape of many countries, and with its line among the hard queries it reads right, as does "2/1182 Eruera Street", which has no line.
The line reaches only Packs that hold an Eruera Street, so long slash numbers on other streets are not fixed by it.
"Peterborough ON" reads right on the US and Canada Pack `us-ca-d58fece3` and wrong on the planet Pack, so the same code learns different readings from different records.

### Street type abbreviations expand but St before a number or at the start is left as Saint

Where. `expand_address_abbreviations` in `src/util/street_words.rs`.

Indexed text and queries expand street type abbreviations and directions that follow a street type alike, so either spelling finds the other ("king st w" becomes "king street west").
An initial or post-number "st" is left alone because there it is usually Saint ("St Clair Avenue", "12 St George Street").
An English ordinal written out before a street type becomes its number ("fifth avenue" is "5th avenue", "twenty first street" is "21st street") but "first baptist church" keeps its word.
The ordinal check runs after expansion so "fifth ave" finds its type too.

Rejected.

- **Always expand st to street.** At the start or after a number it is usually Saint.
- **Convert every written ordinal to digits.** "first baptist church" would lose its word.

### Training shard count is fixed at 4, not taken from the cores

Where. `read_candidates`, `TRAIN_SHARDS` and `MIN_TRAIN_ROWS` in `src/builder/training.rs`.

The Pack reader decodes the next small batch while the renderer works on the current batch, so one handoff covers several records.
The renderer consumes records in candidate order so the random stream and previously seen names stay the same.
Query phrases and house number markers are grouped by script once, keeping their original order so the same random choice selects the same text.
Training runs four shards in parallel and averages their weights after the single epoch.
More shards leave fewer rows for each model to learn from before averaging.
The count is fixed instead of read from the core count so a build trains the same weights on every machine.
A shared training ceiling leaves a fifth of the build budget above the fixed 512 MiB process reserve, capped at 8 GiB, outside resident lattice caches.
Small builds already have the fixed reserve for untracked work, and Delaware at 256 MiB kept 238,866,253 lattice bytes resident without spilling.
The caches reserve the known number of row slots for each shard and account for fuzzy corrections and free labels before admitting another row.
A shard that crosses the ceiling goes to the existing indexed scratch file and replays the same shuffle.
Workers build the lattices 64 rows at a time and the caches take them in shuffled order, so storing one piece never holds up the next.
The historical planet training peak was 43,620 MiB RSS against 37,807 MiB tracked.
At its 40,000 MiB budget the ceiling leaves about 7,898 MiB for that difference and transient work.
A Pack that renders fewer than 1,000 rows skips training and parses with the built-in hand-set weights, because too few rows teach a model less than those weights already know.

Rejected.

- **Shard count equal to the number of cores.** The weights would differ from machine to machine, and more shards converge slower.
- **Train on any Pack however small.** Under 1,000 rows the trained model knows less than the hand-set built-in weights.

Evidence.

TRAIN_SHARDS is 4 and MIN_TRAIN_ROWS is 1,000.

### The postcode regex set gets an 8 MiB lazy DFA cache

Where. `DFA_CACHE_BYTES` in `src/parse/lattice/postcode.rs`.

The postcode patterns compile into one regex set whose lazy DFA cache may grow to 8 MiB a thread.
The regex crate builds a lazy DFA only when its cache can hold the minimum the reverse NFA asks for, and the Unicode classes of every pattern make that minimum 2.9 MB.
The cache grows only as far as it is used, so the higher limit costs nothing on a thread that needs less.

Rejected.

- **The default 2 MiB limit.** It is below what the set needs, so no lazy DFA is built and every span runs on the PikeVM, on every query with a digit.

Evidence.

The set needs 2.9 MB of cache before a lazy DFA is built.
Without it the PikeVM is about 70 times slower.

### The parser reports nesting and never drops a reading for it

Where. `LatticeTagger::place_nesting`, `LatticeTagger::is_well_formed` and `LatticeTagger::band` in `src/parse/lattice.rs`.

A reading whose places do not nest is kept as written and marked apart, and search judges each answer against its places.
Only readings with two regions, two postcodes or two countries, or a house number with no numeral, are dropped.
When a reading of the n-best is not well formed or is apart, the parser decodes a wider set of readings and keeps every well-formed one.
The readings then come in two bands, each in score order, and the list is cut to the n-best after banding.
The second band holds the apart readings whose towns are not verified, where a town segment has no id or two town segments do not nest.
So the written reading of a wrong-state query keeps its place by score, and a reading that splits a street into towns never displaces one whose places nest ("21 Otter Cove, Georgina, Ontario").
A place written twice with one id nests with itself, so a city-state written as town and region is one place.
No score changes.

Evidence.

On 160 wrong-state queries the old replacement left the written reading out of the n-best 65 times, and the top reading was exact on 85.
With the bands the written reading is missing on 3 and the top reading is exact on 147, with no town read as street (34 before).
Controls stay at 147 of 160 exact, messy addresses at 285 of 300, and full addresses rise from 278 to 280.
Without the bands, keeping apart readings in plain score order lowered the controls to 145 and lost register rows such as "9309 171st St East, Puyallup", where "east" and "puyallup" were read as two towns.

### A query ending in a country is also read without it

Where. `LatticeTagger::parse_explained` and `LatticeTagger::trailing_country` in `src/parse/lattice.rs`.

A query that ends in a country the Pack knows by that name or code ("… K9H 2H7 CA", "… United States") is also read as the words before it, with the country labelled after them.
The best readings of both are kept, so the words before the country keep the labels they have without it.

Rejected.

- **Read the country only as one more word of the query.** The model scores a country's code where it was trained to see it, so a code it rarely saw last can wreck the reading of every word before it.

Evidence.

"Peterborough ON" was read as a street and a locality.

## Search

### A flat or unit scores nothing and only breaks ties

Where. `TextSearcher::house_number_query` in `src/search/queries.rs`, `QueryPlan::from_tagged` in `src/search/plan.rs` and `TieBreak` in `src/search/rank_window.rs`.

A named unit finds its flat as written ("29/181") and scores what the house number does, never more.
As a plan field it scores nothing and chooses among the addresses of one street in the tie-break.
The unit is the one the plan read, never a word of the house number ("7 Vialou Street" is no unit 7).

Rejected.

- **Score the unit as ordinary query words.** A flat's number is rarer than the house's, so its own score would rank a street with many flats above the street the query names.
  "Unit 2, 1 Balfour Street" was answered on a Balfour Road with a 2/1.

### A house number stored after a word is the same number, and the word only breaks ties

Where. `TextSearcher::read_marked_numbers`, `Queries::marked_plan`, `NumberMarker` and `MarkerWords` in `src/search/marked_number.rs`, and `AnswerKey::marker` in `src/search/answer.rs`.

A register may store a house number after a word ("бл. 47", "No 20").
og keeps no list of such words.
The address number terms of the Pack say which ones it holds, so the rule is one for every country and script.

What og does.

- The query is first answered as if no stored number had a word before it.
  Those answers stay, and the houses stored with a word join them afterwards.
- A joined house is judged as its twin without the word would be, by the same reading and the same dropped words.
  Focus, a box, a named place, the street and the postcode therefore choose between the two as between any two houses.
- Only a full tie looks at the word.
  A query that writes the word prefers the house stored with it, and a query that does not prefers the plain number.
- A written word matches a stored one when either shortens the other ("блок 47" and "бл. 47"), by the rule `number_fit` already uses for "корпус 1" and "к1".
- Initials written together ("жк.") count as the stored ones ("ж.к.") when a house stored with a word is judged.
- A word that is part of the house's own street name is no evidence for the house, so "King Street 20" does not prefer a "St 20" there.
- A word and number written together ("бл47") are read apart when the Pack holds that pair as a house number and no street name holds the joined word.
- A number read as a postcode ("Jalan Stesen No 143") is a house number too when the Pack holds it after the word written before it.
- A number read before the word ("Люлин 5 бл. 512") belongs to the street only when the Pack holds a house of that word and number on a street whose name holds both the word before and the first number.
- `/autocomplete` adds the houses of a written word after the suggestions it already had.

What it may cost.

- Flats are indexed as "bsmt 12" beside their plain number, so in North America nearly every number follows some word.
  A house stored as "No 20" has no plain "20", and that difference tells the two apart in any language.
- The words are learned once, when the Pack is opened.
  og reads up to 32 numbers of each of the 1024 commonest words and keeps the words that stand before a house's own number.
  Of 11,169 such words in the North America Pack, 145 of two letters or more ever do.
- A query looks up its number after the 64 commonest of them and after the word it writes, one term each.
  It never walks the term dictionary.
- The extra searches run only when a house stored with the word stands on the street the query names, in its countries and its box.
  That is one look at the postings, with no scoring.
  Consecutive addresses of a street share one document, so when it holds both "20" and "No 20" the stored numbers decide.
  og reads at most 64 such documents, and past that it searches.
- A test counts searches and lookups over a Pack full of flats, so the cost cannot come back unseen.

On the North America Pack these checks brought the median forward search from 21 ms to within 5% of the 9 ms it takes without the rule.

Invariants, each held by a test over generated words in Latin and Cyrillic.

- Every house found without this rule is still found, in the same order.
- Of two houses on streets of one name, the one that focus, a box or a named town favours leads, whichever way the query writes the number.
- A house is found by its stored number and by the bare number.
- A query with no house number is answered as before.

What og does not do.

- A house found this way replaces a street, as any found house does.
- A number after a single letter ("A 12") is found only when the query writes the letter, because the letter may tell two houses apart.
- A bare number finds a house only when its word is among the 64 commonest the Pack stores before house numbers.
  A rarer word is found when the query writes it.
- A word that is written but stands before no house on that street changes nothing, and the answers are those found without the rule.
- A number after several words ("Villa Rosa 12") is not split.
- A word the parser reads as naming a flat ("Unit 5") stays a flat.
- `/autocomplete` does not look for a word the query leaves out, because it would cost each keystroke another search.

Rejected.

- **Search the word with the number first and stop when it is found.** "No 20 Jalan Stesen" with a focus on Johor Bahru answered the house stored as "No 20" in Kuala Lumpur.
- **A list of the words by language.** It covers the countries somebody thought of.
- **Add the word and number as one more spelling in the same text query.** The rarer term scores higher, so the word would outweigh the street and the focus.
- **Walk the number terms for every word before the number.** It took 7 ms for each number on the North America Pack, and 97% of the searches it led to found nothing.
- **Leave out words that name flats by a list.** The list would be per language, and the Pack already tells the two apart.
- **Index the bare number of a value that starts with a word.** It needs a rebuild, and the Pack already holds the word and the number in one term.

### A Japanese address line and a free text address share the block listing

Where. `search_variants` in `src/search/text_search.rs` and `japanese_listing` in `src/search/japanese.rs`.

The listing applies the resolved city before collecting a limited window of addresses.
A listing from all cities can fill that window with a common block name in other towns.
A guessed number waits for the remaining readings to look for the written number.
A numbered neighbourhood can be stored with numerals different from the ones typed.
A place lookup checks the same numeral forms as the street listing and keeps the whole neighbourhood after a municipality boundary even when its name contains another place marker.
In the 540 address replay on the planet Pack, 244 fielded answers lay within 100 metres of the supplied point, up from 194 on the original build.

### A geocoded row refuses what search merely ranks down

Where. `TextSearcher::geocode_address` in `src/search/fields.rs`.

Geocoding a structured row is stricter than search.
A hit outside the row's stated postcode is no answer, where in search it only ranks down.
A street standing in for a missing number must have a given postcode confirmed by postcode data, not merely uncontradicted.
A stated area must be confirmed and a name the Pack has never heard of neither confirms nor rejects.
A row is judged by the same placement verdict as a query.
It keeps only answers inside every stated place, or inside the stated town but outside its detail, and the stated places standing in when nothing else is kept.
A district written where the town goes holds a house in any town of that district, for a row as for a query, since register rows often write the county or municipal district in the town field.
A parse with no house number ("997" read as a unit) is not given as an exact house, because search would answer it with the street group's first address, a house the query never named.
A weaker parse that reads the number as a unit or a word is refused for the same reason.

Rejected.

- **Accept the street stand-in as search does.** The query fell through to parses that matched another street, "10 Eruera Street" to "10 Kevin Street".

### Another form of the written address is a reading, never a second search

Where. `form_texts` and `TextSearcher::read_forms` in `src/search/readings.rs`.

Other forms of the written address are read as more readings of the same request and searched in the same pool.
They are a French number suffix joined to its number ("6 quater" as "6quater"), a number written in another form, the stored forms of a row's number, an ordinal before a street type written as its number with the type in full and abbreviated, and the streets of the town that an abbreviated street begins.
They run only when no answer in the pool already reads the number and the street with no stated place unmatched, and no namesake outside the stated places was found, since a wrong-state query would otherwise run them on every namesake.
A form's answer joins the pool only when it confirms the written address, and a number form that two different addresses confirm adds nothing.
When the query has no focus and an answer missed its postcode, the stated postcode's own point is the focus of the forms.
A neighbourhood written with its town is judged by the placement verdict and needs no form.

Rejected.

- **Run the whole search again for each form.** Each run had its own budget, so a numeric street form cost 240 to 840 ms and the neighbourhood retry ran on 73 of 160 wrong-state queries.

### A street standing in for a number is placed on its line, not its centroid

Where. `TextSearcher::place_on_street_line` and `TextSearcher::place_between_neighbours` in `src/search/estimate.rs`.

A street answering for a missing house number is moved to the point halfway along its line by distance.
The centroid is a fine label anchor but can sit off the street.
A point along the line is on the street by construction.
Halfway is measured by distance, not vertex count, so a densely drawn bend does not pull it in.
A number with no record or range is placed between stated neighbours of its own parity, since odd and even numbers face each other on most streets.
Both neighbours and the point between them must lie on a street of that name, so two streets sharing a name in one locality ("Victoria Street") never pair.
The postcode the query names wins, then the closest numbers.

Rejected.

- **Use the street's centroid.** The centroid of an L-shaped or crescent road falls in the space the bend encloses, and on a long road it can be a kilometre from the pavement.

### Areas may stand in for some required words, never all

Where. `TextSearcher::subject_clauses` and `TextSearcher::build_query` in `src/search/queries.rs`.

Words of an area the query states are searched there already, so the subject does not let that area absorb its own copy of a word.
Areas may answer for some required subject words but never all of them.
A word that only describes a street ("road") names nothing and cannot meet the required floor.
Region, country and postcode parts only rank and never filter, because few records state the "ON" a query may write and a record's tags often state a different postcode than the one written.

Rejected.

- **Let areas answer for every required word.** Any street in Mount Eden would answer "10 Eden Road Mount Eden" read as one street name.
- **Count describing words toward the required floor.** Any road in Christchurch would meet the floor for "Ponsonby Road, Christchurch".

### Common-word completion scan is capped

Where. `MAX_COMPLETION_SCAN` in `src/search/mod.rs` and `TextSearcher::common_completions` in `src/search/queries.rs`.

Completing a typed prefix by the most common words reads the prefix terms only up to MAX_COMPLETION_SCAN and gives up past that.
A one letter prefix such as "s" then stands only for "south".
Index order stops at the expansion cap before common words on a planet Pack, so "mar" would never reach "market" without the common-word path.

Rejected.

- **Read every word of the prefix on every keystroke.** The prefix scan is paid per search per keystroke and is too slow for short prefixes.

Evidence.

A planet Pack holds 33,000 words of "mar" (7 ms to read) and 606,000 of "s" (210 ms).

### Confidence and ranker models are sidecar files, not Pack sections

Where. `Model` in `src/search/confidence.rs`; `Ranker` in `src/search/rank.rs`.

The calibrated confidence model and the learned ranker are sidecar files beside the Pack file.
A published Pack is immutable and mapped by the servers reading it, and a planet Pack is too large to copy for a few hundred bytes.
The model is fit after the build, from data the build never sees, and may be refit at will.
Each file names its Pack by fingerprint, and a Pack refuses a model fit to another, because a rebuilt Pack ranks differently.
A Pack with no fitted model gives no confidence at all, not a made-up one.

Rejected.

- **Store the model as a Pack section.** The Pack is immutable and mapped by live servers, a planet Pack is too large to copy for a few hundred bytes, and the fit happens after the build.
- **A default confidence for Packs without a model.** A made-up confidence would not be a calibrated probability.

Evidence.

The sidecar is named pack.confidence.json for pack.ogp, and the ranker is a sidecar in the same way.
The Pack match is checked by Container::fingerprint.

### Places are found through one place table beside the Pack

Where. `src/pack/places.rs`; Resolve and Judge in `src/search/placement.rs`.

Every named place of a Pack is one entry of a place table, kept as a sidecar file named pack.ogp.places beside the Pack.
An entry holds the place's extent, the sorted list of context tuples it covers.
Resolve finds the places a query names through the table, and two places nest when their extents share a tuple.
Judge counts a record inside a stated place when its tuple lies in the place's extent.
The table is tied to its Pack by fingerprint, and a server builds it when it is missing or stale, so there is one code path.
The parse query command reads a table that matches its Pack and never builds one, so it runs on a read-only folder, and without a table it reports nesting as unchecked.
A town name written on at least a fifth of the addresses of a tuple gives a Named entry holding that tuple.
The fifth is low enough for the mailing name of an unincorporated area, written beside the county's own names, and high enough that a stray locality names nothing.

Rejected.

- **Build the table only by the pack places command.** A server would then need a second path for a Pack without one.
- **A Named entry for any name written in a tuple.** One stray address would put a town where it is not.
- **A Named share of one half.** A tuple whose addresses split between a mailing name and the incorporated town would name neither.

Evidence.

US-CA builds in 24 s and is 109 MB with 28,697 Named entries, and the planet builds in 117 s and is 920 MB with 247,954.
Of the 29,000 addresses with postcode 84123, 17 write Salt Lake City, so no Named entry puts that postcode in Salt Lake City.

### House numbers and short words are never typos

Where. `allowed_edits` in `src/search/mod.rs` and `MIN_TYPO_CHARS` in `src/util/text.rs`.

Words shorter than MIN_TYPO_CHARS and any word holding a digit are matched only as written.
A house number, postcode, unit or route number is never a typo.
Words of four to six characters allow one edit and longer ones two, and each replacement character from a wrong encoding counts on top.

Rejected.

- **Typo tolerance on numbers.** In a dense run of numbers every edit names another real address, so "12 Main St" is one edit from "13 Main St".
  One edit also turns most words of two or three letters into many others.

### Every answer is judged once against the stated places by area ids

Where. `Placer::judge` in `src/search/placement.rs`.

Each reading's stated town, its detail, a district written with the town, the region, the postcode and the countries are resolved once to area ids, keeping the ids that nest with each other.
Every candidate of the text search is judged against them from its admin chain, read once per context tuple, and each stated level holds, partly holds, is silent, or contradicts.
A candidate found by a lower reading is also judged by the best reading's places that its own reading does not resolve to a place.
A lower reading that writes those words as a place that does not resolve ("arizona" read as a country the Pack lacks) takes the best reading's piece with the best reading's nesting, and that piece writes its part of the match.
A detail adopted this way holds, partly holds or is silent, and never contradicts, since the lower reading may read its words as the street ("4634 boulevard St-Martin Ouest, Laval").
A town partly holds a record in a longer town whose name holds its words ("Warwick" in West Warwick), a record in its postcode when it is that postcode's postal town, and a record near its point when it has no boundary.
A town is silent for a record that lies in no town, no district and names no locality, and such a record is kept unmarked.
A town known only by name has no boundary, so its home areas stand in for one.
They are the district, or else the region, of each area record in the Pack that carries the name, read once per request.
A record outside every home area contradicts the town.
A record inside one contradicts only when its chain holds a town mapped as a polygon (Locality to SubNeighbourhood tier) that does not carry the name, and is silent otherwise ("506 Meherrin Run, Yorktown" in Bethel Manor, a point settlement in York County).
When no area record of the name has a chain, nothing is proven and every record without the name is silent.
Addresses that carry the name do not bound it, since such names are often used inside a town of another name ("CPG" on addresses in Prince George, "Lorton" in Kingstowne).
A detail is a finer place written with its town ("Mount Eden, Auckland").
A record in the town and in no other finer place is kept unmarked, with the locality partial.
The verdict is the only judge of placement on the text search, and the answer carries it as its placement.

Rejected.

- **Judge by name sets.** Word subsets let a neighbouring town pass, and "IN" was read as India.
- **Filter by level.** A region then held nothing, and 573 of 840 planet swapped queries were answered outside the stated region.

### Neighbour search radii fit lots and divided roads

Where. `NEIGHBOUR_STREET_RADIUS_M` in `src/search/estimate.rs`, `ROAD_SETBACK_M` and `STREET_DISK_M` in `src/search/mod.rs`.

An address point may lie 100 m from its street, which covers the depth of nearly every lot including large buildings behind parking, while a point between addresses on two streets of one name lies far from both.
A neighbour on a divided road may lie 200 m from the road line, since the line runs down the median and lots along either carriageway sit further.
A street answer sits at the centre of the densest 100 m disk of its address points, since an answer within 100 m is the goal.
Two pieces of one road are one answer, not a tie between two.

Evidence.

Lots sit 100 to 200 m from the line on the widest divided roads.

### One Pack over several countries, filter narrows without ranking

Where. `build` in `src/builder/osm.rs`, `parse_countries` in `src/http/server.rs`, `TextSearcher::countries_query` in `src/search/queries.rs` and `Filters` in `src/search/mod.rs`.

One Pack covers several extracts.
The four PBF passes run once per input because the node pass stores coordinates in id order, which only holds within one sorted PBF.
All records land in the same sorters, so boundaries, record write, seal and parser training run once over everything.
That keeps one text index with one set of collection statistics, so BM25 scores stay comparable across regions.
The country filter narrows and does not rank, so a hit keeps the score it had unfiltered.
Country and other filters are exact terms and ranges wrapped in a constant-score query at zero.
They narrow what is answered and never rank it.
The index and its collection statistics stay whole, so scores stay comparable across the countries in one Pack.
Only the request's `countries` parameter reaches `Filters.countries`.
A country written in the query is a stated place judged by the verdict, and no longer narrows the search.

Rejected.

- **A Runtime per country behind a router.** The scores being merged come from different indexes and are not comparable at all.
- **A plain term query for the country filter.** It would add its own BM25 score to every hit, and that score depends on how many records the country holds, so the same query would rank differently filtered than unfiltered.
  That brings the cross-index score comparison problem back inside one index.

### A territory answers to its own country code and to its country's

Where. `territory_code_from_tags` in `src/builder/osm/boundary.rs`, `territories` in `src/pack/mod.rs`, `in_countries` in `src/search/reach.rs` and `in_territory` in `src/compat/mod.rs`.

ISO 3166-1 gives some areas inside a country a code of their own, such as `PR` for Puerto Rico and `HK` for Hong Kong.
OpenStreetMap maps them inside the outline of the country, so San Juan lies in the United States and in Puerto Rico.
A record is filed under the code of its country, and under the `ISO3166-1:alpha2` of itself and of every area around it that is not a country.
`country=PR` and `country=US` both find San Juan.
The code travels with the other tags of the area, from the admin areas snapshot to the Pack.
The country of the answer stays the United States, and the region keeps its ISO 3166-2 code.
The HERE, Mapbox and Precisely endpoints filter the answers to a coordinate or an id themselves.
They accept the code of the country in the answer, of any territory around the answer, and of any around the point asked about.
The index holds the codes as one value, `US PR`, and splits it at the space.
The code of the country stands first, because ranking reads one country per record and takes the first.

What is not promised.

- Antarctica, Palestine, Svalbard and Jan Mayen, the US Minor Outlying Islands and Western Sahara carry a code in OpenStreetMap only on outlines og does not keep, so their code finds nothing.

Rejected.

- **Make a territory its own country.** `country=US` would lose Puerto Rico, `country=FR` Réunion and `country=CN` Hong Kong, and the country of every answer there would change.
- **A list of territories in the code.** It would have to be kept by hand, and OpenStreetMap already states the codes.
- **Read the code from ISO 3166-2, as in `US-PR`.** Christmas Island, the Cocos Islands and Norfolk Island have no such code, and Réunion is `FR-974`.
- **Every country outline around a point.** The outlines of Russia and Ukraine both hold Crimea, so its places would answer to both.
- **Each code as a value of its own.** Once one record holds two values, the index stores for every record where its values start. In a Pack of 1,845,530 records the stored columns grew by 2.5 MB that way, and by 12 KB with one value.

Evidence.

In the outlines of 2026-12-21, 29 codes stand on an area below country level that og keeps.
None of them could be found by its own code before.
Pelias filters the same way, on the country or the dependency of a record.

### Per-country confidence models are shrunk toward a pooled model

Where. `COUNTRY_PRIOR`, `POOLED_RIDGE` and `fit_logistic` in `src/search/confidence.rs`.

One pooled logistic model is fit over every country, and each country's model is held toward it by a prior of strength 10 per feature.
At an even chance an example adds a quarter to the curvature, so a few dozen examples are needed to move a weight, and a country with a handful of examples keeps the pooled model.
The pooled model has a ridge of 1 per feature so a feature the data never varies, or one that separates the examples perfectly, keeps a finite weight.
The bias is left free.

Rejected.

- **Fit each country on its own.** A country with a handful of examples would get unstable weights.

Evidence.

COUNTRY_PRIOR is 10.0 and POOLED_RIDGE is 1.0.
A Hessian diagonal of strength plus 1e-9 keeps the system solvable when nothing holds a weight.

### The confidence model reads how each stated part matched, and refuses a version 1 fit

Where. `FEATURE_NAMES`, `Features::inputs`, `observe` and `Model::load` in `src/search/confidence.rs`; `rate` in `src/search/mod.rs`; `holdout` and `Report` in `src/calibration.rs`.

The confidence model has 39 inputs and its sidecar is format version 2.
Beside the 23 inputs of version 1 it reads how the house number, street, unit, postcode, town, region and country the query states each matched the answer.
It also reads which reading of the query found the answer, how far that reading's parser score lies below the first reading's, and whether the nearest different answer matched the same parts.
Two answers can agree on the pass and the margin and still differ in whether the stated town held, which is what a caller most needs rated.
The reading index is capped at MAX_READING and the parser gap is held between MIN_PARSE_GAP and 0, as the dropped word count and the margin are bounded.
The parser score is an unnormalised path score, so an unbounded gap on a long query could pass anything calibration saw and drive the rating to 0 or 1.
A gap that is not a number rates as the lowest gap, because a reading with no usable score cannot be called close to the first one.
Calibration holds out every fifth location, not every fifth row.
Every row at one quantized point, and every query written from those rows, falls on the same side of the split, and the ranker and the confidence model share the split.
The report keeps the two sets apart.
`fitted` and `held_out` each count their own rows, queries, examples and correct answers, and the Brier score and the country figures carry `held_out` in their names because they cover that set only.
A version 1 sidecar is refused with the error that asks for a new fit.
Calibration opens the Pack without reading either sidecar, so the fit that error asks for can replace a refused file, and the old files stay until the new ones are saved.
Its weights were fitted to the margins, passes and eligibility of the ranker before the rework, and the Pack fingerprint cannot tell that the ranker changed under an unchanged Pack.
No Pack carries a sidecar yet, so the refusal costs nothing.
Focus is not an input, because calibration asks no focused query.

Rejected.

- **Load a version 1 model with the new weights at zero.** It would serve probabilities fitted to another ranker's margins as if they were calibrated, and it keeps a second read path for files that do not exist.
- **Keep `has_focus` and `focus_band` as inputs.** With no focused query in calibration both columns are all zero, so the ridge holds their weights at exactly 0 and the inputs are dead when serving.
- **Hold out every fifth row.** Two rows at one point, or two spellings of one address, would sit on both sides of the split and the held-out figures would flatter the model.
- **Feed the reading index and the parser gap in raw.** One ridge strength would act on inputs of very different scale, and a value past the fitted range would extrapolate to a rating of 0 or 1.
- **Report one `examples`, `correct`, `brier` and `countries`.** The counts covered both sets while the Brier score and the countries covered the held-out set, so dividing one by another mixed two populations.

Evidence.

FEATURES is 39, MODEL_VERSION is 2, MAX_READING is 8, MIN_PARSE_GAP is -8.0 and HELD_OUT_EVERY is 5.
The three best readings of five hand-written queries on the US and Canada Pack lay at most 4.9 apart in parser score.
The two bounds are a judgement from that small sample, and no model has been fitted with them yet.
The tests are `a_sidecar_of_another_version_names_or_width_is_refused_with_the_refit_error`, `a_focus_does_not_change_the_rating_of_the_same_answer`, `a_reading_or_parse_gap_past_its_bound_rates_as_the_bound` and `variants_of_repeated_locations_share_the_same_holdout`.

### Places used in more than 4096 cells keep only an extent

Where. `PLACE_CELLS` and `direction_spellings` in `src/search/structured.rs`.

A place used in more than PLACE_CELLS (4096) grid cells, such as a region or a large city, stores only its bounding extent.
A cell list that long filters little that a box does not, and costs each query more to read.
Separately, direction_spellings adds or removes a direction word at either end of a street name, but a name of one word besides the direction keeps it, because 'north street' is a name, not a direction.

Rejected.

- **Store every cell of every place.** A list that long filters little a box does not and costs a query more to read.

### Ranker and confidence model apply only to numbered queries

Where. `Numbered`, `rate` and `TextSearcher::search` in `src/search/mod.rs`.

The calibrated ranker and the confidence model are fitted to queries that state a house number, so they order and rate only those.
A query for a town or a street keeps the order its own words give, and a fallback is never rated by the model.
On a calibrated Pack every fallback carries confidence 0, whether or not the query states a house number, because a fallback is by its own mark not what the query asked for.

Rejected.

- **Apply the ranker to every query.** It was fitted only on numbered addresses, so its order and ratings would be unfounded elsewhere.
- **Leave a fallback unrated when the query states no house number.** The schema promises 0 on a fallback, and a caller that filters on confidence would pass the one answer marked as a stand-in.

Evidence.

The test is `a_fallback_rates_zero_whether_or_not_the_query_states_a_house_number`.

### Road names join by words, with a 1,000 m link and a 3 letter glued type

Where. `ROAD_LINK_M`, `MIN_GLUED_TYPE`, `StreetParts::of` and `RoadName::same_road` in `src/search/road.rs`.

Two pieces of one road join when the names match and they lie within 1,000 m, which is farther than the gaps between address points along most roads and nearer than two roads of one name in one town usually are.
A street type glued onto a name is split off only when at least 3 letters of it are glued, because the tables list one-letter endings that end many names.
A word is split off a street name only while a word that names the street is left, so North Street is the name North and the type Street, never a direction and a type alone.
A short type form may stand for more than one word, as st stands for street and saint.
A direction only one name states does not tell two names apart, but two different directions do.

Rejected.

- **Split off every glued type ending.** One-letter endings end many names that are not types.
- **Always peel direction and type words.** North Street would be left with a direction and a type and no name.

Evidence.

Examples are Roosevelt Boulevard against E ROOSEVELT BLVD, Pražská třída against Pražská tř., and hauptstr read as haupt str.
The link distance is ROAD_LINK_M = 1_000.0.

### One budget per request, counted in work

Where. `Request` and `Budget` in `src/search/request.rs`, `readings` in `src/search/readings.rs`, `TextSearcher::request` in `src/search/mod.rs`, and `walk` in `src/search/top.rs`.

Each API call makes one `Request` and passes it to every stage and nested call, so they share one memo and one reading of the text.
The handler makes it with `TextSearcher::request`, and no stage makes its own.
A question passes through up to a dozen lookups, such as the place typed alone, the places in an area and the addresses, and `Request::for_a_lookup` gives each the whole budget.
So what a lookup finds never depends on what an earlier one spent, and a lookup shares its count with the stages and calls inside it.
A respelling asks them all again, at most four times and only while nothing was found.
Telling what is asked for from where reads the text once for each of at most sixteen splits, and once more for each respelling, and `typed_places_within` keeps all of that within the budget of the addresses typed.
Each text is read once for addresses and once for places, since the two read it with different dictionaries.
A lookup walks at most `MAX_WALKED` (350,000) documents, about what 300 ms walked on the measured hardware.
A walk adds what it read to the lookup's count every 4,096 documents and stops once the budget is spent, answering from the documents it read, so no lookup walks more than `MAX_WALKED` plus 4,096.
The search stops starting new walks after 65,536 record block reads on its worker.
The meter counts block accesses, including cache hits, so it measures work independently of disk latency.
The last batch and the records needed to present the results can take the count past the threshold.
The neighbour search uses the same walk and the same area limits as the request.
The postcode distance used to select a candidate window comes from the middle of the indexed extent.
Judge still uses the record itself for the final placement.
Reading the point from every record in a large result set spent the read budget before reaching the house in "190 Route du Château 40330".
The distance test checks that selecting the window reads no record blocks.
A pipeline run (the search, the stand-in search and each retry of the same request) runs at most `MAX_SEARCHES` (16) searches, best reading first, so the count cuts the readings least likely to answer.
The first search of a run always runs, and once the documents are spent it walks nothing.
The wall clock only times the whole lookup out with a 503, so an answer never depends on how loaded the machine is.
A record remembered from an earlier request counts the blocks its first read took, so an answer never depends on what was asked before either.

Rejected.

- **A 300 ms budget per call.** A loaded machine cut readings an idle one searched, so answers changed with load (7 known-issues verdicts and 12 of 7,983 register tops), and nested calls each started a fresh budget.
- **One count for all lookups of a question.** Four texts in the Netherlands, such as "kerk ma n", spent it on looking for a place of that name alone, and the search for places after it read nothing and answered nothing.
- **Remember the last texts read across requests.** It hid that one question read its text again in each stage, needed a lock, and did nothing for the first stage of a new question.
- **One search count shared by the retries.** The main search spends its 16 searches on a query that only a retry reading answers, so the row retry of a number written with its block was lost; it is shared once the retries become readings.

### Search keys use the Latin-ASCII table, and exact keys keep accents

Where. `search_key`, `exact_key`, `split` and `replaced_characters` in `src/util/fold.rs`.

A search key is NFKC, lower case and Latin letters written in ASCII by the CLDR Latin-ASCII table (lodz for łódź, strasse for straße, orsted for ørsted).
Decomposing and dropping marks alone would leave ł, ø, ß, æ, đ and ı as they are because they carry no mark.
The exact key keeps accents (NFC, lower case), so a query spelling a name exactly ranks it above a plainer namesake (Taupō over Taupo).
Words are runs of letters and digits, and a mark continues the word before it, so a decomposed wa+macron+naka is one word.
A replacement character (a letter a wrong encoding lost, as in Ch?teauneuf for Châteauneuf) stays inside its word, one edit from the letter, so a typo tier can reach it, and a run of only replacement characters is a gap.
Conjoining jamo compose only across letters, so a word written with them has no key a query can equal.

Rejected.

- **Decompose and strip combining marks only.** Letters such as ł, ø, ß, æ, đ and ı carry no mark and would stay unfolded.
- **Drop the replacement character or treat it as a word break.** It would cut Châteauneuf in two instead of staying one edit from the real spelling.

Evidence.

lodz, strasse, orsted, Taupō versus Taupo, Châteauneuf with a replacement character.

### Stated places are the parser's place pieces, resolved to area ids

Where. `Placer::resolve` in `src/search/placement.rs`, and `TextSearcher::place_runs` and `TextSearcher::postal_town` in `src/search/queries.rs`.

A Locality piece is looked up among areas and a Region piece among regions, by its written key, the parser's correction, its expanded key and its joined initials, and it holds the ids all these forms find.
Each id's tier comes from its record's layer.
A form of a Locality piece that finds no id but is the whole name of some place in the Pack is judged by name as a town known only by name ("St John" is also "Saint John").
A record holds such a piece when any form holds it and contradicts it only when every form does, and a form with ids is never judged by name, so a namesake does not hold by carrying the name.
A form that names no place is no form, so a street type read into the town ("2nd St Neola") adds nothing.
A Locality piece that is no area as a whole is read as the names in it, longest first.
Pieces that share an id or nest keep the ids that nest.
When the parser reports that a reading's places do not nest, or no id of a piece nests with another piece, every piece keeps all its ids.
An outer and an inner town become the town and its detail.
Neighbours named in one part ("Serfaus Fiss Ladis") count as one town that any of them holds when each has ids, none names only regions, and no two nest.
A Locality piece or name that names only regions is the region, and when it repeats the written region its locality part is written from the region ("1 Pariser Platz, Berlin, Berlin").
A two-letter word after a stated town, with nothing but a postcode or a country after it, is the stated region when the parser labelled it other or locality and a region whose subdivision code ends in it lies in a country where the town has an id ("100 Main Street, Columbus, IN").
A two-letter word the parser labelled country is read the same way when its own country is not covered by the Pack, or when the town has ids and none lies in that country ("springfield ma" is Massachusetts, while "123 Main St, Toronto, CA" stays Canada).
For that word the town may be the whole subject of a reading that has no house number and no other town ("springfield, ma").
A two-letter word names a country only by its own country code, never through another name of a country.
The parser's labels stay as they are, so a code it labelled street keeps that label, and a two-letter word that is the only place word keeps the parser's reading ("Main St, LA").
A town also holds an address that names it while no area of its chain carries the name, the mailing town.
A postal town is found from the Pack's own addresses, so no table of postal towns is needed ("Alexandria, VA 22310" is a postal town over part of Fairfax County).
A town with no boundary partly holds the records whose few nearest settlements mapped only as a point include it.
A district that is the finest stated place holds every record whose chain holds it ("22 Bruce Street West, Huron" in Goderich).
A district that holds a town of the same name holds only a record that lies in no town (Providence County, Woonsocket).
A Region piece written with no town is also looked up among areas, and a record that one of those towns holds by the town rules holds the piece ("1364 East Bonnie Brae St, Ontario" in Ontario, California).
A district written with a town ("Cranston, Providence") holds by chain membership.
A name without an id is judged by whole name when the index knows it as an area word, and only ranks otherwise.

Rejected.

- **Read place words again from the raw text.** Fifteen resolvers disagreed with each other and with the parser.
- **Treat any name word as the area.** Dayton's node would then be a sign that Clayton is Dayton, and the name of a county that holds many towns would stand for one of them.

Evidence.

Bootle is a town with no boundary of its own, and its streets lie only in Sefton's.
Seaforth in Huron East and Grey Lynn in Auckland have no boundary but an address can state them.
The parser labels a region code after a town as a region in 71 of 80 own-state queries and 38 of 80 wrong-state ones, and as other or locality in most of the rest.
"47 Douglas Avenue, St John, NB" found only St. John and St. John's under the written key, so the house in Saint John was judged outside until the expanded form counted.
Of 215 register pieces that gain a form by expansion, 9 forms name a place, all of them saint towns.

### An answer outside a stated place is a marked fallback

Where. `Placer::keep_outside` in `src/search/placement.rs`, called from `search_variants` in `src/search/text_search.rs`.

An answer that a stated town, detail, region or country contradicts is marked `fallback`, with the contradicted part `unmatched`, and comes after every found answer inside the stated places.
For a query with a house number it is kept only when no found answer lies inside and a town is stated, and then in two cases.
Every stated town and detail is the record's own by its whole name, which keeps the namesake town in another region and the stated town under a wrong region or country.
Or the stated town is the only stated place that contradicts the record and the record shares a home area with the town, which keeps the house in a mailing or neighbouring town of the same county ("6101 South Elsie Ct, Salt Lake City" in Taylorsville).
A found answer is an inside answer that carries the house number of the query's first numbered reading on a street that has every written street word.
For a query without a house number every such answer is kept, after the inside ones.
A spot the structured stage finds outside the stated places is never its answer, and joins these candidates instead.
When every answer lies outside the stated places or there is none, and no layer is asked, `with_fallback` in `src/search/fallback.rs` runs the fallback search and puts its answers after the outside answers that match the house and the street and before the rest.
Text and separate fields both call it, so one rule decides when the fallback search runs and how its answers are merged.
A row given as separate fields keeps no outside answer (`row_keeps` in `src/search/fields.rs`), so for a row the fallback answers stand alone.

Evidence.

534 of 573 confident wrong-region answers on the planet sweep were the real address in its true region, so dropping the namesake loses the house, and presenting it as sure misleads.

### When stated places do not nest, the town orders and the other place marks

Where. `Placer::judge` and `Placer::keep_outside` in `src/search/placement.rs`.

When a reading's places do not nest ("2915 North Chester Avenue, Indianapolis, Arizona"), an answer the stated town holds while another stated place contradicts it is placed misstated.
It is marked `fallback` with the other place `unmatched`, it is kept whenever it is found, and it comes after the answers inside every stated place.
It never settles the query, so the later readings still run and any inside answer they find comes first.
The town orders, since it names the address more precisely and the house can lie in only one of the two places.
Between two towns, the first written orders.

Evidence.

534 of 573 confident wrong-region answers on the planet sweep were the real address in its true region.

### A written country is judged like a written region

Where. `Placer::judge` in `src/search/placement.rs`.

A country written in the query no longer narrows the search.
A record in another country is placed abroad, marked `fallback` and ordered after the others.
The request's `countries` parameter stays the only hard country filter.

Why.

One rule serves every stated level, and a country word the parser reads wrongly can no longer empty the search.

### A direction distinguishes streets of the same name

Where. `street_contradicts` in `src/search/judging.rs`, `found_inside` in `src/search/pool.rs` and `rank_pool` in `src/search/answer.rs`.

When the name agrees, a missing or conflicting direction and a conflicting street type count against the answer.
A street without a recorded type may still match.
A house beside the stated town stays in the pool while the search looks inside the town.
Stopping there hid the range on King Street West in Toronto behind a rooftop on another street.
The range answers "12 king st w Toronto" even though King Street Crescent and King Street East both have a number 12.
A numbered answer that matches the street and the stated region leaves out alternatives that contradict that region.
When only the house in another region fits, it can still lead as a marked fallback.
A letter can abbreviate both a street type and a direction in different languages.
The forms for “R” include “Rue”, so a written “R” agrees with a record that spells out “Rue”.
In a query with a house number and postcode alone beside the street, a missing postcode on the exact house is weaker evidence than an explicit conflicting postcode.
The latter can keep a different street in the requested postcode ahead.
The former leaves the exact street first.

### A place boundary survives adjacent region labels

Where. `QueryPlan::from_tagged` in `src/search/plan.rs` and `TypedPlaces::addressed` in `src/search/completion.rs`.

A municipality and its province can share a name.
When a separator divides two consecutive region runs, the earlier piece is a locality candidate and the later piece remains a region.
Joining those pieces into a single name lost the written province in “Paardenmarkt 61, Antwerpen, Namur”.
A resolved region code ends a typed address even when a street word also starts with the code.
When a numbered address resolves its places, completion can use its house or estimate within the same request budget.
The search for a substitute place has a minimum candidate window so a small response limit cannot hide the town behind the country.

### Typed places use the whole name before a guessed split

Where. `stated_places` and `order_places` in `src/search/place_search.rs` and `named_by_every_word` in `src/search/completion.rs`.

A final letter can begin the second word of a town.
When the whole locality is a known prefix, a guessed split cannot make that letter the containing region.
For a typed name followed by its country, the best known locality comes before a region of the same name.
This applies whether the country came from its code or its place record.
A difference in accents can otherwise put a small settlement above the city whose name the user typed.
A region and one of its cities can share a name.
If only the region contains the earlier place, completion can still offer landmarks in the city.
A separate field can still name the region.
Spaces in a postcode leave its identity unchanged, so an exact postcode stays ahead of a house followed by a street prefix.
A type glued onto a name counts as a type ("plein" of "wilderinksplein") and is left out of the key, so "Hauptstr", "Hauptstraße" and "Haupt Straße" key as one.
But two streets differing only by the glued type stay two, and the one of the type written answers.
Names of fewer than three letters take no glued type ("16th").
A word that is both a type and a name ("st", "dr") cannot be read one way, since "Main St" is "Main Street" and "St Johns" is "Saint Johns", so a street has a second key and record and query are keyed both ways.
Street type abbreviations are searched as extra full forms and not rewritten in the indexed text, since they are too ambiguous across languages ("pl" is "place" and "platz").

Rejected.

- **Reject streets whose type or direction differs.** A query may write a street's type wrong, so a hard rejection would lose the right street.
- **Rewrite abbreviations in the indexed text.** Abbreviation lists are ambiguous across languages ("pl" is "place" and "platz"), so the query asks for each form instead.

### A house is looked for by its street's main name when another name was typed

Where. `renamed_streets` and `read_forms` in `src/search/readings.rs`.

A house is indexed under the street name its own tag states, which is nearly always the street's main name.
When a numbered query finds no such house but does find a street by one of its other names, the same query is read once more with the street's main name in place of the one typed.
Everything else the query states is still checked, and an answer that found its house never runs this.
It reads names the street already holds, so it adds nothing to the Pack and holds for any language.

Not done.

- A house tagged with its street's second name is found by that name only, since trying every name of a street for every missing number would cost a search for each.

Rejected.

- **Index each house under every name of its street.** It would grow the text index by every language of every street for the few queries that need it.

Evidence.

`a_house_is_found_by_every_name_of_its_street` asks for houses by every name of random streets in ten scripts.
On the Valencia extract of 2026-12-22, houses asked for by another name of their street came first 199 times in 246, up from 165.
200 houses asked for by their street's own name and 249 numbers no house has were answered exactly as before, with no measurable change in time.

### A structured answer that settles ends the query

Where. `TextSearcher::structured_stage` in `src/search/structured_search.rs`, `settles` in `src/search/judging.rs` and `TextSearcher::search_variants` in `src/search/text_search.rs`.

The structured index looks up each numbered reading's street inside the places Resolve gives for its town, detail and region, one gazetteer entry for each.
Every spot it finds is judged as a text answer is.
A spot settles when it is an address held by every stated place that resolves, none of them only partly, no place piece is unresolved, and it has the house number exactly, a street matched by its own key, no typo, no dropped or optional word, no contradicted postcode, and the unit the query states or none when it states none.
A reading settles only when exactly one of its spots settles, counting spots the answer list would merge into one item as one, since two such spots leave open which one is meant.
A spot that a reading ranked before places outside the stated places does not settle through a later reading, since the reading more likely meant already judged it.
Nothing found later can rank above a settled spot, so the search stops at any `limit`, and the list may hold fewer than `limit` answers.
Other records the lookup finds at the settled spot itself, such as the building and its flats, follow it, each judged as the spot is.
A spot placed outside the stated places joins the pool as an outside candidate.
Until answers are ordered by one key, a spot that does not settle is not pooled.
Each such spot is judged under the first reading that found it, and the spots placed inside answer only when the text search finds nothing inside.
A query that states no place is left to the text search, since a countrywide read of a street's houses is the text search's work.

Rejected.

- **Two fitted models deciding between the stages.** They ignored the stated region and let a town-only match answer.
- **Answering only when the stage filled `limit`.** Most own-state queries then ran both stages.

### Typed fragments favour what is near the caller

Where. `mix_suggestions` and `TextSearcher::suggest` in `src/search/mod.rs`.

Autocomplete orders by the query because scores over different fields do not compare.
A leading house number puts addresses first.
Otherwise a place whose name starts as the query comes first, then addresses, then other places.
A part typed in part ranks what lies within the caller's reach before what lies beyond, so "rest" by a Baltimore restaurant is the restaurant, not a rest area a state away.
With a caller, the candidates other than whole names are taken nearest group first (within 5 km, within reach, beyond) before the list is cut, so thirty bus stops named after a street across the region do not push out the street around the corner.
Being within 5 km does not lift a point of interest that only holds the typed word further in while something within reach is called what was typed, so "Miranda" across Buenos Aires is the street and not the community centre Miguel Miranda nearby.
An area counts from its first letters, so "Kreuzb" across Berlin is the district and not the shop Liebling Kreuzberg Zeiten nearby.
Where nothing within reach is called so, the nearby one leads.
A town stated in full comes before one whose longer name only contains it, so a street in Groningen precedes its namesake in Midden-Groningen.
That is read where the town ends the text, so "Groningen Parklaan" may list the street in Midden-Groningen first.
An incomplete address goes to the full search only when the list would be empty, not on each keystroke.

Rejected.

- **Compare scores across fields.** Scores over different fields do not compare.

### A street that is typed has its row in the search box

Where. `seat_typed_street` in `src/search/reach/typed_street.rs`, called by `suggestions` in `src/http/server.rs`.

The order above can leave a street out.
A list holds five or eight rows, and what lies within 5 km comes first, so eight pharmacies nearby took every row of "pharm" and Pharmacy Avenue, 11 km away, had none.
A famous place is listed before all that is not known, so "church street" gave Jarvis Street Baptist Church, whose name has both words somewhere, before Church Street.

One rule now runs after the list is ordered.
A street within reach whose own name is what was typed, each word written out or shortened, comes before every place that only holds those words in its name, however well known that place is.
Only what is called so itself stays before it: a town, a station or a shop of that name.
The short forms are those of the street type lists of every language, read both ways, so "church st" finds Church Street and "king st w" King Street West, and the other way round.
A street that lacks only its direction counts as typed too, so "queen st" gives Queen Street West before a hospital on that street.
The directions are those of every language in libpostal's lists, before or after the name, and at least a name and one more word must be left without them, so "avenue" is not Avenue D.
A street whose name only begins with what is typed keeps one row, after the places that are called so or whose names begin so, and not before the third.
When the list has no such street, the street index is asked for one, with the same words and near the same point.
The row it takes is that of the last address, street or place listed, never a town's, and where only towns are listed the street has no row.

A text that is itself the word for a kind of place, such as hospital in the language spoken there, keeps the places whose names begin so before a street of that name, which keeps its row.
Without a location only a street typed in full is moved, since a street somewhere in the world that begins with some letters says nothing.
A text with a house number at its start keeps its houses first, with one exception in `seat_typed_name_before_houses`.
A place whose whole name was typed comes before a house whose street is still being typed, so "7 eleven" is the shop before 7 Eleventh Street, and "7 eleventh st" is the house.

Rejected.

- **Put every street and house that begins with the text before nearby places that hold it.** Some street in a city begins with almost any four letters, so those places would never be listed.
- **Put a street of one plain word, such as Colón, after a famous place that holds the word.** Tried on the names of 19 cities, it kept 2 half-typed places first, and took the first row from 12 streets and 4 towns typed in full.
- **Leave the order and only list more rows.** The box shows few rows, and the street stood 15th.

Evidence.

The names of places, streets and towns in 19 cities were typed from the middle of each city, whole and as half their letters: Berlin, Buenos Aires, Delhi, Istanbul, Jakarta, Kyiv, London, Madrid, Mexico City, Moscow, New York, Paris, Rio de Janeiro, Stockholm, Tehran, Tokyo, Toronto, Turin and Warsaw.
Against the order above alone, 1,900 streets typed in full came first 97.4 times in 100, up from 93.2, with 81 better and none worse.
By half their letters they were among the first five 59.2 times in 100, up from 54.5, with 91 better and 2 worse.
The row is taken from what stood fifth: 17 of 5,700 places and 4 of 926 towns typed by half their letters left the first five.
2,629 real searches for a named place kept their first answer, whole and cut short.
A half-typed text without such a street in its list asks the street index once more.
With the rules above it too, a suggestion for a text cut short took 4.7 ms instead of 3.9 at the median in Luxembourg and 5.1 instead of 4.8 in the Netherlands.

Tests in `src/http/server.rs` give made-up streets in Latin, Cyrillic, Greek, Arabic, Devanagari and Chinese script nearer places that hold their words, known and unknown.
They type each street in full, in every short form the lists have, without its direction in a sample of every language's directions, and by its first letters.
One more checks that a town never loses its row to a street, and one that a place typed in full comes before a house whose street is half typed.
Another names streets by words for a kind of place from every part of the list, and checks that each keeps its row without leading.

### A typed name finds the town or famous place before a nearby namesake

Where. `rank` and `reach_tier` in `src/search/reach.rs`, the famed scan in `src/search/famed.rs` with `Area` in `src/search/completion.rs`, and `kind_said_here` in `src/http/server.rs`.

Autocomplete has broken this ranking on every rewrite, so the rules are kept here.
A match near the caller leads only within its fame tier, so a famous city or region still comes before an unknown shop or restaurant by the caller.
"Los A" from Chicago is Los Angeles, not a restaurant down the road.
When several famous places share the typed name, the one within the caller's reach wins, so "Springfield" from New York is Springfield, New Jersey, and from Chicago is Springfield, Illinois.
A place barely known yields to a famous namesake even when it is near, so "Cambridge" from Boston is the city of Cambridge.
The famed scan reads past the best known names, up to a fixed count, to find a namesake within reach, so a known village next to the caller is not hidden by towns as known farther away.
A famous place typed with its town, such as "Prado Madrid", is found by reading the last words as the town that holds it, judged by the placement verdict.
A category word leads with nearby places of that kind only where it is a word in English, the request language or a language spoken where the caller is, so "Tori" from Milan is Torino and "Mont" from Toronto is Montréal, while "Tori" near Helsinki gives market squares.
A house with the typed number comes before a unit under it, so "Bahnhofstrasse 1" is house 1, not unit 1.1.
An address whose town is written before the last comma is completed while the words after it are still being typed, searched without those words and placed by every reading of the typed text, so "100 W 10th Ave, Anchorage, A" is the Anchorage house.
That house is given only when the placement holds it, and given marked when it lies outside, while a house the placement leaves silent is not given.
While the town itself is still being typed, a single address is picked only when the written words already name a place in full, so "1 Borgata Way, Atla" lists suggestions.
Every reading takes part when typed text orders a list, so a reading of the whole text as a name holds the place itself ("fort worth").
The proof that gives a single address unmarked comes only from readings whose place pieces hold the last word that any reading reads as a place, so a reading that drops the words being typed has no say there ("50 Queen Street West, Fairview, Massachusetts" gives no address when no Massachusetts is known).

Rejected.

- **Put every near match first.** "Los A" near Chicago gave a local restaurant before Los Angeles.
- **Always take the best known namesake.** "Springfield" and "Palermo" gave a far, better known place over the one by the caller.
- **Let a category word lead in any language.** "Mont" from Toronto gave peaks and "Tori" from Milan gave market squares.
- **Prefer a namesake twin by its main name.** It fixed "Cida" for Cidade de Maputo but broke Tokyo and Schiphol.

Evidence.

The cases in `fixtures/ranking/` (`local_town.tsv`, `namesake.tsv`, `city_prefix.tsv`, `landmark_town.tsv`) and the tests in `src/search/reach.rs` and `src/http/server.rs` record each rule.

### A settlement typed in full leads what only begins with its name

Where. `rank`, `settlements_named` and `size` in `src/search/reach.rs`.

Without read counts for places a Pack knows no fame, and a village came after the bus stops, streets and schools named after it.
A country, region, district or locality whose own whole name is the typed text goes before every record of no known fame that lies as far from the caller, a larger settlement first.
Any of its names counts, so Athens finds Αθήνα, but a settlement whose own name is the typed text precedes one that only has it as another name.
Settlements are looked up by their whole name, so one is in the list even when a full window of longer names begins with the same letters.
Records near the caller and better known ones keep their place ahead of it.
A neighbourhood, a farm or a street is no settlement and gains nothing.

Rejected.

- **Give an unread settlement a fixed fame.** Fame also decides how far a place reaches, so every hamlet would reach callers far away.

### Lookups remember names and records, never answers

Where. `Memo` in `src/util/memo.rs`, `ReadMemo` in `src/pack/record_store.rs`, and `Hydrated` in `src/pack/mod.rs`.

One lookup reads the same records and folds the same names in several stages, and the next lookup in the same country reads many of them again.
The Pack never changes while it is served, so what is read from it is kept: decoded records, folded names, postcode weights and dictionary corrections.
Each memo is split into shards so lookups do not wait for each other, and holds a fixed number of entries in two generations.
A full recent generation becomes the older one and what is not asked again falls out, so a scan of the whole Pack cannot grow memory.
Everything remembered is a pure function of the Pack and its key.

Rejected.

- **Remember whole answers.** It makes a benchmark that repeats its questions look fast and does nothing for a new question.
- **Remember what a stage's own search found, by name.** The key had to list every option the search reads, so a new option left out of it would give one caller another caller's answer.
  A stage that costs too much runs less often or reads less instead.
- **Clear a memo when it is full.** A busy server would drop its commonest names at the moment it needs them most.

### Typo automata cache is bounded in states

Where. `MAX_CACHED_AUTOMATON_STATES` and `TypoAutomata` in `src/search/mod.rs`.

Each thread caches Levenshtein automata for the query words it saw last, limited to 16 KiB states (16 MiB a thread).
That still holds every word of a query and those of the queries just before.
Ranking asks every query word against every word of every hit and building a two-edit automaton costs far more than running one, so the cache stays.

Rejected.

- **Cache up to 4,096 automata per thread.** A state is a 1 KiB table and a ten-letter two-edit automaton has about 250, so that came to a gigabyte a thread.
  Lookups run on blocking threads that come and go, so each new thread filled one more.

Evidence.

On 16 CPUs under load the server ran out of memory and refused nearly every request until it was restarted.

### Typo handling scores a corrected word between written and neighbour

Where. `CORRECTED_BOOST` and `TYPO_PREFIX_CHARS` in `src/search/mod.rs`, and `TextSearcher::near_terms` in `src/search/queries.rs`.

The word the parser read a typo as counts for less than a word as written and for more than the other terms near the typo, which count nothing.
Typos are folded into the one search of a query so no search runs again to allow one.
Only index terms more common than the written word are kept as neighbours, because a typo turns a common word into a rare one far more often than the reverse.
"maine" may be a typo of "main", but "main" is not a typo of "maine", and a common word keeps no neighbours.
One leading character must be written as typed.

Rejected.

- **Let each fuzzy neighbour score by its own BM25.** Tantivy's fuzzy query scores every term it matches the same, and a term's own BM25 would rank a rare neighbour of a word over the common word itself.
- **Keep two leading characters as written.** A swap of the second and third letters ("Mcihael") is the commonest slip, one edit with transpositions counted as one, and two fixed characters would rule it out.
  One fixed character still keeps the dictionary walk to one branch.

### A stage forgives only what the list leaves unexplained

Where. `explained` and `rank_places` in `src/search/mod.rs`, `Lookup` in `src/search/famed.rs`, and `nearest_of_category` and `prefer_poi_names` in `src/http/server.rs`.

The search box asks several stages in turn, and the later ones find famous places, kinds of place and shops in a town by forgiving typos or by matching a name in part.
A text of two or more words is explained when one record in the list that is no marked fallback has every typed word in its label, the last one perhaps only begun.
A typo of a famous place, a typo of a kind and a partial name of a shop are then not looked for, because a reading that changes the text cannot beat one that does not.
For a kind only a record whose whole name, or whose street's for an address, stands in the text counts, since "Docteur Kehlen" asks for a doctor in Kehlen even though a street there is called Rue Docteur Elvire Engel.
For a shop in a town the last word must be there exactly, not begun and not shortened, since "Wedo Mode Harde" is a shop in Harderwijk as much as one on Harderwijkerweg, and "Simon Levelt Br" one in Breda as much as one on Breed.
Whole names are still looked up in every stage, so a famous namesake or a shop called exactly so keeps its place.
One word alone is never explained, since a small street often has the spelling of a mistyped famous city.

Rejected.

- **Run every stage and let the ranking choose.** Half of the work on a question already answered went to readings that the ranking then dropped, and a forgiven one sometimes won.
- **A condition of its own in each stage.** The kinds and the shops each had one, they differed, and the famous places had none.

### One wrong first letter is forgiven only when the list would be empty

Where. `TextSearcher::respelled` in `src/search/respelling.rs` and `autocomplete_answer` in `src/http/server.rs`.

Typo handling keeps the first character as written, so a slip on that character found nothing.
When autocomplete finds nothing at all, each long enough word that no record holds is respelt by replacing, dropping, adding or swapping its first letter, and the list is read again.
At most four respellings are tried, the one most records hold first, and each changes one word.
A word the Pack holds is never respelt, so a rare name is not turned into a common one.
The dictionary walk stays narrow because every letter after the first is fixed.
When no respelling answers, the full search answers with the stated town, marked as a fallback, as `/geocode` does.

Rejected.

- **Let every typo change the first letter.** Every search would walk the whole dictionary, and a short word would match unrelated names.
- **Respell the query of `/geocode`.** It returns one answer that a program may act on, and a street missing from the map would become a real street of another name.
  Its town, marked as a fallback, says more truly what is known.

## Ranking

### Answer choice reorders only on house number on the road

Where. `choose` and `agreement` in `src/search/choose.rs`.

Hits carrying the house number on the road go first and the rest keep their order.
The road, postcode and town alone reorder nothing.
The number and road count only inside the query's places, so the same number on another road, or on a road of the name in another town, is no better than any other answer.

Rejected.

- **Also promote hits that agree on road, postcode or town.** An address whose locality is its postal town, not the town the query names, would drop below the street.

### Caller focus ranks in widening bands within 50 km

Where. `FOCUS_BANDS_M`, `BIAS_BANDS`, `RankKey`, `TieBreak` and `nearer_first` in `src/search/rank_window.rs`.

Nearness is a band that widens with distance, because a town 30 km away is about as near as one 40 km away while 1 km and 10 km are not.
Bands within 50 km, the reach of a map view's bias, rank before text score, so "starbucks ballard" in Seattle is not the one on Ballard Road in Oklahoma, and "tacoma" from Seattle is the city, not Tacoma Screw down the road.
Beyond 50 km a better match wins, so "paris" from Seattle is France.
In the tie-break focus comes after every query word, so a caller's location never outranks a better match.
When the caller gives a focus and two answers carry the same evidence for the query, the nearer one comes first, ahead of fame ("Springfield" asked from Massachusetts answers the Springfield there, although the one in Illinois is better known).
Two answers carry the same evidence when they have the same layer, name, placement, matched parts, fallback mark, pass, dropped words and edits (`ties_on_place`) and the same route evidence, which is `sought` on `/places`, the answer key without its list positions on `/geocode`, and how the typed text names the place on `/autocomplete`.
Nearness is the focus band, capped at the 50 km band, so two namesakes that are both far keep their order.
Evidence always beats focus, so "Springfield, Illinois" asked from Massachusetts still answers Illinois, and with no focus the better known place stays first.
`nearer_first` in `src/search/rank_window.rs` applies this to the whole set of equal-evidence answers on every route, and each set keeps the seats it holds in the list, so the order never depends on which answer sits between two namesakes.
Fame comes before place size (Salzburg the city before the state, Paris in France before Paris in Benin).
A size prior only decides ties on the words and areas a query states.
A POI's prominence comes after nearness, else the window would hold the best known of a chain's thousand equal names and the ones near the caller would never make it.

Rejected.

- **Rank by exact distance or let focus outrank the match.** Exact distance splits places that are about as near, and a location bias that beats a better match answers the wrong place.

### Evidence is compared in order, never summed

Where. `Evidence` in `src/search/pool.rs`, and `TextSearcher::search_variants` and `TextSearcher::search_plan` in `src/search/text_search.rs`.

A hit rests on evidence compared in a fixed order.
First fewer typos, then a stricter pass, then a confirmed postcode, then the parser's score.
Fewer typos outweigh any pass, a stricter pass outweighs any score, and the score decides only between hits found alike.
A hit whose own postcode or street contradicts the query joins the pool but rests on no evidence, so it cannot end the search.
A number read as a postcode that nothing confirms may be the house number, so the next reading still runs.

Rejected.

- **Sum a retrieval score with the parser score into one number.** The parser score is an unnormalised Viterbi path score on no scale shared with retrieval, so any joining weight would be made up.
- **Let a stated house number in the wrong postcode win the strict pass alone.** The later passes that would have found the right street never ran.
  "8 High Street, Deloraine TAS 7304" would be answered by the 7018 High Street 163 km away just because it states the number, and "3010 Coast Road, Barrytown" is the house 3010, not any house in a postcode 3010 no Barrytown record states.

Evidence.

A test records that a stated number in the wrong postcode used to win the strict pass and return alone.

### Name-only answers use ordered keys, partial names never place

Where. `order_by_names`, `Keys`, `finer_namesake_within`, `postcode_places`, `records_named` and `PlacedBy` in `src/search/names.rs`, and `Renown` in `src/search/rank_window.rs`.

A query with no house number is split into parts at commas (except where the comma is part of a recorded locality name).
Each part names a record (whole, or whole bar a type word, then misspelt, then in part) or places it (by an area that holds it, or a longer area name).
A part is where when a record it names holds a record another part names, and the first part left is sought.
A stated postcode is where too when another part names a street whose own numbers place it in the postcode.
A record that no other part places, and that a stated postcode or a stated country puts elsewhere, is not named at all, so a part naming only such records is never sought.
A name written only in part says nothing of where.
Answers are ordered by keys compared in turn and never summed.
How the other parts place a record counts first, then whether a stated postcode contradicts it, then whether only another road type names it, then what the postcode says of it, then how the sought part names it.
A record the sought part does not name comes after every one it does.
Records that every key leaves equal stand by the same `Renown` that orders the records found by a whole name (the nearer band to the caller, the tier of fame, the record's own name before another name of it, the fame), then the larger kind of place, all read from the tied records themselves.
A record held only by a coarser area of a stated name comes after one held by a finer area of that name, when the finer area lies inside the coarser one and holds a record the query found.
A street's own numbered addresses that state the postcode, within 100 m of its line, place it in the postcode.
When none of them do and some state another postcode, the postcode contradicts the street.
A street with no numbers keeps whatever its point says.
The street answers at the densest of them only when its own point lies more than three reaches from them, so a street already inside its numbers keeps its point.
Streets of the part's name inside a stated postcode or locality are looked up there as well, with any road type, so a namesake elsewhere cannot crowd them out.
A record a stated postcode area finds joins only when the postcode gives evidence for it.
Looking a part up by name skips houses and interpolations, which a part never names, so a street's own numbers cannot fill the lookup and hide the street.
A part that cannot tell whether an area holds the record (a village past an extract border, a record whose country no boundary gives) neither places it nor leaves it out.

Rejected.

- **Sum the keys into one score.** Each key is compared in turn and none is summed with another, so a strong placing cannot outvote a weak naming.
- **Search the name again on its own to break a tie.** It read every record of that name in the Pack to order two of them, a fifth of the time of a street and town query.
  Most ties stayed ties, since neither record was among the first it found.
- **Let a partial name say where.** Washington would make Kirkland where for holding Lake Washington Boulevard.
- **Compare with the finest area of the name anywhere.** A neighbourhood named Lille elsewhere on the planet put every street in Lille behind the namesakes in the arrondissement of Lille, and the place node of Cambridge, which holds no street, put Station Road behind a street in Cambridge, Massachusetts.
- **Credit a postcode to every street of the name in the town.** A second street of that name elsewhere in the town took the credit of numbers it does not carry.
- **Let any street the postcode does not contradict make the postcode where.** A street named Tx Drive, with no evidence either way, made 76234 where in a Decatur, TX query and the town came first.
- **Leave out every record no other part places.** Hope Street, Exeter names the street though no area of Exeter holds it, so only a contradicting postcode or country leaves a record out.
- **Move a street to its numbers whenever its point is outside the postcode.** A postcode's own point is often far from its streets, and Kalfarveien in Bergen moved off its right point.
- **Let a street named as written always come before another road type.** Rue Victor Hugo in Lille carries numbers stating 59160 and 59260, so for rue Victor Hugo 59000 Lille it would beat Boulevard Victor Hugo, whose numbers state 59000.
- **Let numbers stating the postcode always win over the road type.** Rue de la Cadoule in Vendargues states 34740 and would beat Chemin de la Cadoule, which has no numbers to say anything.
- **Read the street, town and postcode again from the text, beside the parser.** It read the house number of 1600 Pennsylvania Avenue Washington as a postcode and lost the address to the street.

Evidence.

Exeter, RI asks for Exeter, which Rhode Island holds.
Cranston Street, Cranston asks for the street, which Cranston holds.
Cranston, Providence asks for the town Providence County holds, not Cranston Street in the city, while Cranston Street, Providence asks for the street in the city over the one in the county.
Town of Bristol names Bristol and Mooresfield names Mooresfield Road.
Providence places East Providence by a longer name.
rue Victor Hugo 33000 Bordeaux asks for Cours Victor Hugo, whose numbers state 33000.
Yonge Street Toronto M5B 2H1 answers at the numbers of Yonge Street that state M5B 2H1, not at the street's point 8 km away.
Yonge Street M5B 2H1 asks for the street, where its numbers once filled the lookup and the answer fell to 189 Yonge Street.
La Piève VICO 20160 FR answers the postcode, not La Pieve in Italy.
Chemin de la Cadoule Vendargues 34740 answers Chemin de la Cadoule, not Rue de la Cadoule.

### Place name lookup collects by fame, not text score

Where. `TextSearcher::places_by_name_keeping` and `TextSearcher::by_name` in `src/search/place_search.rs`, and `FameKeys` in `src/search/rank_window.rs`.

The candidate window for a place name is collected nearest the caller first, then best known, whatever the text score.
Exact name, own or alternate, comes before a name that only holds the words.
Then nearer the caller, so fame never outranks the caller's own surroundings, then better known.
Of places about as well read, the one the query names by its own name wins, so "Lagos" is the city, not Laos.

Rejected.

- **Collect the window by BM25 text score.** BM25 scores a name field down for its length, and the best known places carry the most names (Roma's own and its "Rome", "Rom", "Rzym"), so by text score every small Rome would fill the window first.

### Postcode agreement weights are counted per country

Where. `PostcodeWeights` and `MATCH_AGREEMENT` in `src/search/mod.rs`, and `TextSearcher::postcode_weights` in `src/search/postcodes.rs`.

Agreeing on a postcode weighs ln(m / u).
Here u is the share of a country's addresses stating that postcode, counted per country from the Pack's own counts. m is one shared constant, 0.95, since no answer key exists to measure it per part, so the order rests on u alone.
The log is natural so the weight adds to BM25's idf on one scale.
A postcode most addresses state weighs next to nothing and never counts against a record.
A record in a country is weighed by that country's counts, never by postcodes no country holds.

Rejected.

- **One global postcode weight.** It cannot fit both a UK postcode, a street's side, and a US ZIP, thousands of addresses.
- **Counts over the whole Pack.** A code names a postcode only within one country (AU and NZ both have a "2110"), and a Pack covering more countries would make every postcode rarer.
- **Log base 2.** BM25's idf is itself a natural log of a rarity, so natural log keeps one scale.

### Rank window collects by text score and widens on ties

Where. `TextSearcher::ranked_hits`, `TIE_WINDOW` and `RankKey` in `src/search/rank_window.rs`.

Documents are collected by text score alone so the index can skip those that cannot make the window, and only the window is keyed.
A house number, range and postcode are scored in the query so what the key ranks first scores first.
When the window ends inside a run of equal scores, the run is collected whole up to TIE_WINDOW so the rest of the key can choose, such as "Richmond" the town among a hundred Richmond Roads.
A run past the tie window, or a near-first search, keys every match, paid by such runs alone.
A walk that spends the request's document budget stops and answers from the documents it read, and the tie run keys only as many documents as the budget has left.

Rejected.

- **Take the first window by score and cut.** Which tied documents made it is arbitrary, so "Paris" or the Main Street near the caller could be missed.

### Words standing in for an area score a share of idf, not their own area BM25

Where. `TextSearcher::stand_in_weights` in `src/search/queries.rs` and `AREA_STANDS_IN_BOOST` in `src/search/mod.rs`.

A word that may name an area, where the query names none, scores AREA_STANDS_IN_BOOST (half) of its idf in the field a street is searched in, or in where records are when that is lower.
Half of the idf ranks the stand-in below a word asked for where it belongs.
"7 Lynn Place" is then the street, not a place in the New Lynn suburb.

Rejected.

- **Use the word's own BM25 in the where-a-record-is field.** "road" is rare among area names and common among streets, so "47 Mill Road" would find a Millton Park Road in a locality named Mill Road before Mill Road itself.

## Building a Pack

### A label node's Wikidata item is not trusted to name the boundary

Where. `finish_place_merges` in `src/builder/osm/boundary.rs`.

A boundary keeps its own Wikidata item.
The item of a merged place point fills in only when the boundary has none.
The strongest link wins, so a label node beats a name or Wikidata match.
Matching happens for all points before any merge, so no result depends on arrival order.

Rejected.

- **Always take the label node's item.** A label node's item often names something else, such as the settlement inside a commune, the district a cadastral quarter shares its name with, or a historical region.

### A stopped build is never deleted unasked, and an incompatible checkpoint is left for resume

Where. `find` and `refusal` in `src/builder/resume.rs`.

A new build that finds a stopped build asked neither to resume nor to start over refuses and says what was left and how to do either.
Find does not clear a checkpoint just because it is incompatible.
It lets the checkpoint reach resume's version check, because clearing it as unfinished would discard the saved build on --resume.

Rejected.

- **Delete or overwrite the leftover build automatically.** It would delete hours of work or fill the disk twice.
- **Clear an incompatible checkpoint as unfinished.** It would discard the saved build when the user passed --resume.

### The admin areas asset stores atoms

Where. `src/builder/osm/areas.rs` and `src/builder/osm/areas/`.

An atom is a connected face of the overlay with a constant chain of covering areas.
Pinned osmium assembles the producer's outlines from the filtered snapshot.
The producer preserves the original 1e-7 degree coordinate grid, labels the areas and links each to its settlements, and overlays the repaired source polygons on the structured index grid.
Each outer shell contributes its covered surface after subtracting its own holes.
The area covers the union of those surfaces.
A shared edge or vertex contributes all its incident chains.
The producer compares the exported polygons with a census of the filtered snapshot.
It records omitted IDs, identifies missing member ways, and reports unmatched endpoints from the snapshot coordinates.
Completeness protects official country and subdivision outlines.
A grouping made of other relations takes the union of its descendants' assembled outlines, found recursively through member relations.
Its report entry records how many outlines were united and which members had none.
An administrative relation whose type is neither boundary nor multipolygon would otherwise be dropped by osmium.
The producer rewrites that type to boundary before one worldwide export and keeps the original tags for the census.
Standalone place tags for a country, state, province, region or locality put its outline in the named-place tier, so it cannot take an official or settlement slot.
Osmium's geometry diagnostics have no object IDs, so the report retains them separately from the source census.
It verifies all country representative points against the stored atoms.

The index locates 64 by 256 cell blocks.
Each block stores an area table and independent geometry frames of 8 by 32 cells.
A frame stores each border edge once, and its cells refer to those edges.
Adjacent collinear pieces merge when both sides keep the same atom.
Intersections and clipped endpoints retain exact fractional coordinates.
Border cells refine above 64 edges to bound the point lookup scan.
Frames use plain Zstandard at level 19, and every block has a SHA-256 checksum.
Each numbered asset part is below 1 GiB.
A Pack can replace the area table with record references and copy the compressed geometry.
The producer decodes the stored frames before comparing lookups with the repaired source polygons.

Rejected.

- **Join the producer's member ways in og.** The October 26 r2 asset omitted two countries, including Russia, 22 regions and two subregions when the stitcher could not close their rings.
- **Store and fetch one outline per area.** The per-area October 26 prototype repeated 254,041,484 of its 452,511,417 source segment occurrences.
  Its data used 2,028,430,443 bytes with eight delta lanes and 2,621,402,978 with plain Zstandard.
- **Filter atom bytes into eight delta lanes.** The clipped atom comparison used 6,180,782,464 data bytes with delta lanes and 2,290,489,467 with plain Zstandard.
- **Store a clipped edge in every cell.** The verified cell-clipped asset used 2,193,832,670 data bytes.
  Its 222,601,981 pieces included 20,752,026 fractional joins inside the fixed frames.
- **Round intersections to the input grid.** Moving an intersection changes coverage at nearby input coordinates.
- **Use Brotli 11.** It saved 16.8 percent of compressed bytes on a sample and took 2.5 times as long to decode.

Evidence.

The October 26 r4 asset uses 2,001,931,549 data bytes in two numbered parts and a 3,704,140-byte index.
It contains 1,277,714 areas and 201,141,969 stored edges.
The producer matched all 100,000,000 source-ring comparisons and all 396 country representative points.
The export normalized the type of 2,009 administrative relations, assembled outlines for 1,590 of them, and 1,585 of those entered the asset.
The October 26 r2 asset uses 1,997,161,034 data bytes in two parts and a 3,703,987-byte index.
It contains 1,277,899 areas and 998,622 frames with 201,138,044 stored edges.
Its compressed geometry occupies 1,771,371,256 bytes.
The independent oracle matched all 100,000,000 decoded lookups.
An empty-cache Illinois build fetched 11,959,807 bytes from the published r2 release, including the index.
Delaware selected 7,476,013 bytes and Monaco selected 6,724,455 bytes from checksummed local copies of r2, including the index.

### The area overlay computes in 128 bits and falls back to big fractions

Where. `src/builder/osm/areas/scalar.rs`, `Segment::orientation` in `src/builder/osm/areas/geometry.rs`, and `chains_beside` in `src/builder/osm/areas/overlay.rs`.

Every overlay coordinate is an exact fraction.
It is held as a reduced fraction of two 128-bit integers.
An operation that would overflow runs on unbounded fractions, and its result returns to 128 bits when it fits.
The side of a line a point lies on is the sign of a determinant, so both products are compared over their shared denominators without reducing anything.
Floating point only skips a comparison whose sign its error bound already settles.

The areas on the two sides of an edge come from one lookup at the middle of the edge.
A comparison that is not a tie gives the same answer on both sides.
A tie takes the sign of a step to the left or to the right.
This equals sampling at a small distance from the middle.
The denominators of the middle of an edge are below 2^130, so a comparison that is not a tie differs from zero by more than 2^-130.
The former sample stood 2^-256 of the edge's length away, which moves a comparison by less than 2^-180.

Rejected.

- **Unbounded fractions throughout.** A profile of the areas build put 73 percent of its CPU in finding greatest common divisors to reduce them.
- **Fractions reduced only when they grow past 62 bits.** They needed a third less CPU than the reduced fractions of `num-rational` on one row in twenty of the same region, and brought their own addition, multiplication, ordering and divisor code.
- **Floating point coordinates.** Rounding an intersection changes coverage at nearby input coordinates.

Evidence.

Both builds ran `open-geocode areas build` on the Germany bounding box 5.8,47.2,15.1,55.1 cut from the December 21 2026 planet snapshot of area outlines.
They used `--date 2026-12-21` and the same `--osmium-work` directory with the osmium output already in it, with `--verify-points`, `--continuity` and `RAYON_NUM_THREADS` absent, on 8 cores shared with other services.
The asset holds 63,099 areas and 10,970,518 stored edges.
All four output files were identical byte for byte.

| | Main at af53fce | 128 bits and one lookup |
| --- | --- | --- |
| Wall time | 817 s | 220 s |
| CPU time | 5,252 s | 770 s |
| Overlay stage, wall time | 722 s | 118 s |
| Peak memory | 2,249,172 kB | 1,945,472 kB |

Each build was timed once.
A planet build with this change alone was not run.
The three changes were not timed separately in the product.

### Every chain of areas is named and checked when an asset or a Pack is written

Where. `src/builder/osm/areas/nesting.rs`, `Report` in `src/builder/osm/areas.rs`, `check_chains` in `src/builder/osm/areas/runtime.rs` and `Reader::verify` in `src/pack/mod.rs`.

The atoms list every combination of areas that a point can lie in, so the names of every point can be checked without choosing points.
`name_chain` in `src/record/chain.rs` turns one combination into named tiers, and the check runs it over all of them.
A point on a border lies in the areas of every side, and the joined chain of each border point is checked too.
The report counts the chains, the chains where a finer tier is larger than a coarser one, the chains with a labelled area left without a tier, and the pairs where the coarser area lies wholly inside the finer one.
One area lies inside another when every chain that holds the first also holds the second.
That needs no polygon test and no tolerance.

A finer tier that is larger than a coarser one stops the asset build, the Pack build and `pack verify`.
The one exception is a town larger than the region, because Caracas holds the Distrito Capital, and the town then counts as the area around it.
A pair named inside out stops the asset build only.
A Pack holds the chains of its own cells, so an area that crosses the edge of the build can look nested there when it is not.
An unnamed area stops nothing, because a chain can hold more areas than there are tiers.

`pack verify` also names the areas of every record that lies at a point again and fails when one stored tier differs or is missing.
A tier may hold a record outside the list only when that record has no outline, as a town point has none.

Not guaranteed.

- The record of an area lists only the areas larger than itself, and its tiers cannot be derived from that list alone.
  `pack verify` checks that each of its tiers is one of the listed areas.

Rejected.

- **Check a sample of points.** A random point is almost never in the small overlaps where names go wrong.
- **Test containment with polygons.** Shared borders need a tolerance, and the atoms already hold the exact answer.
- **Refuse a regional Pack that names a pair inside out.** Two areas that cross are ordered by size, and a build that cuts them can hold only the part they share.
  `a_pack_cut_through_two_crossing_areas_is_valid` builds one.

### Admin levels get layers from tags and gap filling, per country

Where. `assign_tiers`, `wanted_layers`, `assigned_layers` and `tagged_level_layers` in `src/builder/osm/boundary/tiers.rs`, and `conventional_admin_layer` in `src/builder/osm/boundary.rs`.

Every retained admin boundary at one level in a country takes that level's assigned layer.
The country table supplies preferred layers where it has a verdict.
For other boundaries, at least 10 place tags at the same level and 80 percent agreement supply a preference for that level.
Without a table or tag preference, a level uses the convention for its number or fills an open layer.
When candidates at one level prefer different layers, the shallower preference wins.
A level whose preferred layer is held can move to the next deeper layer when it is free and no deeper level requests it.
Otherwise the level shares its preferred layer and both boundaries remain available.
When a broader country-region level takes Region from the official state level, the state level keeps Region and the broader level uses Subregion.
An ISO 3166-2 code can then move single areas, as the next entry says.
The layer chooses the town of the entry on the town below.
`name_chain` lays the other tiers from a label, which is the layer of the level with the regions and groupings of the next entry.
The two differ for one reason: a grouping holds no tier in an answer, and it can still be the town.
For the layer, a coded subdivision becomes the region only when its level number is lower than the town level.
An area around it leaves its layer only when its own level number is lower still.
So Monaco, Caracas and Град Скопје, which each hold coded subdivisions, stay the towns of their houses.
Two areas that share a layer therefore no longer hide one another.
Gap filling gives a locality layer to countries outside the table as well.
Gaps are counted per country because a level means different things on either side of a border.
They are not counted per chain, because one sparsely mapped region would then classify differently from its neighbours, which is how a relative-depth scheme goes wrong.
Counting the whole level keeps neighbouring boundaries of one level in one layer.

Rejected.

- **Count gaps per individual boundary chain (relative depth).** One sparsely mapped region classifies differently to its neighbours.
- **Maintain a per-country table only.** Countries nobody has looked at would get no locality layer.

Evidence.

Japan puts cities, towns, villages and Tokyo's special wards at level 7, tagging many place=city, town or village, and the wards of designated cities at level 8 with place=suburb, so 7 is locality and 8 lies below.
An Australian extract has every suburb at level 9 and nothing at 8, so 9 becomes the locality layer that address queries match on, and without that an Australian Pack answers no structured query.
A German extract fills 8, 9 and 10, so 8 keeps locality and 9 settles below it.
The ACT has a district at 7 and suburbs at 9, and two spare levels in one country must take two layers.
In Moldova, levels 3, 4 and 6 request region.
Level 4 moves to subregion, then level 6 shares region with level 3 because subregion is held, while level 7 keeps district.
In the Netherlands, level 3 shares country with level 2 because level 4 requests region, so the provinces keep region.

### The region is the outermost ISO 3166-2 subdivision, and nothing around it holds a tier

Where. `first_order_subdivisions` and `areas_around` in `src/builder/osm/boundary/tiers.rs`.

An admin area whose `ISO3166-2` code is its country's own, and which lies in no larger area with such a code, is a first-order subdivision.
It is a region whatever its admin level, also when it is a town as well.
An area without a code is a region when the layer of its level is the region.
An area around a region is a grouping, such as France métropolitaine, the federal districts of Russia or the zones of Tanzania.
A grouping keeps its record in the place layer and its line in the enclosing areas with its raw admin_level, and holds no tier.
An area at level 2 without a country code that lies in a coded country holds no tier either, so a disputed territory does not replace the country.
The rule holds no country name and no relation id.

What is not promised.

- An official subdivision without its code in OpenStreetMap is not guessed.
  If it contains coded areas it reads as a grouping.
- The region is the ISO subdivision, not always the area people name first.
  Belgium answers Flanders and not a province, and the Philippines answer the region and not the province, which lies inside it.
- Where the first-order subdivisions are municipalities, as in Slovenia, Liechtenstein and Malta, the region is the municipality.

Rejected.

- **Leave out coded areas at or below the town level.** Region and town then depended on each other, and one country's municipalities were regions or not by the level its towns took.
- **Move the level above the official state down to subregion.** One level holds France métropolitaine and French Polynesia, so Papeete lost its region.
- **Exclude relation 1403916 by its id.** It repairs France alone.
- **Give a grouping a tier.** A tier would then contain the one above it.

Evidence.

Seeded tests in `src/builder/osm/boundary/region_tests.rs` draw hierarchies of any depth and numbering.
They check that an outermost coded area is its own region, that the region contains every finer tier and lies in the country, and that a grouping added at any level moves no region.

### An area holds two tiers only when it is a region and also the town

Where. `TierSet` in `src/record/context.rs` and `name_chain` in `src/record/chain.rs`.

Each area in a chain stores a set of tiers, one bit per layer, and sorts at its outermost tier.
Berlin is a German state and a city, so its houses name it as the region and as the locality.
The town of a point can be the region area itself, and no other pair of tiers can share an area.
A country is never its own town.
A city state is named as the locality by its town point when it has one.

Rejected.

- **One tier per area.** A query for a city named Berlin and a query for the states of Germany cannot both be answered.
- **Give a second tier to any area whose place tag disagrees with its level.** The town choice already reads the tag, and a second rule for the same fact could disagree with it.
  It once put every suburb of Canberra in both the neighbourhood and the sublocality of its address.
- **Forbid a region to be the town.** Berlin, Wien and Hamburg would have no town.

### One function names the tiers of a chain, from the largest area to the smallest

Where. `name_chain` in `src/record/chain.rs`, called by the asset build, `BoundaryIndex::named` in `src/builder/osm/boundary.rs` and `src/builder/osm/areas/runtime.rs`.

The areas around a point are sorted by size, larger first, then by admin level, then by row.
The smallest area labelled country is the country, and areas around it hold no tier.
The largest area labelled region inside it is the region, and areas between the two hold no tier.
The town is given to the function, as an area or as a point, and the entry on the town below says how it is chosen.
The remaining areas are walked from the outside in.
Each takes the tier of its label if that tier is still free and deeper than the last one given, else the next deeper tier.
Tiers around the town end at subdistrict and tiers inside it start at sublocality.
A town point has no place in the order of sizes, so an area counts as inside it when twice its admin level reaches the point's rank, which is 16 for a city, 18 for a town and 19 for a village.
So the City of Westminster is the sublocality of the point London, and Greater London around it is not.
When no deeper tier is left the area holds none.
Inside the town, areas of one size are one place mapped twice, and only the deepest of them holds a tier.
So Brooklyn is the sublocality of New York and Kings County, drawn on the same line, is listed without a tier.
So a finer tier is never a larger area, and no two areas want one tier, whatever the labels say.
An island or another named area without an admin level fills the place slot, and the smallest wins.

What is not promised.

- **A region can lie inside its town.** Where the coded subdivisions are the boroughs of one city and the city around them is the town, the borough stays the region.
- **A finer tier need not lie inside the coarser one.** Mapped borders cross, and two crossing areas are ordered by size alone.
  What holds is that a finer tier never contains a coarser one.
- **The same area can hold different tiers at two points.** 40,111 of the 1,038,847 areas that hold a tier do, mostly where a town takes a tier at one point only.
- A chain longer than the free tiers leaves areas unnamed.
  17,735 of the 1,339,938 chains hold such an area.
- Two areas on one ground that were drawn with different lines count as two.
- On a shared border the areas of both sides are one chain, so the neighbour's area can hold the next tier.

Rejected.

- **Pick the best area of each tier on its own.** It hid one area where two shared a tier and named the municipality of Palamas inside its own unit.
- **Name both areas of one ground inside the town.** Kings County would take the sublocality and push Brooklyn and Park Slope one tier down.
  5,560 pairs in the asset are such copies, and outside the town a department and its commune can share a ground without lacking tiers.
- **Leave out every area inside the town whose label lies around it.** Indonesian cities would lose the districts between the city and its villages at 12,346 chains.
- **Leave out overflowing areas from the outside.** The town would then lose its place to a crowded level.
- **Test containment between the named areas.** Borders that miss each other by a metre would remove tiers.
- **Let the address's own words choose between areas.** Two houses on one point would then name different areas, and reverse has no words to read.

Evidence.

The counts here were measured with the labels this branch first had and were not measured again after the level table came back.
Over the 1,339,938 chains of `admin-areas-2026-12-21` the old choice named 39,376 pairs of areas inside out and hid an area at 135,854 chains.
The new one has none of either.
The tests draw chains with any labels, equal sizes and more areas than tiers.

### Pack builds get enclosing areas from atoms

Where. `src/builder/osm/areas/reader.rs` and `BoundaryIndex::covered` in `src/builder/osm/boundary.rs`.

An extract can omit member ways outside its outline.
A Pack build selects blocks using the input footprint and verifies each downloaded block before caching it.
It reads the assigned layers from area rows and matches label nodes from the input.
Each record's point looks up its enclosing areas on the overlay.
`name_chain` names the returned areas, and both the areas and the names are stored for the record.
Settlements represented by an area keep their points in the neighbouring-settlement and name tests used to measure a town dot's reach.
A vote whose closest settlement of the stated name already has an area does not extend a different town's dot.
A checkpoint names the selected blocks by checksum and restores them from the verified cache.
An atom block exists only while building a Pack.

The OpenAddresses source check uses membership when the point lies in a loaded block.
For points outside those blocks, the input extent and the area bounds can still reject a row.
A source sample weighs known membership against known non-membership.

An area supplies a shared timezone when its bounds lie wholly in one zone.
Other records in the area use their own point for timezone lookup.
The bounds proof avoids giving the whole area a timezone when its unselected blocks may reach another zone.
The area timezone is also used by records under that area, so a zone at the representative point alone cannot establish a shared zone.
The October 26 measurement build with the 2026f timezone input omitted the zone for 15 of 2,927 area IDs shared with the Illinois main Pack, where their bounds cross a zone boundary.
Of 121 area IDs shared with the Delaware main Pack, all kept their timezone.
No common area in either Pack switched from one timezone name to another.

Rejected.

- **Close the extract's cut outlines.** The result would invent borders and discard areas on the far side of the cut.
- **Fetch missing ways for each build as in #268.** Default builds would still depend on an external repair service for context.
- **Publish an asset per region.** Each update would duplicate data, and custom inputs would have no matching asset.

Evidence.

The r2 build returned Cook County, Illinois and United States for 233 S Wacker Drive in both directions.
The warm Illinois build opened zero network connections and downloaded zero bytes.
Both builds verified all Pack sections and accepted 4,752,345 rows from 79 Illinois sources.

### Boundary shapes live in a mapped scratch file in bands, not on the heap

Where. `encode_shape`, `covers` and `Shapes` in `src/builder/osm/containment.rs`.

Each built area is written to one scratch file as a block.
The block holds its rings as OSM 1e-7 fixed-point coordinates and its edges filed into horizontal bands of equal height (about 16 edges per band, and a shape whose long edges would need more than 4 entries per edge halves its bands until they fit).
A point test reads only the band its latitude falls in and casts a ray east across that band's edges.
The file is memory mapped, so shapes take page cache the system can reclaim, not heap.

Rejected.

- **Keep built boundary shapes on the heap.** The boundaries of a planet hold several times the memory a build is given.
- **Test a point against every edge of the shape.** An island drawn from a coastline of a million vertices would cost a million edge tests.
  With bands it costs a few dozen.

Evidence.

Planet boundaries are several times the build memory budget.
A coastline of a million vertices costs a few dozen edge tests.

### Build plan costs are per item, from measured Germany and planet numbers

Where. `plan_build`, `BuildPlan::refine`, `ADDRESS_SPILL_BYTES`, `BASE_UNTRACKED_BYTES`, `PACK_BYTES_PER_RECORD` and `derived_budget` in `src/builder/plan.rs`.

A build is planned twice, before any work from the machine and input sizes, then again after each scan when items are counted.
Every cost is per item, not per PBF byte, because a PBF byte of Germany holds four times the node references of a byte of Canada so no byte ratio fits both.
Only the pre-scan estimate reads counts from bytes, at the densest input measured (Germany, 4,861,056,214 B), so it errs towards needing more.
Per-item constants come from measurement.
An address in the sorter is 88 B because New Zealand's spill measured 146 B with a copy of the record beside the key, while the key alone is 87.7 B on a million rows shaped like OpenAddresses and 70.5 B on the test Packs.
Address book 33 B (32.8 measured), placed address 20 B (19.5), house sorter 50 B (49.6).
Pack bytes per record is 102 (Germany 2,666,692,193 B for 26,131,991 records).
Untracked heap is 512 MiB plus 64 MiB a worker because Germany held 1.6 GB beyond its tracked peak with 24 workers, which take 1.5 GB of it, and the base covers the rest with room to spare.
Before a scan a budget too small for the node set only warns, because the count may be lower, while too little memory or disk stops the build.

Rejected.

- **One cost ratio per PBF input byte.** Item density differs by a factor of four between Germany and Canada, so no ratio fits both.
- **Keep a copy of the record beside the address key in the sorter.** New Zealand's spill measured 146 B per address that way against 87.7 B with the key alone.

Evidence.

Germany 4,861,056,214 B PBF, 26,131,991 records, Pack 2,666,692,193 B.
Planet 95.4 GB PBF, 203.6 million boundary vertices, 409 MB heap, 6.05 GB shape file.
Germany reads 3.2 billion node references against the planet's 1.75 billion, so the estimate errs high and still fits.

### Checkpoints save cheap state whole and recompute what is cheaper to derive

Where. `State` in `src/builder/osm/checkpoint.rs`.

A checkpoint saves the cheap in-memory state whole and names the scratch files holding the rest.
It does not save what is cheaper to compute again.
The boundary index, context names and country codes are derived again from the saved boundary set and record ids in a fraction of the time the boundary stage took, and the node store's rank index from its bitmap in one pass.

Rejected.

- **Save the boundary index, context names, country codes and rank index in the checkpoint.** Each is rebuilt from saved data far faster than the stage that produced it, so saving them only adds checkpoint size.

### A result shows the town its address states, and the map checks the statement

Where. `src/builder/osm/boundary/town.rs`, `links.rs` beside it, `count_town_votes` and `spot` in `src/builder/osm/boundary.rs`, `TownBasis` in `src/record/chain.rs`.

The first rule that answers decides, and the town carries the rule's name in `source`.
Every rule compares with the first choice, which the next entry describes.

1. `address`. The town that the record's own address states is shown when it is a town point that reaches the record, or an area around the record that is the first choice, is linked to a settlement, or is no larger than the first choice.
   Without a first choice any stated area or reaching point is shown.
2. `nearby_addresses`. Five or more addresses in exactly the same set of areas state a town, and 95 percent of them state the same one.
   The first choice stays when more than 2 percent state it.
3. `map`. The first choice is an area without a settlement of its own, so the largest area around it that is linked to a city is shown.
   It is not when more than 2 percent of the addresses in the first choice state that one, or when three or more addresses lie in the city's area and fewer than half state the city.
4. `fallback`. The first choice.

A statement is refused in four cases.

- It only adds words to the first choice, as "Leigh North" does to Leigh.
- Its area has no link and the first choice is linked to a city.
- Three or more addresses lie in the smaller of the two areas and 80 percent state the first choice.
- Its area has no link, is smaller, and is a suburb, borough, quarter or neighbourhood in OpenStreetMap, while the first choice is a settlement.

An area is linked to a settlement when a place node is its `label` member, when a node inside it has the same Wikidata item, or when the area has that `place` tag itself.
A name alone and an `admin_centre` member are no link.
The third rule looks at the `city` and `town` nodes inside an area that has no link.
It leaves the area as the town when one of those nodes has a name that no linked area around it has.
A `village` node does not count there, because a district often holds a village of its name.
A stated name counts by what it means here: the area's own name, a name of its settlement in any language, or one of those with one or two characters after it, as in "København V".

A linked settlement whose name is part of its area's longer name can give the area its name.
The address decides when it states the area.
The short name is shown when the address states the settlement's name itself, and never when it states a longer name of the area.
So "Neustadt in Holstein" does not show Neustadt, and "Hasle LU" does not show Hasle, though LU looks like a postal suffix.
Without such a statement, half of three or more addresses in the area must use the short name.
So a point in Cidade de Maputo shows Maputo, with the `map` source when no other rule chose, and a house there that states Cidade de Maputo shows that.

An address counts as a vote only when OpenStreetMap holds it.
An imported file states the town of its own rows, and it does one thing more, as it did before these rules.
Each imported address that states the name of a town point widens how far that point reaches, so a mapped record near it can take the point as its town.
A record's own statement never counts among its neighbours.

The answer is the same wherever it is read.
Votes are counted once in the build, the answer of each atom is stored in `areas/atoms`, and each record stores its own.
Reverse gives a record its stored town when the point lies in the same set of areas, and gives another point the town of its atom.
A point in other areas than the record beside it takes from that record each tier that its own areas leave empty, when both lie in one country.
Those areas need not cover the point, so `hierarchy` lists them with the source `point`.
`context.locality`, the label and every vendor's answer read this one town.
`address.locality` keeps the word the address states, and so does a printed address line.

What is not promised.

- **A result can still show another town than its address.** Of 32,599 sampled houses that state a town, a replay of these rules shows exactly that name for 79.7 percent, against 66.6 percent before.
- **Some answers are wrong or get worse.** `known_wrong.tsv` beside the tests lists every wrong answer among the places in `places.json`, with the town shown before.
  The test fails when one of those places gets a new wrong answer, and it says nothing about other places.
  İzmit stays Kocaeli because its statement is refused, and a point in Çeşme shows İzmir.
  A point in الاضارع, Panasqueira or Kalamu shows the city around it once the house's own vote is left out.
- **The full stated name stays even when the short one is better known.** An address that states "City of Edinburgh" shows City of Edinburgh, and one that states "Bogotá, Ciudad" shows that.
  A point there can show the short name when its neighbours use it.
- An address and a point beside it can show two towns, which happened for about 12 percent of the houses.
  A set of areas that holds two towns gives every point in it one answer.
  So a point in Bilthoven shows De Bilt and one in Ter Aar shows Nieuwkoop.
- A point in Aarhus shows Aarhus Kommune, because its only settlement member is an `admin_centre`.
  A house there that states Aarhus shows it.
- Auckland stays Waitematā and Macau stays 珠海市.
- An isolated town with fewer than three addresses that states a larger linked region shows the region.
- An import inside OpenStreetMap that states the municipality everywhere misleads the second rule.
- The exact stated name is shown least often in Cambodia, Kuwait, Somalia, Qatar, Bangladesh and Myanmar, for fewer than 10 percent of the houses.
  Some of those show the same town in another language.
- The rules were measured on samples and not on a build of the planet.

Rejected.

- **Learn from the houses of a country which admin level names its towns.** Against the choice before it, the learned level showed 1,212 sampled houses a wrong town where the right one had stood, and repaired 742.
- **Show the stated town without a check.** Postal towns, provinces and street offices would replace the town.
- **Trust a name match as a link.** A quarter often has the name of its town.
- **Look for neighbours in wider areas, or accept three of them.** It repaired more houses and broke more of them.
- **Never let a larger area replace a town.** It loses 18 right Czech and other register answers.
- **Replace the areas of a point with those of the nearest record.** The record can lie across a border, so it only fills tiers the point lacks, and only inside one country.
- **Count a longer stated name as the short one.** It took the stated name from 20 sampled houses, and it repaired none that a strict reading does not.
- **A second field for the stated town.** `address.locality` holds it already.

Evidence.

The replay ran the Rust rules over 32,599 houses from `planet-areas-2026-12-21` with the areas, links and votes that surround each.
A house counts as right only when the shown name is the stated one, apart from case, accents and punctuation.
With one first choice for both, the rules repaired 3,804 of them and took the stated town from none.
Against the answers of the older planet file, they repaired 4,285 and changed 17.
Those 17 state Ciutadella, whose area OpenStreetMap has since renamed Ciutadella de Menorca.
For 2,343 houses the sample lacked the settlement that the earlier answer came from, and it was filled in from that answer.
The replay is not in the repository, because its input is 64 MB cut from the planet file by one-off scripts.
`kept.json` holds 63 houses that lost their town in earlier versions of these rules or of the replay, with the cause of each, and its test fails when one loses it again.
`places.json` holds real places with the areas OpenStreetMap draws around them, and the test beside it checks the town shown with an address and without one.
Seeded tests draw places with any links, votes and statements, and check that a town is never lost, that nothing changes without a statement, votes or links, and that each refusal holds.
`a_bulk_address_file_only_widens_how_far_a_town_point_reaches` builds one map with and without an imported file, and every town that changes becomes a town point.
`a_city_around_a_coded_part_of_its_country_is_still_the_town` builds Monaco, Caracas and Град Скопје.

### The first choice of a town comes from the admin levels and the town points

Where. `Spot::first_choice` in `src/builder/osm/boundary/town.rs`.

An area at the locality layer is the first candidate, the shallower admin level before the deeper and then the smaller.
An area with a merged settlement point, or a town point whose reach holds the record, replaces it when the settlement is more important.
Among settlements of one kind the smaller area wins, or the point whose reach the record lies furthest inside, because a village drawn inside a city is part of the city.
The best area and the best point are found apart, and then the one the address names wins, else the more important one, else the area.
Ties break on the source object, so one input gives one order.

Rejected.

- **Rank towns by how well known they are.** A house by one village's point is in that village, whatever the next village is called in other languages.

Evidence.

`first_choices.tsv` holds the choice that the code before these rules made for all 1,350,046 chains of areas of the planet, as 1,851 shapes that differ in the areas that can matter.
Each shape is asked without a town point, with a point of each kind, and with each area named by the address, and the choice must be the same.
A merged municipality stays the town over the village it grew from.
A borough that is a city by its own tags yields to the better-known city point inside it.

### An area record names the areas around it by the rule of its houses

Where. `BoundaryIndex::area_context` in `src/builder/osm/boundary.rs`.

The context of an area is the chain at its own inner point, with the town that point has without an address, and it keeps the tiers of the areas larger than itself.
An area never names itself or an area drawn over the same ground.
When the town at that point is the area itself or a smaller one, the town is chosen again, by the same rule, from the larger areas alone.
So a borough or a former city inside a larger city names that city, also when the addresses inside the borough name the borough as their town.
A town that lies in no larger town names none, and its record keeps the tiers of a place that is a town.
`an_area_of_any_nesting_names_only_areas_around_it_by_the_rule_of_its_houses` and `an_area_that_is_its_own_town_names_the_town_of_the_ground_beside_it` check it over generated nestings.

What is not promised.

- The record keeps the layer of its admin level, and the area can hold another tier at a point where another area is the town.
- An area around the inner point need not hold the whole area, because mapped borders cross.
- **A town mapped as a point is not named.** A point has no outline that shows it holds the area.

Rejected.

- **Store the tier an area holds at its inner point as its layer.** The town is known only when all addresses are read, and the area records are written before that.
- **Drop the town when it is the area itself.** Brooklyn then named no town, because its addresses state Brooklyn.
- **Leave out an area whose bounds do not hold the record's bounds.** One vertex over the line removed the city from a borough.
- **Cut the context of a house to the tiers above the area's own tier.** The town had to be put back by hand, and Brooklyn, Scarborough and the districts of Wien each lost their city at some point.

Evidence.

Brooklyn, Innere Stadt and Scarborough name New York, Wien and Toronto.
The houses of Innere Stadt and Scarborough show the same town.
The houses of Brooklyn show Brooklyn, because at least 19 in 20 of the addresses around them state it, and New York is their subregion.
`a_borough_that_is_the_town_of_its_houses_names_the_city_around_it` builds such a borough.

### Country codes are interned in the layer ranking

Where. `Countries` and `Countries::intern` in `src/builder/osm/boundary.rs`.

Codes are stored once and every per-country map keys on a small index.

Rejected.

- **Key the maps on a String code.** It meant cloning a code per boundary per lookup, with hundreds of thousands of boundaries across a handful of countries.

### Admin area downloads follow occupied cells

Where. `Footprint` in `src/builder/osm/footprint.rs`, `address_cells` in `src/builder/osm.rs` and `load` in `src/builder/osm/areas.rs`.

An extract keeps whole ways that cross its cut line, and its bounding rectangle includes areas with no input data.
The footprint reuses the structured index grid with latitude rows 0.009 degrees high and longitude columns sized by latitude.
It keeps the occupied input cells that intersect the extract bounds declared by its PBF header.
Without declared bounds it keeps every occupied cell.
Admin area block downloads use this footprint and one cell of each atom block that holds an address row to import.
So every row is judged against the areas where it lies, even where the input holds no map data.
Area records written to the Pack still come from the footprint alone.
The scan reserves 32 bytes per distinct occupied cell and 128 bytes per nonempty input set before insertion.
The reservation follows the clipped cells until area loading completes.
Checkpoint writes charge the serialized footprint and reuse the existing sets during serialization.
Resume charges the restored sets before refining the build plan.

### OpenAddresses sources follow the areas a build names

Where. `select` and `area_of` in `src/builder/addresses/openaddresses.rs`, `Tree::coverage` in `src/regions.rs`, `cover` in `src/builder/osm/areas/cover.rs`, `import_addresses` in `src/builder/osm.rs`, `--covers` in `src/main.rs`, and `extract_key` and `oa_sets` in `catalog/catalog.py`.

The region catalog is the ground truth for which OpenAddresses sources a region holds, so a build takes its sources from the areas it names and never guesses them from its input data.
`og build --region` names the region it downloads.
`open-geocode pack build --openaddresses` and `--openaddresses-zip` need `--covers`, once for each area, given as a catalog region id or an ISO 3166 code, and refuse to start without it.
The catalog derives the areas of every region the same way, from the admin areas asset and the outline Geofabrik cuts the region's extract by, with no region written by hand.
`open-geocode areas cover` lists, for each outline, the countries and subdivisions whose interior point lies inside it and those whose cells touch it, and `catalog.py update geofabrik` runs it into `upstream/extract-areas.json` whenever it repins the outlines.
A region with ISO codes takes its codes and every area whose interior point its outline holds.
The `canada` extract holds Saint Pierre and Miquelon, so `canada` takes `FR-PM`, and the `france` extract holds Monaco, so `france` takes `MC`.
A region without codes, such as a group of countries or a part of a country, takes every area its outline touches.
A region leaves out the subdivisions of the countries it takes that its outline never touches, so `us` leaves out `US-PR` and the other territories, and `france` leaves out the overseas departments.
The planet takes every source.
Naming an area takes it back from another area's exclusions, so `--covers us --covers us/puerto-rico` takes Puerto Rico.
A source is taken when its code equals or lies below a taken code and not below a left-out one, or when it is the country-wide source of a taken subdivision.
A build of a catalog region keeps only the rows inside the region's outline, so a `us/california/norcal` build that takes the California sources leaves out their rows south of its cut.
A build named by ISO codes alone has no outline, so it leaves out the rows inside a left-out area instead.
A row is also kept only when the admin areas place it in its source's area, and an area clips rows only when the loaded areas hold it with every ring closed.
`catalog.py` counts each region's sources with the same rule, and `each_catalog_region_takes_the_sources_the_catalog_counts_for_it` holds the two together over every region.

Rejected.

- **Guess the covered areas from the cells the input occupies.** A country counted only when every one of its subdivisions had a node in the cell of its interior point, and that point often lies on a border or in water. A US and Canada build lost 256 data sets with 31.4 million rows from Connecticut, Hawaii, Kansas, Nebraska, Rhode Island, South Dakota, Tennessee, Alberta, Manitoba, the Northwest Territories, Prince Edward Island and Yukon, and with them the Canadian country-wide source. A Norway extract lost Finnmark and the Norwegian country-wide source the same way.
- **Take every area below a named country code.** The `us` extract holds no map data in Puerto Rico, yet a US and Canada build took 122,879 Puerto Rico rows from `us/pr/statewide`.
- **Count a subdivision as covered when the input holds most of its occupied cells.** It needs the planet's occupied cells for every area, which the admin areas asset does not carry, and a share of map cells alone cannot tell a sparse region from a cut line, since a whole Norway extract fills 13% of Svalbard's cells while a Maryland extract fills 15% of Delaware's.
- **Record each region's areas by hand.** Every hand list was a guess checked against a few extracts, and any extract nobody checked kept the wrong areas, such as `france` without Monaco.
- **Take an area when its cells touch a region's outline.** Geofabrik pads each outline beyond the border, so `us` would take Mexico and every neighbour along its border.

### Builds use one bounded reader for admin areas

Where. `AtomFiles::open` and `AtomIndex` in `src/builder/osm/areas/reader.rs`.

The builder verifies each cached block and validates its frames one at a time.
It retains the shared row table and compressed frames, then decodes the requested frame on a cache miss.
Town and street lookups run in frame order within each cache shard to reuse decoded geometry.
Each shard charges its retained geometry and decoder workspace to the build budget.
An unavailable interior point supplies no evidence that two overlapping areas are nested.
An OpenAddresses source is rejected as outside only when a strict majority of its sampled points are known to be outside.
Unknown coverage stays eligible for row-by-row checks.

Rejected.

- **Retain decoded geometry for every downloaded block.** A build may use only a few frames from a block, and planet builds cannot keep all decoded geometry resident.
- **Read the pinned JSON index a byte at a time from an unbuffered file.** Parsing the verified bytes in memory avoids those reads and authenticates the data used by range selection.

Evidence.

The initial reader verified the index, then reopened it as an unbuffered file for JSON parsing.
In the Monaco area-load sample, 48 of 68 user-CPU stacks passed through byte-at-a-time reads.
Parsing the verified buffer reduced warm area-read time from 5.745 to 2.274 s in Illinois, 2.508 to 0.472 s in Delaware, and 3.007 to 0.153 s in Monaco.

The r2 Illinois OSM-only build measured 30.527 s against 23.753 s on main across three alternating warm runs with eight workers on CPUs 16–23 and an 8,192 MiB memory budget.
The restored United States context enabled 20,371 typed training rows and parser time rose from 3.776 to 6.107 s.
Compact structured keys and in-chunk deduplication reduced the observed structured-index scratch traffic from approximately 168 MB to 9 MB.
Structured indexing took 3.177 s with r2 and 1.387 s on main.

### Dropped imported rows find their file by dataset id

Where. `find_repeated_houses` in `src/builder/osm.rs`.

Each dropped or disputed imported row is counted on its import file through a table from dataset id to import position, built once before the rows are read.
Rows are not matched to their file by dataset name.

Rejected.

- **Scan the import names for every dropped row.** Far too many string comparisons on a single thread.

Evidence.

A planet build drops 332 million rows from 3,141 files.
Scanning names per row costs 3.2e11 string comparisons on this one thread.

### The address book retains only requested rows in a lookup

Where. `BookFile::lookup`, `BookFile::map_items` and `BookLookup` in `src/builder/osm/book.rs` and `src/builder/osm.rs`.

A record batch decodes each address or lending chunk it touches once and keeps just the requested rows while preparing records.
Record writing reserves the full combined extent of the address and lending mappings only when at least half of the build budget remains for writers and merges.
When that reservation cannot be taken, each parallel reader seeks in its own handle to the original scratch file instead.
Up to one MiB per reusable read buffer comes from the fixed worker reserve so normal reads can proceed when the shared budget is full.
A larger buffer needs a reservation for the excess before it allocates and releases that charge when the lookup ends.
If parallel readers compete for that budget, the lookup retries one chunk at a time in book order after freeing their buffers.
House collection and address placement decode sequential book chunks on several workers and deliver rows in book order.
They hold 64 chunks per worker at a time so a consumer that spills never leaves a large stretch of decoded rows waiting in memory.

Rejected.

- **Keep every decoded row from every touched chunk.** A record batch asking for one row per chunk could hold 64 times as many addresses as it uses.
- **Report any decode failure before delivering a wave.** A failure in the consumer of an earlier row must still surface first.

### Address book workers split the merge at complete cells

Where. `write_address_book` in `src/builder/osm.rs` and `ExternalSorter::finish_ranges` in `src/extsort/mod.rs`.

Fresh address runs retain the first and last cell in each scratch block so workers can seek to sampled range boundaries without rewriting scratch.
Each worker folds whole slash-number cells and writes its range to a part of the Book, a file of its own with 64 entries to a chunk.
A position in the Book is the number of entries in the parts before plus the place in its own part, so rows have the positions one writer would give them.
The writer reuses checked scratch payloads for rows whose fields the slash pass leaves alone, while encoding their Book sort keys against the previous row.
Workers share the sort budget and reserve input buffers, output buffers and space for complete slash cells together before any worker starts.
Old checkpoint runs have no in-memory block marks, so their ordered reader still handles them with the existing checked codec and scratch format.

Rejected.

- **Cut at a fixed row count.** A slash number can lose neighboring house numbers that vote on its interpretation.
- **One writer takes the batches of every range in order.** Each later range waits for the writer to finish the ranges before it, so the step ran on 1.3 of 8 cores for a North America build.
- **Join the parts into one file.** A chunk of 64 would straddle a range boundary, and writing every row twice adds scratch traffic.
- **Let workers reserve memory just before they need it.** A later worker can hold the space the first worker needs.

Evidence.

The 28-worker USA run spent 2m57.6s writing the address book with one saturated reader decoding rows and parsing fields.

### Scratch compression starts from measured throughput

Where. `Scratch::choose_initial_level` in `src/extsort/scratch.rs`.

Large Linux builds sample the scratch filesystem before opening any sorter run.
The timed write includes syncing the sample, and the read frees the sample's cached pages first.
Start at level 3 when either measured rate is below 32 MiB/s per worker, capped at 16 workers.
The existing scratch pressure rule still increases compression when necessary.
A failed measurement leaves the starting level unchanged.

On saved spill frames for addresses and places, level 3 stored about 2 and 5 percentage points less of the raw bytes than level 1.
The measured compression rate was 572 and 375 MiB/s per worker at level 1 and 382 and 249 MiB/s at level 3.
These rates put the estimated break-even point for a write and read above 32 MiB/s per worker on both samples.

### External sorter spill rules

Where. `ExternalSorter`, `MIN_RUN_FRACTION` and `Spiller` in `src/extsort/mod.rs`.

When the shared pool is full a sorter spills only once its buffer holds at least a sixteenth of its share, because smaller runs cost more than they free.
The test counts items actually held, not capacity reserved ahead.
A pool worker never hands a spill to the spill thread.
It writes the run on its own thread, since a worker waiting on the spill thread could leave that thread no worker to sort on.
The spill queue holds none, so the producer waits while one buffer is written and at most two buffers, both reserved, exist at once.

Rejected.

- **Count reserved capacity when deciding whether a buffer is worth a run.** One growth step of large items would cut a run after its first item.
- **Always hand the spill to the spill thread.** A pool worker waiting on that thread could leave it no worker to sort on.
- **A queue of waiting buffers.** It would allow more than two buffers in memory at once.

Evidence.

MIN_RUN_FRACTION is 16.
The spill thread uses a channel of size 0, and the in-place write is taken when rayon::current_thread_index() is set.

### Floor on the fair share of a spillable buffer

Where. `MIN_FAIR_SHARE_BYTES` and `Budget::fair_share` in `src/memory.rs`.

While buffers that cannot spill hold the pool (such as the node store while ways are assembled), each spillable buffer still gets at least 16 MiB.
The floor is capped at half a fair share of the whole pool, so all floors together go at most half the limit over it.

Rejected.

- **Let the fair share fall to nothing when the pool is full.** A share of nothing makes a sorter write a run per item.

Evidence.

1.2 million street runs for the Netherlands at a 1 GiB budget.

### Address files are read in blocks of whole rows

Where. `Blocks` in `src/builder/addresses/rows.rs`; `read_rows` and `fold_points` in `src/builder/addresses/mod.rs`.

One thread unpacks a file into blocks of 1 MiB of whole lines and counts their rows, so every row keeps its number.
Workers parse the blocks and prepare the rows, and one thread stores them in the order of the file.
A field borrows its text from the block unless it is escaped.
The build reads the files twice, because choosing the admin areas needs the map cells that hold addresses, and the import needs the admin areas.
The first pass reads only the point of each row the import can accept, and reads several files at once because it needs no order between them.

Rejected.

- **Read whole records in both passes.** The first pass kept one point in each map block and dropped the rest.
- **Copy each line out of the file.** The thread that unpacks the file is the slowest part of a big file, and it allocated once a row.

### Imported address rows repeat, dispute or stand alone by distance

Where. `find_repeated_houses`, `KeptHouses` and `REPEATED_HOUSE_RADIUS_M` in `src/builder/osm.rs`; `DISPUTED_HOUSE_RADIUS_M` in `src/feature_properties.rs`.

One record answers for one house.
An imported row within 100 m of a kept address of its house agrees with it and is dropped.
A row beyond that but within 1 km of a kept address it does not contradict is dropped too.
If the kept address came from another source, the two sources disagree, so the kept address keeps its point (OSM's when OSM has the house) and is marked disputed.
If it came from the row's own source nothing disagrees, because one source places one house at several points, and the row only repeats the house.
A row farther still, or stating another postcode, locality or area than every kept address near it, is a house of its own.
The 1 km limit stays below half the 2 km street-group cell, so it never joins what the cell grid keeps apart as two runs of one street, and far below the spacing of the places a street name repeats in.
Where two houses of one street name and number lie closer, the postcode or the locality tells them apart.
Kept houses of one key are indexed by cubic cells on the unit sphere, so the same lookup works at the date line and the poles.
The chord between two points is no longer than the arc between them, and each component of the chord is no longer than the chord itself.
The grid checks every cell intersecting the query's coordinate ranges out to the radius divided by the Earth's radius, with a small margin for rounding.
The distance test still measures the arc, and candidates are tested in insertion order so the first kept house wins a distance tie.
House keys are partitioned across workers before sorting, so one worker still judges all rows for one key in the same order.
The rows of 65,536 addresses are grouped by partition and each partition takes its group on its own core.
Partitioned House runs start at zstd level 3 because smaller runs with the same rows can occupy more disk at level 1.
They still use a higher level when the scratch ledger has raised it.
Collection is capped per part, and completed parts release their collection registrations before asking for merge buffers from the shared budget.
A part that can reserve all its run buffers merges directly, and several such parts may run together.
When no waiting part fits, one part takes the available merge budget and one worker's remaining reserve on its own.
A part that fits that allowance merges directly without rewriting its runs.
Each merge on that path checks its read buffers against the remaining budget and one worker's reserve, with bytes already held charged first.
One sorter restores address book order to the verdicts from all workers.

At 2,000 MiB and 12 workers on Illinois, Wisconsin and Tokyo, both builds wrote 367,424,610 raw House bytes for 7,183,956 items at zstd level 1.
The partitioned build wrote 28 runs and peaked at 250,002,040 compressed bytes.
The baseline wrote three runs and peaked at 247,342,053 compressed bytes, with one merge pass in both builds.

Rejected.

- **Treat every row beyond the small repeat radius as a new house.** A large rural parcel's centroid lies a few hundred metres from its house, so the same house would appear twice.
- **A radius larger than 1 km.** It would merge two villages' Hauptstrasse, or a rural road crossing a county line where the numbers start over, and join street runs the cell grid keeps apart.
- **Call a same-source second point a dispute.** Japan's land ministry places a block or lot cut by a road or a river at several points and flags one representative in a column OpenAddresses drops.
  Nothing disagrees, the row only repeats the house.
- **Compare with every house already kept for a key.** The number of comparisons grows quadratically when the same street and number repeat across widely separated places.
  The grid visits only the cells near each point.
- **Give each merge the collection share.** In an earlier planet build the extra merge passes held old and new scratch at once and filled the scratch budget.
- **Start all merges at once with the full allowance each.** Their buffers may exceed the shared budget once all parts are open.

Evidence.

A row geocoded to the wrong end of a street or to another town lies beyond the radius and is kept as the house it says it is.
Examples are two villages' Hauptstrasse and Japan's lots cut by a road or river.
In a planet build before the grid, one Houses worker accounted for 99.3% of samples in the profile window and spent 73.1% of its samples in trigonometric functions.
The worker held approximately one full core for 13m40s of the 15m42s stage.
The wide-area Pack test checks the exact kept and disputed rows from 515 imports sharing a key across more than 500 km, including a distance tie.

### Join street ways within the locality, not per way

Where. `join_streets` and `resolve_places` in `src/builder/osm.rs`.

The ways of one street name are joined into one street record per area.
OSM draws a road as a way per stretch between junctions, so without joining one road would be as many answers as it has stretches, told apart only by ids.
Ways join within the locality they lie in when that is a settlement, else its district, so a street in a city's ward or local board is named by the city and joins across the wards.
One name is many streets across a country, and a road crossing a town line is a street in each town.

Rejected.

- **One record per OSM way.** A road drawn as many ways would be many answers.
- **Join all ways of a name across the country.** One name is many streets across a country.
- **Join only within a ward.** A street in a city's ward must be named by the city and join across the wards.

### Prepare joined street geometry in the name groups

Where. `join_streets` in `src/builder/osm.rs`.

Each name group prepares the joined street records on workers, including the geometry round trip used for records that stay in memory.
The build assigns sequence numbers and pushes records into the sorter in the original group order so ties keep their order.

Evidence.

The USA build at `84bc155d` used 28 workers and a derived memory budget of 29,960 MiB.
The main thread had 394 samples in geometry encoding in the first 50 seconds of `join streets`.
Street containment and joining already ran across workers, as did zstd compression.
The named-record encoder first appeared at 49.7 seconds near the end of street work, and the POI resolver appeared at 53.0 seconds.
The captured street work called for moving geometry preparation into the existing groups.

### Compare structured keys by prefix and finish independent files together

Where. `Entry` and `merge` in `src/search/structured.rs`.

The sort compares a cached big-endian prefix before looking at the rest of the key.
When the prefix ties, the remaining bytes and any short key length preserve byte order, then the packed values break ties.
The complete key remains the input to the FST and the scratch encoding.
The by-cell file can finish beside the street and gazetteer files after the merge assigns all name ordinals and releases the shared list table.
The Pack appends the finished files in section order.

Evidence.

The 28-worker USA build at `84bc155d` spent 7,112 of 26,858 samples in `memcmp` during the first structured-index window.
The capture sampled both the chunk sort and the external merge.
The structured key sorter wrote 379,869,711 entries across the stage.

### Structured keys are sorted once a chunk, with all their values

Where. `KeyedValues` and `Entry` in `src/search/structured.rs`.

Documents are in Hilbert order, so the 4,096 documents of a chunk share most of their towns, regions and streets.
Each chunk gathers the documents or cells of a key in one list and sends the sorter one entry for the key with that list packed.
The merge joins the lists of a key and sorts them, so the index is byte for byte the one that sorting every pair gives.

Rejected.

- **Sort a key and one value for each pair.** The North America build sorted 442 million such entries, each with its own copy of the key, through 10.4 GB of scratch.

### Judge each imported row against its source's area

Where. `import_addresses` in `src/builder/osm.rs` and `BoundarySet::areas` in `src/builder/osm/boundary.rs`.

Each row of a file with a declared area is kept when the admin area atoms at its point hold that area, and left out, reported as outside_area, otherwise.
A subdivision is held by an atom row with its ISO 3166-2 code.
A country is held by an atom row whose country is that code, its own outline or one of its subdivisions, so a country the asset has no outline for is judged by its subdivisions.
A point in a block the asset does not have lies in no area, so a row at sea is outside.
An area judges rows only when the loaded atoms hold it and every one of its outlines closed.
A row on the open part of an outline lies in no atom, so an area with an open ring keeps every row inside the extract bounds, as does an area the atoms do not hold.
No sample of rows decides for the whole file, so a source whose early rows lie outside still gives every row that lies inside.
Rows outside every extract's stated bounds are left out, and an extract that states none keeps every row.

Rejected.

- **Test a row against the bounding rectangle of its area, then the atoms only where the input has data.** A row in the notch of an L-shaped state lies inside the rectangle but outside the state, and where the input has no data no atom was loaded to tell.
- **Keep a row the atoms cannot place.** A row at sea or in a block the input never loaded would pass as inside every area.
- **Judge rows against an area whose ring did not close.** Rows on the open part would be dropped as outside the area although the source is sound.
- **Hold a country only by its own outline.** A country the asset holds only through its subdivisions would lose every row, and Moscow lies in `RU-MOW` with no country.
- **Drop a whole source when more than half of its first 1,000 rows lie outside its area.** A country-wide source sorted by region fills its first rows with one region, so a build of any other region in that country lost every row it should have kept. The Canadian country-wide source opens with 52,283 New Brunswick rows, so an Ontario build dropped all 6,245,417 of its Ontario rows. A row with swapped longitude and latitude that happens to land inside the area is kept, which costs one wrong row where the old check cost a whole province.

Evidence.

On the live planet Pack, a point in central Moscow has `RU-MOW` as its region and no country.

### Names from merged place points go on the boundary's own record only

Where. `BoundaryBuilder::merge_place_point` and `BoundarySet::place_records` in `src/builder/osm/boundary.rs`.

Names gained from place points merged into a boundary are added to that boundary's own record as alternate names.

Rejected.

- **Add them as area names of every record inside the boundary.** It would bloat the text index.

### Narrowest box around parts leaves out the widest empty stretch of longitude

Where. `narrowest_box` in `src/util/geo.rs`; `narrowest_extent` in `src/builder/osm/containment.rs`.

The box around several rings or lines is the narrowest one.
The widest stretch of longitude that no part reaches is left out, so parts on both sides of the antimeridian make a box that crosses it.
Each ring's own box never crosses the antimeridian.
OSM draws an area over the antimeridian as one ring each side meeting at 180 and -180, and those two rings are one area.
With two gaps of one width the box stays in one piece.

Rejected.

- **Plain west-most to east-most box over all parts.** Islands either side of the antimeridian that do not touch it would get a box spanning almost the whole world, though they are far apart the long way and near the short way.

Evidence.

Tests cover a ring ending at 180 with one starting at -180 (one area), islands either side of the antimeridian, and two equal gaps.

### Nine admin tiers reserve deeper preferences

Where. `assigned_layers` in `src/builder/osm/boundary/tiers.rs` and `PlaceLayer::ADMIN` in `src/record.rs`.

Admin boundaries rank into nine layers, with a sub-tier under each conventional tier.
The assignment cursor leaves room for deeper levels as it places levels with free preferences.
A level whose preferred slot is held can move one tier deeper if that slot is free and no later level requests it.
Otherwise it shares its preferred tier, and the shallower level supplies the shown context.
A country with more levels than slots can also share the last tier.

Rejected.

- **Five tiers, with levels competing for them.** The levels that lost the race were dropped from every address of the country.
- **Let outer levels take the tier they prefer without reserving room.** An outer preference strands deeper levels at the innermost tier.

Evidence.

With five tiers, four of Germany's nine levels (three state_district, two city_district) were dropped from every German address.
Taiwan calls its level 4 a city, which alone would spend six tiers before its five deeper levels are placed.
Australia calls both its 9 and 10 a suburb, so 10 is the neighbourhood and 9 the sub-locality above it, where before one of the two was dropped.
A Canada Pack with every level 2 to 11 has ten levels for nine tiers.

### One sorter is capped in size because huge buffers are slower

Where. `BuildPlan.sorter_bytes` and `derived_budget` in `src/builder/plan.rs`, and `MAX_DERIVED_BUDGET_BYTES` in `src/memory.rs`.

One sorter holds at most 1 GiB, whatever the budget is.
Sorting and indexing in buffers far larger than the CPU caches cost more than the spill they save.
The derived budget is three quarters of the free memory left after the fixed and per-worker overhead, at least MIN_BUDGET_BYTES and with no upper limit.
It grows with the machine for what is not a sorter: the planet's node coordinates alone take 13 GB, and Census archives are open side by side.
The budget is the most a build may hold, not what it aims to use, so most stages hold far less, and what they leave is page cache for the files the build maps.
A small machine gets less, so the build spills sooner instead of paging.

Rejected.

- **Give each sorter the whole memory budget.** Germany at 6.2 GiB ran slower than at 1 GiB.
- **Cap the whole budget at 1 GiB.** The planet's node coordinates would be read from a mapped scratch file on machines with room for them.
- **Raise the budget by hand to use idle memory.** Idle cores wait for a step that runs on one thread, not for memory.

Evidence.

North America on 8 cores, 2026-12-19, with a derived 9,134 MiB and with 15,360 MiB set by hand.
The stages that read no network took 8,424 s and 9,396 s, on a machine too noisy to call the second slower.
No stage before the last tracked more than 6,138 and 6,897 MiB.
In the second build no stage waited on a spill for more than 1.3% of its time.

Germany, 6.2 GiB against 1 GiB.
Germany with a 6.2 GiB budget took 57, 63 and 278 s to scan, join nodes and write records, against 49, 46 and 194 s with 1 GiB, on either allocator.
It spilled 9.8 GB instead of 15.0 GB to an SSD that was never the bottleneck.

### OpenAddresses job cache and download retries

Where. `cached_job`, `store_job` and `RETRY_WAITS` in `src/builder/addresses/openaddresses.rs`.

A job record is written beside its final name and kept only once it reads as a job, so a cut-off or garbled reply is never cached.
An unreadable cached record is removed so the next build asks again instead of failing on it.
A download that fails on the way (dropped connection, busy server) is retried after waits, because one stalled connect should not cost the rest of the build.

Rejected.

- **Fail the build on the first failed download or unreadable cached record.** A large build would lose everything fetched so far.

Evidence.

A Canada build fetches some 200 sources.

### Postcode centre is a medoid of a hash-ordered sample, keyed by country

Where. `Group::medoid`, `Accumulator` and `SAMPLE_POINTS` in `src/builder/osm/postcode.rs`.

A postcode point is the sampled member address with the least total distance to the others (a medoid), not a mean.
A real address is always returned, a few stray addresses do not move it, and it stays correct across the antimeridian where a mean of longitudes does not.
The sample keeps the 16 member points with the lowest hashes, so the result is the same whatever order addresses arrive in and memory is bounded by the number of postcodes, not addresses.
A medoid costs 256 great-circle distances per postcode and a country has hundreds of thousands of postcodes, so they are computed in parallel.
Postcodes are keyed by country, never by input file, because a planet file holds AU and NZ "2110" apart and a country split over two extracts makes one of each code.
Repeated identical points count once, so a block of flats does not outvote a street.

Rejected.

- **Mean of member coordinates.** A mean of longitudes breaks across the antimeridian and is dragged by stray addresses, for example one address mistagged with a Toronto postcode among Sydney ones.
- **Keying postcodes by input file.** A planet file holds AU and NZ "2110" as separate postcodes, and a country split over two extracts would yield one point per extract.

Evidence.

AU and NZ both use "2110".
256 distances per postcode, hundreds of thousands of postcodes per country.

### Records that stay in memory are rounded as a spill would round them

Where. `as_spilled` and `encode_geometry` in `src/builder/osm/spill.rs`.

A geometry a sorter keeps in memory is passed through the spill encoding and decoding so it holds exactly what a spilled one reads back.
Line vertices spill as 1e-7 degree deltas and are read back by a division that the node store's conversion does not always match to the last bit.
Without this, a record kept in memory would differ from a spilled one, so a street joined from it would get another representative point and, near a border, another context.
The delta encoding keeps the record store's precision without its range limit, so an out-of-range vertex fails the build the same way whether or not it was spilled, and non-finite vertices keep their raw bits for the same reason.

Rejected.

- **Keep in-memory geometry as converted from the node store.** It can differ from the spilled copy in the last bit, which changes a joined street's representative point and a border record's context.

### Street ways of one name join within 50 metres

Where. `JOIN_GAP_M` and `is_settlement` in `src/builder/osm/street.rs`.

Ways of one name in one area whose ends lie within 50 m are one street.
Ways of a road split at junctions share a node there, and a roundabout or a bridge named otherwise leaves a gap of tens of metres, while two roads of one name in one locality lie farther apart.
A place counts as a settlement only by its OSM place= value, so an admin area that is none, such as a ward or a local board, is not where its streets are said to be.

Rejected.

- **Join only ways that share a node.** Roundabouts and bridges named differently leave gaps of tens of metres and would split one street.

Evidence.

0.0003 degrees of longitude is about 30 m, inside the gap.

### The locality anchor and folded levels

Where. `anchor_level` and `folded_levels` in `src/builder/osm/boundary/tiers.rs`.

Each country has an anchor level for the locality tier, the tier an address query matches a town on.
It is the outermost level the table calls a city, else the outermost below the district.
When more levels lie above the anchor than tiers above locality, the outermost levels that claim no tier fold into the tier inside them and give up a tier of their own.
Where two share a tier the smaller boundary wins it.
The anchor is also given room to reach the locality tier, so an outer level that settles too deep cannot push it past its own.

Rejected.

- **Give every unnamed outer level its own tier.** The arrondissements took the locality tier and the communes the one below.

Evidence.

Australia's level 9 is tagged a suburb and is still the town an address names.
France in the planet has levels 3 (France metropolitaine) and 5 (Collectivite europeenne d'Alsace) that no table row names, beside 2, 4, 6 and 7 above its communes.
France metropolitaine shares Region by level, and holds no tier because it groups coded régions.
A smoke test over the whole table checks that every country with a town fills locality, including sub-national extracts that have no level 2 boundary and know the country only from the ISO3166-2 tag.

### The way pass classifies ways again instead of keeping them

Where. `way_features` in `src/builder/osm/scan.rs`.

The way pass classifies the ways a second time with way_features.
A reread of the way blocks costs less than writing every kept way's tags to scratch and reading them back.

Rejected.

- **Keep each classified way between the passes by writing its tags to scratch.** Writing every kept way's tags to scratch and back costs more than rereading the way blocks.

### Town reach is half way to the next town of its kind or bigger

Where. `measure_reach` in `src/builder/osm/towns.rs`.

A town reaches as far as the farthest address that names it and lies nearer to it than to any other town point of its kind or a bigger one.
An address past the half way line is that other town's, or names a town of this name by mistake.
Every town reaches at least half way to the nearest other town point, so a town no address names still holds the houses nearest it.

Evidence.

The code builds one tree per rank of towns of that kind and every bigger kind.

### Which OpenAddresses sources a country or region takes

Where. `select`, `area_of`, `dataset_of` and `licensed` in `src/builder/addresses/openaddresses.rs`.

A country covered whole takes every source under its path, countrywide and the others alike, because they come from different publishers and need not cover the same addresses, and the build drops a row repeating an address another source has.
A region takes the sources under its path (CA-ON takes the ones under ca/on/) and the country-wide sources of its country, whose rows it keeps only inside the region and the extract bounds.
A source keeps its rows inside the one named area that took it, or inside its country when several named areas took it.
A data set listed twice is taken once, at its latest job.
Dataset names are computed from every needed source before licence filtering, so leaving a source out for its licence never renames another's records.

Rejected.

- **Leave the country-wide source out of a region.** A region then misses every address that only the country-wide source holds.
- **Take only the countrywide source for a whole country.** Other sources come from different publishers and cover addresses it lacks.

Evidence.

CA-ON maps to the sources under ca/on/ and to ca/countrywide, kept inside Ontario.
Datasets look like openaddresses:nz/countrywide.

### Only admin levels 2 to 11 are areas of a Pack

Where. `RANKED_ADMIN_LEVELS` and `provisional_admin_layer` in `src/builder/osm/boundary.rs`.

An admin boundary at level 1, a supranational union, or at level 12 and up, past anything OSM ranks, is no area of the Pack.

Rejected.

- **Rank a union as an area.** It took the country tier of the country its centre lies in and pushed every level of that country one tier down.

Evidence.

With the union ranked, France became a region, its departments localities and its communes neighbourhoods, so its streets were labelled with their region.

### One country code fills a whole extract, and otherwise a boundary takes the country around it

Where. `country_codes_for` in `src/builder/osm/boundary.rs`.

Country codes come from the country boundaries, and from the `ISO3166-2` codes of the regions when an extract holds no country boundary.
When an extract has at most one code, every boundary takes it, or none when there is no code, so the whole extract is ranked as one country.
Otherwise a boundary keeps its own code, else takes the code of the country boundary that covers its representative point.
A sub-national extract holds no level 2 boundary, so the region codes are the only country codes it has.
Without them the per-country admin level table would be skipped for the whole extract, and every level would fall back to the convention, which is wrong wherever the country departs from it.

Rejected.

- **Guess a country per boundary when the extract keeps no usable country polygon.** It splits one country's boundaries into groups, and an off-convention level could then take a layer that a conventional level holds elsewhere in the same country.

Evidence.

A Tasmanian extract holds only the fragments of Australia's coastline that fall in its window, so Australia's polygon covers almost none of its boundaries.

### House numbers written N/M are read from the plain numbers around them

Where. `read_slash_numbers`, `fit` and `Votes` in `src/builder/osm/slash.rs`.

A slash means different things in different countries.
New Zealand writes a flat as unit/number ("10/1367" is flat 10 of 1367), and Poland writes a building spanning several numbers ("55/73") or standing on a corner.
The reading comes from the plain numbers of the same street within 250 m, because a unit number is nowhere near them while both ends of a range are.
Where one address cannot tell, the clear readings of its street, then of its grid cell, decide when 80 percent of them agree.
A flat read as unit/number becomes number M with unit N.
It is then found by its building's number, ranked by its unit, still found as written, and never placed as house N between its neighbours.
Every other reading keeps the number as written.

Rejected.

- **Choose the reading by country.** No tag says which reading an address means, and `addr:country` is seldom set.

### An address's locality is the first of city, town, village and hamlet it states

Where. `LOCALITY_KEYS` in `src/builder/osm/address.rs`.

The settlement an OSM address lies in is read from `addr:city`, `addr:town`, `addr:village` and `addr:hamlet`, and the first one stated wins.
A rural address often names the small place it is in instead of a city.

Evidence.

About 237,000 of New Zealand's addresses state only an `addr:hamlet`.

### A timezone is answered only where the zone file names exactly one

Where. `Timezones::at`, `Timezones::of_area` and `ZONE_FILE_PRECISION_DEGREES` in `src/builder/osm/timezone.rs`; `Zoning::stamp` in `src/builder/osm.rs`; `Reader::timezone` in `src/pack/mod.rs`.

The zone file is read one feature at a time, and each zone goes to a shape file as areas do, so the heap holds the largest zone while it is read and then only names and boxes.
A point gets a zone only where the file names exactly one.
An area gets a zone only when it lies wholly in one.
A record takes the zone of the most specific area of its chain that has one.
It stores a zone of its own, found at its point, only when no area of its chain lies wholly in one zone, so records in an area two zones share differ by that zone alone.
The file writes six decimals of a degree and OSM writes seven, so a border both draw may be two lines up to 1e-6 degrees apart.
An area outline is tested against a zone within that tolerance.

Rejected.

- **Pick one zone where the file names two.** The file draws a few disputed regions under two zones, and there neither zone is a fact.
- **Test area outlines against zone borders exactly.** An area ending at a border both files draw would seem to reach into the next zone.

### The ZIP code area of an address is its census block's

Where. `lent_postcodes` in `src/builder/osm/tiger.rs`.

A TIGER build reads ZCTA codes from the faces files of the counties it covers.
Those faces carry the ZCTA code beside the 2020 census block they belong to, and the Census Bureau makes ZIP code areas of whole blocks.
The step that finds the block of every address therefore also gives the ZIP code area of an address without a postcode, from the faces table alone.
A block whose faces name two areas gives none.

Rejected.

- **Fetch the national ZCTA polygons.** The county faces already carry the code, so a county build need not fetch them.
- **Look each address up in the outlines of the faces.** It unpacks and searches the outlines of 20.3 million faces to learn what the block already says.

Evidence.

In 120 of the 3,222 counties, 673,139 faces of 304,142 blocks name no block in two ZIP code areas.

### TIGER sections are columns of small chunks

Where. `src/pack/tiger.rs`.

Address ranges, census blocks, side codes and ZIP code areas are each written in chunks of 32 streets or 128 rows, one bit-packed column per field, with a packed directory of first keys to search.
A lookup decodes one chunk.
Neighbouring rows repeat most of a value, so ranges hold the change from the row before, the other side of the same line holds only its own numbers, and codes hold how recently the same code was seen.
Fractions along a street keep all 24 bits, and every value reads back as it was written.

Rejected.

- **Rows of fixed width.** A range took 22 bytes, although most of its line, ZIP code and fractions repeat the row above.
- **A code for each address as a varint difference.** Two neighbours either share a block or are far apart in the code, and the difference spends the most bytes on the second case.
- **Bigger chunks.** Reverse geocoding decodes a chunk for every answer, so a bigger chunk makes every answer slower.

### Census tables are read a column at a time

Where. `Table` in `src/builder/osm/tiger/table.rs`.

Each step uses 1 to 16 columns of a TIGER table, and a county's faces table has 42.
The table stays as the bytes of the file, a step finds its columns by name once, and each value is read from its place in the row when it is needed.
A missing column fails the build.
The shapes of an archive are cut into pieces of 256 KB of whole records, and each piece is read by the `shapefile` crate on its own core.

Rejected.

- **The `dbase` crate's records.** It decodes every column of every row into a new map from column name to value, on the one thread that reads the archive.

### The steps after the last record run side by side

Where. `Halt::side_by_side` and `Lookups::read` in `src/pack/finishing.rs`; `Run::finish` in `src/builder/osm.rs`.

Once the records are written nothing changes them, and every later step only reads them.
Training the address parser, the structured index, the record ids, the prefix lists, the famed list, the place table and the Census sections therefore run at once.
The parts of the text index are also merged into one meanwhile, and only the structured index waits for them, because it keys documents by their number in the merged index.
Each step returns its sections, and the Pack appends them in a fixed order, so the file does not depend on which step ends first.
The files of the text index leave the scratch directory as soon as the Pack holds them.
A checkpoint taken before these steps keeps the parts of the text index beside the Pack, and a resumed build merges them again.
The first step to fail stops the others where they next check, and its error is the one the build reports.

Rejected.

- **One step after another.** In a 9,931 s North America build on 8 cores, the text index merge took 460 s on 1.7 cores, then training 83 s, then the structured index and the Census sections 3,089 s on 3.8 cores.
- **Append each section as its step ends.** Two builds of the same input would differ byte for byte.

Evidence.

The old and the new build ran at the same moment on 4 cores each, and swapped cores every round.
North Carolina, with Census data, an address file and Overture places, took 743 s and 674 s before and 446 s and 396 s after.
The Netherlands, with none of them, took 559 s and 656 s before and 451 s and 486 s after.
The new build also had the Census columns, the block reads of address files and the other changes made with this one, so the gain is not from the overlap alone.

### The place table is written once, when the Pack is whole

Where. `Lookups::add_to` in `src/pack/finishing.rs`.

The table is tied to the fingerprint of its Pack, and each section added changes the fingerprint.
The build reads the places beside the other last steps and writes the table after the last section.

Rejected.

- **Write it when the text index is sealed.** The sections added later made it stale, so the first server to open the Pack built it again, 117 s for North America.

### Workers take the next piece at once, and results are used in order

Where. `map_in_order` and `map_admitted` in `src/util/ordered.rs`.

PBF blobs, blocks of address files, cached Overture rows, address book chunks, training rows, structured index chunks and TIGER archives are each read on every core, and one thread uses the results in the order of the input.
A worker takes the next piece as soon as it ends one, and the reader stops only when four pieces a worker wait to be used.

Rejected.

- **Batches.** Every worker waits for the slowest piece of its batch and then for the thread that stores the batch.

### Addresses are placed on a thread of their own

Where. `Placing::place` in `src/builder/osm.rs`.

The step finds the country of each new address group on every core, and one thread then lends street names and postcodes and numbers the records, because both depend on the address before.
The next batch is read and located while that thread works.

### A TIGER archive starts as soon as another ends

Where. `Gate::run` in `src/builder/osm/tiger.rs`, on `map_admitted` in `src/util/ordered.rs`.

One archive a core is matched at once, each holding a share of the build's memory while it is open.
The next archive starts when one ends and its memory fits, and results are taken in the order of the input so a build is the same every time.
An archive too big for the memory left runs alone, as does one whose size cannot be read, and it books up to the whole budget so that none starts beside it.
An archive books its zipped bytes and twice its expanded shapes and table: once as read and once as decoded areas.

Rejected.

- **Waves of eight.** Counties differ in size by a hundred times, so most workers waited for the biggest county of each wave.
- **Book 12 bytes per zipped byte or 4 per expanded byte.** Those are guesses that took three to five times what an archive holds, so a state's blocks booked up to 2.7 GiB and ran alone in a 3 GiB budget that now takes three.
  The parser training and the index sorters share the budget at that moment and lost the room as well.

Evidence.

The archives of the Washington DC build, each measured alone by the heap it added, on 8 threads.
Six state block archives held 0.83 of the new booking at the median and 0.86 at most, and the old booking was 2.9 to 3.2 times what they held.
Six counties held 0.41 at the median and 0.44 at most, since only the table of the faces archive is read, against 4.6 to 5.0 times.
Virginia's 2010 blocks held 817 MiB, booked 2,716 MiB before and 992 MiB now.

### A TIGER build downloads its archives first, from the Census website or its FTP mirror

Where. `fetch_archives`, `fetch_to_cache` and `download` in `src/builder/osm/tiger.rs`, and `Run::start` in `src/builder/osm.rs`.

A TIGER build downloads its archives before it scans the map, so a download that fails stops the build in minutes instead of after its longest steps.
It takes the address range and faces archives of every county whose outline overlaps the bounding box of an input, and the block archives of their states.
The counties the build reads later are those with a street in the Pack, and those lie inside the inputs, so the build reads nothing it did not download.
An archive in the cache that opens as a Zip archive is not downloaded again.
Each archive is written to disk as it arrives and stored only once it opens as a Zip archive.
The Census website answers some downloads with a rejection page and status 200, and its CDN serves that page for days, so the build fetches an archive from `ftp2.census.gov` whenever the website errors or sends anything else.
The mirror holds the same tree and answers over IPv6 first, so the build uses extended passive mode, which works over IPv4 and IPv6.

Rejected.

- **Download each archive when its step reads it.** A refused archive stopped a US and Canada build after 28 minutes, and a planet build would stop hours in.
- **Retry the website with a query string that misses the CDN cache.** The website's firewall refused the requests in the first place, and the mirror answered while it did.

### A chain's Wikidata item gives a place no importance

Where. `brand` in `src/builder/osm/poi.rs`; `prominence` in `src/builder/osm/tags.rs`.

A POI's `brand:wikidata` is kept on its brand.
Only the place's own `wikidata` or `wikipedia` counts toward its prominence.

Rejected.

- **Count the brand's item as the place's own.** The item is the chain's, never the place's.

## Reading OSM data

### Admin levels come from a per-country table, not code

Where. `verdict` and `AdminLevels` in `src/builder/osm/boundary/levels.rs`.

Which layer each admin level is comes from a vendored table read the same way for every country, with rules by OSM id (London is a city), by level inside another boundary (a level 10 inside Berlin is a neighbourhood), by designation (a British unitary authority is a district) and by level (Germany's 5, 6 and 7 are districts, 8 cities).
A country or level the table does not list keeps the layer the boundary code gives it.
A group of regions (関東地方) counts as a region because queries name it, and a record keeps the smaller region (its prefecture) as its own.
A country described only down to its regions (the UAE and its emirates) has no locality tier, and no ranking can invent one.

Rejected.

- **Invent a locality tier by ranking when the table has none.** No ranking can invent a tier the data does not describe.

Evidence.

Germany's levels 5, 6, 7 and 8, London, Berlin level 10, the UAE emirates and 関東地方.

### Admin tiers are deeper than the conventional five and search as their parent tier

Where. `PlaceLayer` and `PlaceLayer::record_layer` in `src/record.rs`.

The place tiers include SubRegion, SubDistrict and SubLocality between the conventional ones.
Germany maps nine admin levels, three of them state_district and two city_district.
With one tier each those collapse and all but one boundary of each is dropped from every German address.
A Sub tier is stored and searched as the tier above it, so a query for a district still matches a subdistrict, while the exact tier is kept on the context entry that the response reports.
Place sorts last because it is no admin tier, since an island can be smaller than a locality or larger than a region.
Tier discriminants are the on-disk encoding and cannot be renumbered without a version bump.

Rejected.

- **One tier per conventional level only.** German addresses would lose all but one boundary of each of the repeated levels.

Evidence.

Germany has nine admin levels, three state_district and two city_district.

### A place without an address says what stands closest

Where. `near` and `label_with_the_street` in `src/response.rs`, and `house_candidates` in `src/pack/spatial_index.rs`.

Most places state no address, so a list of one chain's shops was the same line over and over.
A place that states no street now carries `near`, the closest address within 50 m or else the closest street within 100 m, and that street follows its name in `label`.
It is a field of its own because it says where to look and not what the address is.
`address` keeps its meaning, the parts a source states, so nobody posts a letter to a number og guessed.
An answer in another vendor's format puts the label where that vendor puts an address, so there `leave_out_what_is_near` takes the street and `near` out again, and a place is written as its source states it.
An address counts only when its number holds a digit, in any script, because mappers also write a word there: Branch in Toronto, s/n in Mexico City, همکف in Tehran.
In seven cities 424 of 1.03 million addresses had no digit, and near Branch Front Street East sends nobody anywhere.
The closest address names the street before the closest road does, because a shop on a corner is numbered in the street its door faces.
A name that already holds the street does not get it twice.
It is read when an answer is written, from the index `/reverse` uses, so it works for every place of every source, costs a Pack nothing and needs no rebuild.
Nominatim does the same when it imports, where a place without `addr:street` belongs to the closest street.
That og also gives the closest number, marked as close and not as the place's own, is og's own choice.

Rejected.

- **Give the closest address as the place's address.** The street is right but the number is right only about half the time, even within 10 m.
- **Take the street of the closest road only.** Where the two differ within 10 m of a house, the house's street is right 77% of the time and the road's 16%.
- **Store the street with each place in the Pack.** It makes the Pack larger and a build longer for something two index reads give.

Evidence.

Up to 500 places in each of 19 cities in Europe, Asia and the Americas, 8,501 that state an address, had it hidden, and this rule was asked where they stand.
The street was the right one for 77%, from 45% in Tehran to 93% in Warsaw, and where a number was given it was the right one too for 42%.
Within 10 m the street was right for 91% and the number for 54%.
Tokyo adds none, because its places state no street.
Of 9,500 places in those cities that state no address, 59% get a close address, 37% a close street and 5% nothing.
Jakarta, Delhi and Tehran have few addresses in OpenStreetMap, so most places there get a street.

### Closed-for-good objects are not POIs, and POIs also emit address records

Where. `emit_poi` and `is_poi` in `src/builder/osm/poi.rs`.

A lifecycle prefix such as disused, abandoned, was, demolished or razed makes a different key that no preset reads.
Something closed for good is therefore no place, and no record can claim it is closed.
A POI that states a valid address also emits an address record, because address search reads addresses alone and would otherwise miss every house only a POI states.

Rejected.

- **Keep lifecycle-prefixed objects as POIs flagged closed.** No preset reads those keys, so the record could never say it is closed.
- **Leave a POI's address only on the POI.** Address search reads addresses alone and would miss every house that only a POI states.

Evidence.

The prefixes tested are disused, abandoned, was, demolished and razed, with a pub named De Pindol as the example.

### Node store keyed by rank in a bitmap of needed ids

Where. `NodeSet` and `Locations` in `src/builder/osm/locations.rs`.

The scan marks every node a kept way or multipolygon POI references in a bitmap over the id space.
The node pass keeps only the coordinates of marked nodes, appended in id order, and a node's slot is its rank (the number of marked ids below it), answered by a popcount index in a few word reads.
Marked ids the input lacks are unmarked as the pass goes so ranks stay dense.
This costs 8 B per needed node plus 0.13 B per id of the id space, and og needs about one node in seven.
Coordinates are memory-mapped from scratch when the budget cannot hold them.
After the mapped node pass clears missing ids, sparse bitmap chunks become sorted 16-bit offsets wherever the offsets and their directory use less memory than the bitmap.
The bitmap serves concurrent marking, so the memory savings begin after the node pass finds the needed coordinates.
The dense rank path remains in use for dense chunks and for coordinates held in memory.
A checkpoint still stores the same bitmap words, and mapped restore builds the compact directory as it reads those words.
The number of restored ids must match the saved coordinate slot count.

Rejected.

- **Sort references and coordinates by way id through scratch.** It wrote 21 B per reference to scratch twice over.
- **Store every node, as dense and sparse index stores in other OSM tools do.** Costs 16 B per stored node and stores nodes no way needs.

Evidence.

8 B per needed node plus 0.13 B per id, against 21 B per reference written twice by the sort approach.
About one node in seven is needed.
The IWT squeeze with a 256 MiB builder budget reached its 1,690 MiB cgroup limit during ways assembly on `67109f8`.
The baseline retained a 837 MiB node bitmap for 84.5 MiB of mapped coordinate slots, and the capped run read 89.8 GiB while the way input barely advanced.

### Import Overture Places through DuckDB and resolve matches against OSM

Where. `current_release`, `query`, and `RawPlace::place` in `src/builder/places/overture.rs`, `Place` and `Identity` in `src/builder/places/mod.rs`, `overture_bounds` in `src/builder/osm/pbf.rs`, `same_imported_place` in `src/builder/osm/poi.rs`, `Run::import_overture` in `src/builder/osm.rs`, `Writer::write` in `src/pack/record_store.rs`, and `Catalogue::find_id` in `src/pack/ids.rs`.

`--overture` reads the current supported Places release through DuckDB. The query projects the fields OG uses and prunes by the footprint's bounding boxes. `Footprint` clips the points to the supplied polygons. Regional builds publish compressed candidate rows only after a complete query, keyed by release and footprint so the same inputs can be replayed when admission rules or POI matching change. OG admits only reviewed provider and licence combinations and carries the notices and original GERS IDs in the Pack.

The query engine takes up to 64 MiB per build worker from the available budget, with a 256 MiB minimum and a 2 GiB ceiling.
A smaller allowance reduces the query thread count.
The reservation lasts until the query process exits, and cached rows need no reservation.
The shared-pin aggregate can use several workers because the order of its coordinate groups has no effect on the join.
The final scan uses one worker and disables read-ahead to keep the row order used to break ties during the build.
A trial with parallel workers in both parts returned the same raw row set for Washington DC in a different order.

On a cold build, the Overture query starts before the OSM passes when the existing shared build budget and scratch forecast leave room.
Regional builds write the same temporary zstd candidate file in the cache directory and account for that volume's free space.
The file becomes the regional cache only after the import stage has used the rows successfully.
A worldwide build counts the new temporary file against scratch and removes it as soon as replay finishes.
The import stage checks the footprint and verification stamps again, applies publication policy and assigns the normal record sequence in query order.
It reports a query error after using any earlier rows, as with a synchronous query.
Temporary files are excluded from the checkpoint, so a resume before import checks the published cache and starts another query when needed.
A warm cache leaves the engine unreserved.
If the background file reaches its allowance, the import stage runs the query in place with its usual resource limits.

The 28-worker cold USA build spent 10m22s in Overture after 8m04s in earlier work.

The raw confidence floor is 0.80 with a 0.77 Foursquare exception. A 16-area sample of release 2026-11-18.0 found 34,468 eligible Foursquare-rooted POIs at exactly 0.77. Seattle kept 69% of eligible Foursquare-rooted candidates at 0.80, while each sampled area outside the US kept none. A release-specific review must confirm the normalized name and pin within 15 meters, or the record must come from an AllThePlaces store locator with an address and a POI name containing its brand. The Seattle sample included unbranded municipal inventory such as maintenance sites classified as parks and branch records with only a neighbourhood as a name. Other contributing datasets can appear only as field provenance and may share upstream records, so their presence cannot establish an independent confirmation.

An exact coordinate with 25 or more rows of differing names requires individual review. The check covers the raw rows, including those removed by the category and confidence filters. This catches registered-office piles even when some entries resemble restaurants or reach high confidence. Reviews can admit genuine co-located places individually. The Pack build report counts records rejected for shared pins and missing corroboration.

`poi_merge::resolve` uses the existing disk-backed sorter to put canonical OSM places and Overture candidates into geographic tiles. OSM places within the search radius of a tile edge appear in both tiles. Each Overture candidate is evaluated once against nearby OSM places, including across primary names. The category must agree and conflicting branch or business identifiers rule out a match. A postcode from a duplicate OSM feature can veto a match when the chosen feature has no postcode. That evidence travels in the matching copy so the Pack retains the chosen address. A point inside the OSM outline or a brand match within 15 meters can corroborate a shared name. A matching phone and branch address can corroborate a match across names. A candidate that matches several OSM places stays separate, as do several Overture records that could all match one OSM place. The uniquely matched OSM record keeps its source record and gains a GERS lookup alias.
Imported Places have searchable name, category and locality. Their supplied address is result metadata. The Seattle baseline's rooftop result for 1000 4th Avenue fell behind an address-range estimate when imported Places entered the address index and parser training. Keeping Places out of those inputs preserves the address corpus.

DuckDB already reads GeoParquet for the region catalog. The native Apache Parquet reader considered for the builder pulled in a dependency the current Cargo licence policy rejects and another flagged by the advisory check. Reusing DuckDB keeps Parquet and geospatial query code out of the Rust binary.

The Linux release size check permits growth of up to 1%. The Overture build with the plain OpenAddresses licence catalog grew by 1.087%. The binary embeds a compressed copy of the licence catalog, using the same zstd decoder and source parity check as the category catalog.

### OSM POI duplicates merge on exact keys

Where. `resolve`, `one_place` and `conflict` in `src/builder/osm/poi.rs`.

Entity resolution for OSM POIs is blocked by name and uses exact keys only. Overture matches follow the rules in the preceding decision.
Two records are one place when nothing conflicts and one rule holds.
The rules are the same Wikidata item, or the same kind with one point inside the other's outline, or the same kind and address, or the same kind drawn with a shared node (a canal in pieces).
A shared Wikidata item alone is not enough.
Records that state different addresses, items, websites, phones or refs are two places whatever else they share.
Each record joins the leader, never another member, so a run cannot chain.
Merged ids stay as aliases.
A wrong merge hides a real place while a missed one only shows it twice, so the rules lean toward not merging.

Rejected.

- **Merge by same name plus distance.** Same name and distance mostly join different things, such as chalets 9B and 9D, two pubs facing each other, or both sides of a bus stop.
- **A shared Wikidata item alone as proof of one place.** An organisation tags every one of its offices with its own item.
- **Center clustering where a record can join any member.** A run of records could chain into one place.
  Joining only the leader prevents that.

Evidence.

Examples are chalets 9B and 9D, two pubs facing each other, both sides of a bus stop, a canal drawn in pieces, and an organisation whose every office carries one item.
A chain's name group holds thousands of copies, so outlines are held in an R-tree to keep each test to the outlines that could cover the point.

### PBF blobs are read through a buffer that survives seeks

Where. `Buffered` in `src/builder/osm/pbf.rs`.

The PBF reader keeps its buffer across a seek to a position the buffer already holds.
The blob reader seeks to every blob it is asked for, and the blobs of one kind mostly follow one another.

Rejected.

- **The standard `BufReader`.** It drops its whole buffer on any absolute seek, so reading the blobs of one kind read the file again, buffer by buffer, for each blob.

Evidence.

A test pins that `BufReader` reads its buffer again after an absolute seek to a byte it already holds.

## Pack format

### Admin context is a variable-length chain, not a fixed tuple of slots

Where. `AdminContextTuple` in `src/record/context.rs` and `MAX_CHAIN` in `src/pack/context.rs`.

A record's context is the chain of areas it lies in, outermost first, with a length that follows the country's hierarchy.
The build keeps every boundary, and the lossy step moves to the response, where it is recomputed per request and costs nothing permanent.
Chains are interned and a record stores only the chain id.
A chain is bounded at 32 entries so a corrupt length cannot drive a huge allocation.
Chains vary in length, so offsets are walked once at open.

Rejected.

- **A fixed tuple of named slots (the first format held six slots).** It has to choose which of a country's levels to keep, and the dropped ones are gone from every address in that country for the life of the Pack.

Evidence.

Germany maps nine admin levels and Monaco two.

### Country and place areas contribute only their main name to record text documents

Where. `indexed_area_names` in `src/pack/mod.rs`.

A record's text document carries every name of each area it lies in, except the country and the place area (an island), which are indexed by their primary name alone.
The parser's dictionaries still hold every name.

Rejected.

- **Index every language name of the country and place on every record.** A country or an island has hundreds of names, one per language, and every record in it would carry them all.

Evidence.

Hundreds of names per country or island, one per language.

### Publishing keeps old generations and sets keep before CURRENT can name the new one

Where. `publish` in `src/pack/publication.rs`.

Old Pack generations are kept when CURRENT moves because running servers may still map them.
The pointer is written under a unique temporary name so simultaneous builders never share writes.
The keep flag is set the moment CURRENT may name the generation, so a later failure never deletes the Pack that servers are told to open.
Before the switch the Pack is opened with the serving readers, verified, and its text documents are checked to cover every record once.

Rejected.

- **Delete previous generations on publish.** Running servers may still have them mapped.
- **A fixed shared pointer file name.** Simultaneous builders would share writes.

### Record store interns strings per segment and writes address runs as continuations

Where. `SEGMENT_RECORDS`, `DICTIONARY_BUDGET_FRACTION` and `AddressRun` in `src/pack/record_store.rs`.

Strings are interned per segment, not in one dictionary of every distinct string of the input, so the build holds only one segment's dictionary in memory.
A segment ends after SEGMENT_RECORDS records or once its dictionary uses its share of the build budget (one eighth), whichever comes first, and only between blocks, so a continued address reads its anchor's strings from the same segment.
Records are in Hilbert order, so a segment covers one area and most of its strings are its own.
Only widely shared ones (countries, regions) repeat across segments.
The string table uses FxHash, not SipHash, because every string of every record is looked up on the one thread that writes records in order, and the strings come from the build's own input file.
An address that states the same street, place, areas, locality, region, postcode, country, street postcodes, building and admin context as the one before it in its block is written as a continuation holding only number, unit, point and id as small deltas.
The run's first address in the block, its anchor, holds every shared field, so any record decodes from its own block.

Rejected.

- **One global string dictionary for the whole build.** It would keep every distinct string of the input in memory.
- **SipHash for the string table.** Input is the build's own file, so hash-flooding resistance buys nothing on a hot single-threaded lookup.

### Neighbouring addresses share one search text while they are written

Where. `AddressText`, `AddressGroup` and `Fields::prepare` in `src/pack/text_index.rs`.

A run of addresses on one street becomes one text document, so all but the first text of a run would be built and then dropped.
Each worker keeps the last address text it built and reuses it when the next address has the same street, areas, postcodes and country.
House numbers, units and the extent stay with each address and join when the group closes.
`text_parts` names every address field, so a new field does not compile until someone decides whether it changes the text.

Rejected.

- **Mark an address as "same as the one before" and keep no text.** A group ends after 1,024 addresses, and the next group then has no text to start from.

### Record writing runs three jobs on their own threads, and the text merge starts early

Where. `Writer::commit_stream`, `Merging` and `Sealing` in `src/pack/mod.rs` and `Writer::add_batch` in `src/pack/text_index.rs`.

Persistent writers for the dictionaries and text index work beside the record store and spatial writer, and each takes batches in order.
The text writer renders completed address groups in parallel while preserving one document at a time submission order and index segment boundaries.
It renders on its own thread when the caller is already on a Rayon worker, since the caller may use a separate pool.
The last address group of a batch stays open so the next batch can extend it.
Merging the text index's segments is most of sealing and runs on one thread, so it starts at once beside the parts sealed before it.
The sealing checkpoint waits for the text parts to commit and release their writers, then syncs those immutable directories while the merge writes its own directory.
Sealing the records and the map index goes on while the merge runs, and so do the steps after it that do not read the text index.
A checkpoint includes the merged directory only after it is complete, so a resumed build can reuse committed input parts and replace any partial merge.

Rejected.

- **Feed the three consumers from one thread in turn.** They read none of each other's state, and one thread feeding them in turn bound the whole step.

### Records are stored in Hilbert order, not Morton order

Where. `hilbert_key` in `src/util/hilbert.rs`.

Records are ordered along a Hilbert curve so neighbours on the map are neighbours in the Pack.
A reverse lookup or a batch of nearby addresses then touches a few adjacent pages, and delta-encoded coordinates stay small.
Latitude is stretched by 2 before indexing so the grid is square, since longitude spans 3.6e9 units and latitude 1.8e9.

Rejected.

- **Morton order.** It has long jumps at quadrant boundaries, which Hilbert does not.

Evidence.

Longitude spans 3.6e9 units and latitude 1.8e9 before stretching.

### Scratch ledger degrades by compressing harder, and Windows scratch files are marked temporary only while they fit the cache

Where. `Scratch` and `raise` in `src/extsort/scratch.rs`.

A refused reservation steps zstd through levels 1, 3, 6 and 9.
Level 1 compresses at several hundred MB/s per core, and past 9 the gain is small and the cost steep.
Only after that does the build stop.
Scratch files are synced only once a checkpoint names them.
On Windows they are marked temporary only while what was spilled fits the page cache the build leaves free, because the lazy writer then keeps them in memory, but past that it would push the Pack and the input out of the cache.
Retired files give way first, and the checkpoint they belong to is given up, never the build.
Peak counters read first before fetch_max, because a written block rarely moves a peak and fetch_max takes the cache line exclusive even when it does not.

Rejected.

- **Mark every scratch file temporary on Windows.** Past the free cache size it would push the Pack and the input out of the cache.
- **Compress above level 9.** The gain is small and the cost steep.
- **Call fetch_max on every block.** It takes the cache line exclusive even when the peak does not move.

Evidence.

Level 1 compresses at several hundred MB/s per core.

### Spatial index gives lines and context points their own trees

Where. `LINES`, `BLOCKS` and `CONTEXT` in `src/pack/spatial_index.rs`.

There are three packed R-trees. spatial/blocks has one box per record block around its point records, so a query decodes the blocks near it whole, which takes microseconds for 64 records, and a box per block costs a fraction of a byte per record. spatial/lines has one box per street or interpolation line, because one long road would stretch a block's box over every query along it. spatial/context has one box per place and postcode point, so wide-radius admin lookups pass over the address blocks.

Rejected.

- **Put lines inside the block boxes.** One long road stretches a block's box over every query along it.

Evidence.

Decoding a 64-record block takes microseconds.

### Stable ids cover only OSM objects, via a perfect hash that stores no id

Where. `key`, `build` and `find` in `src/pack/ids.rs`.

The id lookup holds only OSM places, areas and streets.
Imported OpenAddresses rows are left out (key returns None for a Row), because their row ids renumber every release, so a saved one would open another house.
A street answers to any of its ways' ids, since a map tile names the way a tap lands on.
The lookup stores no ids.
A minimal perfect hash (FMPHGO from the ph crate, about 2 to 3 bits an id) maps each id to a slot holding its first block number.
Because the hash also sends unknown ids to some slot, a lookup checks the record's own id.
An object that is records in several blocks (a way that is both a POI and a district) has its other blocks listed apart, by key.

Rejected.

- **Stable ids for imported OpenAddresses rows.** Row ids renumber every release, so a saved id would open another house.

### Text index layout choices for ranking and compression

Where. `CHUNK_DOCUMENTS`, `Fields::place_name_text`, `unique_words`, `Document::from_record`, `PostcodeAreas` and `Writer::add_document` in `src/pack/text_index.rs`.

Documents arrive in Hilbert order and each part takes 8,192 in a row before the next part takes the next ones, so every posting list runs in long stretches of the map, which pack into far fewer bits than the one-by-one spread of a many-thread writer.
Place-name text is its own field apart from address fields so a word common in shop names stays rare among street names, while context stays shared because one list of a town's neighbours compresses far better than two.
Each word of a record counts once, since without field norms a repeat such as "Walmer Road Parkette, 227 Walmer Road" or "Upper Queen Street" also named "Belgium Street" would add to its score and a record would outrank the one a query names on repetition alone.
What a record is and where it is go to separate fields so a name word is not matched by an area's name ("Kingston Road" by an address in Kingston, "Danforth Avenue" by one in the Danforth neighbourhood).
The where field holds locality, region, country, postcode and context names because a POI name alone rarely identifies one place ("Tim Hortons") and most addresses carry no addr:city.
Postcode centroids rank a record that states no postcode by its nearest one, since most addresses state none and a query's postcode could otherwise rank only the few that do.
Documents are added one at a time so Tantivy's bounded indexing queue blocks the producer when the indexer falls behind, where a batch would be one message and the queue would hold thousands of batches.

Rejected.

- **One shared field for all names and address text.** A word common in shop names would be common among street names too.
- **Feeding documents to the indexer in batches.** A batch is one queue message, so the queue would hold thousands of batches and every record of the build.
- **Count repeated words with field norms off.** Repeats would add to the score so repetition alone could outrank the named record.
- **Rank postcode only from stated postcodes.** Most addresses state none.

### Area word postings live in their own section as run-length bitmaps

Where. `src/pack/context_postings.rs`, `Writer::compact` in `src/pack/text_index.rs` and `src/search/context.rs`.

The `context_text` field is still indexed by Tantivy while a Pack is built, then its postings move out of the merged segment into `text_context/terms` and `text_context/postings`, and the field's parts are cut from the segment's `.idx`, `.term` and `.pos` files.
A town's or country's word is on every record in a long run of documents, and Tantivy spends bits on each one, while a bitmap in the standard roaring layout stores a run as two numbers.
Each list is stored once however many words share it, a word on one document is kept in the term map's value, and a short list is kept as gaps where that is smaller than a bitmap.
Queries on the field go through `ContextTermQuery` and `ContextPrefixQuery`, which give the same documents, `size_hint` and BM25 scores as `TermQuery` and a one-word `PhrasePrefixQuery`, so every combination with other clauses scores and orders as before.

Rejected.

- **Share equal lists inside Tantivy's own files.** Tantivy's term dictionary stores only where each list starts and takes its end from the next word's start, as a delta from the first word of its block, so a word cannot point at another word's list.
- **Inline single-document words, one dictionary for all fields, or Elias-Fano lists in the other fields.** Tantivy keeps one dictionary per field, reads every word's list from the postings file and has one fixed list codec, so each needs a fork of Tantivy.
- **Move every field out of Tantivy.** As bitmaps the other fields shrink by 4 percent together, against 80 percent for `context_text`.
- **Depend on the `roaring` crate to build the bitmaps.** og reads the layout itself to seek without decoding a list.

Evidence.

On planet with equal lists shared, the 2,125 MB of `context_text` postings become 435 MB, and the other fields together go from 4,316 MB to 4,142 MB.
On the Denmark OSM extract of 2026-11-28, built with `RAYON_NUM_THREADS=16`, `.idx` goes from 20.4 MB to 12.4 MB beside 0.8 MB in the two new sections, and the Pack from 121.4 MB to 114.0 MB, with 0 of 13,148 answers different.

### A Pack is read in whole when it fits, and read without readahead when it does not

Where. `Container::advise_random_reads`, `Container::prefault_sections` and `advise` in `src/container.rs`.

A reader that looks things up all over the Pack, such as the server or parser training, tells the OS how it will touch the mapping.
A Pack that fits in half the available memory is read in at once in large reads, so no lookup waits on a fault of its own.
On Linux that is `MADV_POPULATE_READ`, or `MADV_WILLNEED` before Linux 5.14, and on Windows `PrefetchVirtualMemory`.
A Pack that does not fit is mapped with `MADV_RANDOM`.
Windows has no advice against readahead on a mapped view, so there a Pack that does not fit gets no hint.
A reader that only looks things up in some sections reads in only those, when they fit in half the available memory, so parser training reads `parse/*` without the whole file having to fit.
The mapping is read-only and never flushed, and a hint the OS refuses changes nothing else.

Rejected.

- **Leave a Pack larger than memory to default readahead.** Readahead pulls in pages no lookup asked for and pushes out the pages lookups did ask for.
- **Read in parser sections only when the whole Pack fits.** Parser training reads only `parse/*`, which fits on machines where the whole Pack does not.

### A Pack's checksums are checked on publish and on request, never on open

Where. `Container::verify` in `src/container.rs`; `publish` in `src/pack/publication.rs`; the `pack verify` command in `src/main.rs`.

Checking every section against its checksum reads the whole file.
It runs when a Pack is published and when `pack verify` is asked for, as after a copy.

Rejected.

- **Verify on every open.** It reads the whole file.

### Street names by language are read from the mapped Pack

Where. `src/pack/street_names.rs`.

Names of streets in other languages have a section of their own, in record order with one index row for 64 streets, and a lookup reads at most 64 short entries from the mapped file.
The build appends each street's names to a scratch file as it writes the record, and only the index stays in memory, a quarter byte for each such street.
Areas keep their names in memory, because there are few of them and search reads them on every query.
A street keeps its language names only when one of them differs from its main name.
The section is written only when a street has such names, so a Pack without one opens as before.

Rejected.

- **Keep street names in the map that holds area names.** It is filled when a Pack opens, so every server would hold every street name of the planet in memory, asked for or not.
- **Collect them in memory during the build.** The list was outside the memory budget.

Evidence.

Measured on the Geofabrik extracts of 2026-12-22 for Valencia (143 MB) and the Basque Country (70 MB), built and opened with debug binaries at a 1,024 MiB budget on 8 threads.
Valencia tags 195,091 names by language on 130,435 named highway ways, of which 54,812 names on 27,919 streets are stored.
Heap after opening its Pack went from 6.2 MB with the map to 0.3 MB, and the names take 1.4 MB of a 60.0 MB Pack, 26 bytes a name against about 110 in the map.
The Basque Country stores 16,250 names on 8,088 streets, and its heap at open went from 1.6 MB to under 0.3 MB for 23 bytes a name in the Pack.
OSM tags about 10.8 million such names in the world.
If every one were stored the section would take about 280 MB, where the map would have held about 1.2 GB on every server, and at the share these two extracts store it is about 85 MB and 350 MB.
The planet itself was not built.
Heap in the stage that writes records stayed at 504 and 513 MB for Valencia, since that much is spent elsewhere, so the build side is bounded by design and shows no gain at this size.

### Text sections carry an empty document store

Where. `empty_store` and `STORE_EXTENSION` in `src/pack/text_index.rs`.

Nothing reads stored documents, so each text segment's `.store` file is replaced in the Pack by the store of one empty document.
Tantivy opens every segment's store and never checks its document count, so a valid empty store is enough.

Rejected.

- **Keep the store Tantivy writes.** It writes a 4-byte offset for every document even when no field is stored.

Evidence.

On a planet Pack that store came to 471 MB.

### Land parcel numbers live in their own fields and layer

Where. `PARCEL_LAYER`, `Fields::parcel_street`, `Fields::parcel_number` and `Prepared::mark_parcel` in `src/pack/text_index.rs`, `TextSearcher::parcel_clause` in `src/search/queries.rs` and `TextSearcher::parcel_answer` in `src/search/listing.rs`.

An address from a data set of land parcel numbers (地番) is indexed under the layer `parcel` beside `address`, with its street and number in parcel fields of their own.
Address search leaves the parcel layer out, and a parcel lookup of its own searches the parcel fields.
Document counts for the address layer leave parcels out too.

Rejected.

- **Index parcel numbers in the address fields.** Parcels would change house-number search and its scores.

## HTTP API

### A forward answer carries no score

Where. `ForwardProperties` in `src/response.rs` and `flat_columns` beside it.

A forward answer says how good it is by its place in the list and by four fields.
The order of the list is the ranking.
`accuracy` says how precise the point is, `match` says how each stated address part fared, and `fallback` marks an answer that is not what was asked.
`confidence` is the one number, a probability fit per Pack, and it is absent until the Pack is calibrated.
Search orders answers by keys compared in turn and never summed, so no single number holds that order.
Any score would be worked out after ranking, from evidence the other fields already show.
The text score stays inside search, where it collects the rank window and gives the margin the confidence model reads.

Rejected.

- **Keep the raw text score.** It is unbounded and comparable only within one response, and an answer from the structured stage carried 0.0 above text answers that scored higher.
- **The share of the query's words the answer carries, each weighted by how rare it is, never rising down the list.** The order comes from where an answer lies before its words, so each share was clamped to the one above it and no longer described its own answer.
- **The share of stated address parts confirmed in full.** A partial postcode earns nothing, so a correct answer reads as a poor one, and the number repeats what `match` says part by part.

Evidence.

On a Netherlands Pack, 1,964 of 2,000 first answers carried 0.0 under the raw text score.
Under the share of confirmed parts, first answers at 1.0 fell from 1,911 to 121 of the same 2,000 while 1,998 stayed correct, and 130 of 920 lists rose.

### /places is a batch item and not a /jobs endpoint

Where. `PLACES` in `src/http/server.rs`.

/places is offered as a batch item in QUERY /places.
A job is a file of addresses or points too long for one request, and one batch already holds a saved-place list, ids and names alike.

Rejected.

- **Add /places as a /jobs endpoint.** Jobs are for files too long for one request, and a batch already covers a saved-place list.

### A kind-of-place query means the nearest ones but a nearby brand still answers

Where. `nearest_of_category` in `src/http/server.rs`.

In `/places`, a query that only names a kind of place, such as pharmacy or apotheek, returns the nearest of that kind whatever their names.
A place near the caller named as typed, such as Subway, still answers, so a brand that is also a category word keeps its meaning.
What else matched fills the rest.
A stated place may narrow the kind, as in "restaurant vlissingen", and the kind named comes before the wider group it belongs to, so a hotel precedes a camp site.
Among places of one name equally important and equally known abroad, the kind is looked for around the largest, as `/geocode` ranks them, so a city leads a hamlet that shares its name.
Being known abroad comes before size, because a mistyped kind is only read in a town that is known abroad or near the caller.
A kind is read by forgiving a typo only when no record in the list has the text as its whole name and place, in either order, so "Parklaan, Haarlem" and "Haarlem Parklaan" are the street and not a car park.
A place of interest that only contains the typed name yields to a street or town whose whole name leads the typed text.
When such a street or town already leads the list, or the list explains the text, only places whose whole name is typed are looked up.
In the town lookup order, a nearby town comes first, then one known abroad such as new york, then a nearby POI, since pike place is the market here and not a street in Auckland.

Rejected.

- **Treat a category word only as a category.** A brand that is also a category word would lose its meaning.

Evidence.

Subway, pharmacy, apotheek, pike place versus a street in Auckland.

### A kind of place is its category and the tags that set it apart

Where. `Kind` in `src/categories.rs`, `kind_tags` in `catalog/catalog.py` and `src/builder/osm/poi.rs`, `KIND_FIELD` in `src/pack/text_index.rs`, `of_kinds` in `src/search/mod.rs` and `poi_is_of` in `src/pack/record_store.rs`.

The catalog holds 987 presets in 672 categories, and 376 of the presets share 61 categories.
Thai restaurant is `amenity=restaurant` with `cuisine=thai`, mosque is `amenity=place_of_worship` with `religion=muslim`, and tennis court is `leisure=pitch` with `sport=tennis`.
The build keeps on each place every tag that some preset states or some word asks for, as `diet:vegan=yes`, and any value of a key that sets presets apart, so `cuisine=lebanese` is kept although no preset names it.
A search for a kind asks for the category and all of its tags, in one exact index field.
A place matches by any of its tags, so a station mapped as `public_transport=station` and `railway=station` is of both kinds.
A preset inside a wider one asked for with it adds nothing, so food still means every restaurant.
A place that states no cuisine is not offered as one: its name still finds it.
When a map object and an imported place are one, the import adds only keys the object leaves unsaid.

Rejected.

- **Search by category alone and drop the tags.** Thai restaurant answered the nearest restaurant of any kitchen, mosque and synagogue answered churches, and tennis court answered a putting green.
- **Add the tag values to the words of a place.** A street, a town or a name that holds the word thai or christian would match a kind.
- **Fill a short answer with places that state no tag.** The caller cannot tell them from the ones that match.

Evidence.

Washington, DC, asked from its centre. Of named restaurants 86% state a cuisine there, 69% in Vermont, 64% in Luxembourg and 55% in a Dutch sample; of places of worship 99% state a religion.
A test builds one place of each kind in the catalog and checks that each kind finds every place with its tags and no other.

### A dish, a product or an errand asks for the kinds of place that have it

Where. `wanted` in `src/categories.rs`, `nearest_of_category` in `src/http/server.rs`, `catalog/sought.tsv`, `map_words` in `catalog/catalog.py` and `[sought.never]` in `catalog/curation.toml`.

People search for ramen, banh mi or a haircut, and no map names a kind of place that way.
`sought.tsv` says in each language which kinds have the thing, in steps: every place of one step answers before the next step.
Ramen is `cuisine=ramen`, then `cuisine=japanese`, each nearest first.
Every phrase in it was typed by people: at least three searches of POISS, a published set of real searches, hold it, and at least a fifth of what answered them is of the kinds the line names.
The other words for a kind are those map makers wrote for it, in the iD tagging schema and in Organic Maps, in 95 languages.
POISS is in seven languages. In every other one a dish or a kitchen has the name Organic Maps gives it, such as 寿司 or Шаурма, with the steps that real searches gave the same dish.
Those that people type for something else are left out by `[sought.never]`: beverages is no search for a drinks shop.
A plural asks for what its singular asks for: bakeries, Museen and hôpitaux are bakery, Museum and hôpital.
How plurals end is learned from the word forms of Wikidata, language by language, and only the endings of the languages said there are read.
Turkish has too few word forms there, so its two endings come from a grammar.
Letters that start a longer listed word are no plural, since that word is being typed.
A phrase that names a shop or a maker asks for it before a kitchen that has the thing: asian grocery is a supermarket and winery a winery.
A place nearby with the thing in its name stands in the first step when its category is one asked for, or when it sells food and a dish is asked for.
So Lingerie Lucia, mapped as a clothes shop and no more, answers lingerie before a shop tagged for it in the next town.
A word that is a kind's own name asks for that kind first where the list agrees: art gallery is a gallery, then a museum.
A word for a whole group, such as sport, asks for the group only when it says nothing closer, so swimming pool does not end in gyms.
The steps hold within 5 km, the reach of a town, and then beyond it, so a museum next door comes before a gallery 30 km away.
A word can be two things: the sense told of the caller's country answers alone, then those of the languages said there.
A word of no language said there still finds its places but does not lead, as with every kind word.
The words split no names and correct no typing: only a whole query, or one with a place beside it, is looked up.

Rejected.

- **Write the list by hand.** 65,014 phrases written for og were in it, such as i need to pee. No real search in POISS begins with i need or i want. The 2,738 met three times or more were kept and the others are gone. That test only judged phrases already written, so camping site, in 171 real searches, was missing: 21 lines that people type often were added and passed the same test.
- **Show the kinds in one list, nearest first.** The nearest sandwich shop stood before every Vietnamese restaurant for banh mi, though the answers POISS holds for it are the restaurant 74% of the time and the shop 10%.
- **Fill up with plain restaurants when few places state the cuisine.** Jollof rice answered with every kitchen in town.
- **Take every term of the presets.** Coffee is a term of restaurant. A term counts only where it is given to one kind and holds a name of it, as public toilet does.
- **Read a phrase with one letter more as the phrase.** It read restrooms, and neither bakeries nor Museen nor hôpitaux, and in Persian no plural at all.
- **Read the endings of every language everywhere.** Piccoli Trattoria in New York would be a mountain, from picco.
- **List the plurals beside the singulars.** They are missing for most words in most languages, and the list would hold each word twice.

Evidence.

Shares are from POISS, 309,386 searches of points of interest in 7 languages (Maritan et al., EMNLP 2026).
Half of its searches ask for a kind of place and half name one, so both have to work.
Of the 739,026 different names of places on the maps of 19 cities, 273 are read as a plural of a phrase that is listed only in its singular, and of 216,725 street names 30 are.
Most are signs such as Law Offices and Avocats. The others, such as the shops Coles and the district Barnes, are kept in front by the rule for names below.

### What people go to whichever one it is needs no name

Where. `[places.nameless]` in `catalog/curation.toml`, `name_and_category` in `src/builder/osm/poi.rs`, `kind_as_name` and `name_in` in `src/pack/mod.rs`, and `named_pois` in `src/reverse.rs`.

Nobody looks for a toilet, a cash machine or a playground by its name, and most have none, so og held none of them and a search for one found nothing.
The kinds people ask for by kind alone, wanting the nearest, are kept without a name when everyone may use them: `access` is absent, `yes`, `public`, `permissive` or `designated`.
The scan passes over an object by its raw tags before it reads it, so that first look knows these kinds too, and a test holds it to every preset: what is a place is never passed over.
Such a place is called by its kind, in the language of its country or the one asked for, and the Pack stores nothing for it.
A name on street furniture says what it is, as in WC 3, so it is still not kept: a toilet is found by kind only.
Two such places are never taken for one, since nothing but the kind tells them apart.
`/reverse` answers with named places only, for a point is not said by the toilet next to it.

Rejected.

- **Keep every object without a name.** Benches, bins and private pools are most of them, and a restaurant without a name is often one nobody finished mapping.
- **Keep car parks without a name.** They would be most of the new records (5,813 in Washington), and the map seldom says who may use them.
- **Write the kind into the name while building.** A search for a street named Playground would match hundreds of them, and the name could be in one language only.

Evidence.

Of the places on the map that everyone may use, 131 of 140 toilets, 181 of 186 water taps and 419 of 468 playgrounds have no name in Washington, and 363 of 366, 148 of 153 and 1,417 of 1,500 in Luxembourg.
Keeping them takes the Luxembourg Pack from 210,714 to 217,852 records and from 16,282,981 to 16,831,580 bytes, 3.4% more, and the Washington Pack from 169,035 to 171,138 records and from 11,397,195 to 11,615,821 bytes, 1.9% more.
The Dutch Pack goes from 10,585,491 to 10,655,612 records and from 261,853,963 to 267,805,447 bytes, 2.3% more, in the same time.

### A list of a kind holds the nearest places of it

Where. `nearest_hits` in `src/search/near.rs` and `of_kinds` in `src/search/mod.rs`.

Restaurant asked for in a town means the ones closest to the caller, in order, and a list that leaves one out cannot be told from one that does not.
Every place of the kind within reach is measured from the columns of the text index, and records are read from the nearest outward until none left can be closer than those found.
The 5 km of a town are looked through first, so a kind with thousands of places in a big city does not read the country around it.
What a place is called and how well it is known say nothing here.

Rejected.

- **Rank them as text answers are ranked, in bands of distance.** All places within a band were equal there, so the words of the name chose which of them were kept: restaurant left out one 136 m away for one 488 m away.
- **Read a longer list and sort it.** It moves the fault to kinds with more places than the list.

Evidence.

Luxembourg, asked at 20 points: of the 5 nearest pharmacies the list held 58%, of the 5 nearest toilets 54%.
All of the 5, 10, 20 and 40 nearest are held now, for toilets, restaurants, playgrounds and pharmacies.
A test places kinds of 12 to 900 places at random, named by the kind, by anything else or not at all, and compares every list with the distances measured one by one.

### Words that say how or near me are read past, once, before anything is looked for

Where. `as_meant` and `request_and_where` in `src/http/server.rs`, `plainer` in `src/categories.rs`, `catalog/asides.tsv` and `aside_words` in `catalog/catalog.py`.

Nearest airport, starbucks nearby and restaurants open now ask for airport, starbucks and restaurants.
Such words are of three sorts: `how` the place should be, that it is `here`, and what is asked `about` a place, such as reviews and opening hours.
Each comes from a source: three or more searches of POISS begin or end with it, or it is what Organic Maps writes for near me, opening hours, phone, address or website in one of its languages.
A word is `about` when two in five of the searches that hold it name one place.
It counts only where its language is said, since avis is French for reviews and rents cars in Washington.
A name leads beside such a word, as in bridges restaurant menu, and a kind is still a kind beside it.
They are taken from the ends of a search one at a time, the last first, until what is left is a listed word or the start of the name or the brand of a place nearby, or nothing more can go.
What is left is then answered as if it had been typed, by names, kinds and areas alike, so there is one path and the words change nothing.
It keeps the signs it was typed with, so h&r block near me is the chain H&R Block.
When nothing nearby is found that way, the place whose whole name or brand is what is left answers, however far it is: closest ikea is the nearest IKEA, even in another town.
A search is left as typed when it names something as it stands: Best Buy, a street and its number, a name or a street nearby that starts so, or a town, as Best is in the Netherlands.
Such a word is read past while it is being typed too: pizza near m is pizza near me with two letters to go, so the list stays the same at every letter.
It is taken for one only at the very end of a search, when what is before it is a listed word or no name holds all that was typed, and not when a listed phrase starts so, since car w may become car wash.
A joining word goes only when no word that says how is left, since it may belong to a name: a joins in Spanish and is the end of C&A.
One that opens a search may be the start of a name, so it is read past only beside a word that says how, or when nothing is found with it, since de is the start of many Dutch names.

A person who says the place is here has said where, so a word that is no brand and no town within reach describes the kind: choice hotels near me lists the hotels here.
The phrase is read whole first, and by its longest part only when that says no kind.
Without near me the same search gets no answer when the Pack holds no such town.

What is exactly the name of a street nearby, or any name in any language of an area known from there, is that name: italie is Italy in French, and not a search for Italian food.
A text no list holds, nor begins a listed phrase, is an area before it is a guess when an area known from there starts with it or is a typo from it: sheffeild is Sheffield.
Only the names told in the languages spoken there count for that, so statin is a station in Ohio and not the start of Stati Uniti.
An area is known from there when it is near, when it is a country, or when it is read about enough for its distance, by the same bands that rank places.
A Pack built without page views takes a linked city for known everywhere, and no town.

A listed word asks for the kind, unless a town or anything wider has it as its own name, or as its name in a language spoken there.
It leads, and the places of the kind follow, when it is near, is a country, or is in the person's own country and known up to 5,000 km away.
So Tours leads in France although tours is listed for travel agencies, and so do Essen and Zug at home.
Known from there in any other way it is the third row, so Bar in Montenegro is found and does not come before the bars of Vienna.
The line falls in a gap: of the towns that share a name with a listed word, Frankfurt, Münster, Essen, Tours, Fortaleza and Zug have an importance of 139 or more, and Spa, Bar, Temple, Marina and Casino one of 134 or less.
The same towns are the place in hotel tours, which is a hotel in Tours and not a hotel that sells tours.
A village of such a name comes after the kind, since who types hospital hardly means the village Hospital.
The Pack keeps for every area the size of the settlement OpenStreetMap maps for it, in the section `town_ranks`, because its admin level does not tell: level 8 is a city in one place and a commune of 300 people in another.
An area without such a settlement is taken for no town.
All of these areas are looked up by their name and not taken from the list found nearby, since a Rue de Tours around the corner must not hide the city.

A number at the start of a name is part of it when no house nearby answers to it, so 7-eleven is found while it is typed.
A text of one or two letters, or two single ones as in H&M, finds only what is called exactly that, and does so beside near me and beside a kind too.
A kind word of a language not spoken there yields to the table when that is sure of another kind: glass is Swedish for ice cream, and says nothing of it in Washington.
A kind word of a language not spoken there stands behind the places nearby whose names start with it: porto is a harbour in Italian, and Porto Marina a restaurant in Eindhoven.

Rejected.

- **Write the words by hand.** Of 561 such words written for 7 languages, 233 were met in three real searches, and those for 50 more languages could not be checked at all.
- **Strip the words where a kind is looked up only.** Names were searched with near me still in them: of 100 chains in Washington, 22 came first when asked for near me.
- **Read near me as an area.** ME was taken for the initials of one, which found the chain by chance, and a chain beside nearest or open now found nothing.
- **Look for a place of that name first and read past the words after.** Some shop starts with best, top or open in every city, and restaurants were listed around it.
- **Take whole words only as a name.** While a street is typed its last word is half there, and of 439 half-typed Dutch names and streets 15 fewer were answered right.
- **Drop an unknown word whether or not the person says it is here.** Pharmacy beside a town that is not known would list the pharmacies around the caller.

Evidence.

Of 309,386 real searches, near me ends 19,522, nearby 11,431 and in der Nähe 5,954.
The 100 chains with the most places on each map were asked for in seven ways: the name alone, with near me, nearest, open now or best and nearby around it, and with the word for their kind.
The first answer was a place of the chain in 212 of 632 searches in Washington before and in all 632 now, in 147 and 580 of 602 in Luxembourg, and in 130 and 574 of 584 in Amsterdam.

### A place that is named comes before the places of a kind

Where. `Typed::is_the_name_of`, `of_a_place_named`, `is_signed_as` and `nearest_branch_first` in `src/http/server.rs`.

Falafel Inc restaurant names one restaurant, and a list of the nearest restaurants is no answer to it.
Half of the real searches name a place, so no search for a kind may push one down.
The rule is in one place and looks at the words that were typed: a place leads when each of them is a word of its name or its brand, a typo of one, or a word of where it stands, as in walmart boothwyn.
It holds for a place close by with no word more in its name than was typed, and for one further off when the words of its name alone surely ask for no kind.
The last word may be unfinished, so the place leads while it is typed too.
A word may be two of the name's written as one, so mcdonalds is McDonald's and mcdonalds in alphen aan den rijn lists its branches there.
Beside a word for a kind, a place wholly called the rest leads whatever it is mapped as, and one called so in part only when it is of that kind.
Two things make it the place to look around instead: a word such as near between the two, or a place close by of that name that Wikidata knows and that is neither a chain nor of that kind.
Each alone is enough, since a bus stop, a ticket shop and a bicycle dock carry the name of a landmark that Wikidata knows.
So hotel near union station and hotel union station list the hotels around the station, and restaurant near quillmart the restaurants around the nearest Quillmart.
The search box lists names, so there the station itself is the suggestion, and the search beside it is for the hotels around it.
A word such as near does not say which side of it the place stands on, since languages differ, so a chain is looked for beside a town or a place Wikidata knows first, and beside any other only when that finds nothing.
So cass art in farringdon is the art shop there and not the station beside the shop.
It is looked for in the index among the places of that kind only, so the station Legazpi is found although a neighbourhood, a café and six stops have the same name, and it stays before the stations that lie inside that neighbourhood.
The other branches of its brand follow it, so oficina caixabank lists the banks after the office.
So shell gas station lists the Shells before the other stations, and walmart pharmacy near me lists the Walmarts, which are mapped as supermarkets.
One ordinary word is no such name unless it is a chain or a place of the kind: public swimming pools does not list the car parks called Public.
A name that is a kind word itself counts there only when it is a brand or Wikidata knows the place.
A name that is a kind word too is the name when no place nearby is both kinds: courtyard hotel is the chain Courtyard, and pizza restaurant is no search for &pizza.
A kind that is only a guess never comes before what is found by name in the town that was typed: maastricht orangerie is Hotel d'Orangerie, though orangerie alone is read as a bakery.
A word that stands in no listed phrase is a name, so beside a listed kind it leads at any distance to a place of that kind with every word in its name, as ziekenhuis bethesda does.
A word is no misspelt kind while its letters open the name of a place nearby, since that name is being typed.
It is taken for a misspelt word only of a language said there: piccoli is no picco in New York.
Beside near me, a word the table is unsure of is the name of a place nearby when it is one but for a typo, as armoury is the 69th Regiment Armory.
A place nearby whose name holds every word typed, the last one perhaps unfinished, comes before any guess: comptoir gé is Le Comptoir général and no jeweller.
A guess, from the spelling or from the letters, hides no place called just that but for the words that only join, at any distance: boerenschuur is De Boerenschuur and no boat rental.
It hides no street or address either when the street has no word more than was typed and where it stands says the rest: weegbree, huizen is a street of Huizen and no search for weight loss.
A place called what was typed beside a town leads only when it says as many of the typed words as what was found by name does: venuslaan, eindhoven is that street of Eindhoven and not the Venuslaan of Helmond.
When a street or an address holds every word of its own street and the rest of what was typed, no chain is looked for beside a town at all: rue de clervaux, luxembourg read every place around with rue de in its address, which took three times as long and changed the first answer of none of 4,000 texts.
When that place is of a kind that was guessed, the two readings agree and the nearest of the kind are listed, so koffiebar lists the cafes nearby and not those with the word in their name.
A listed phrase hides no chain nearby called just that, even one of the kind: hair cuttery is Hair Cuttery and then the other hairdressers.
A plural that no list holds is only read by its ending, so it hides no place nearby of another kind called just that: duomi is the restaurant Duomi and then the churches, barnes the district of London and no barn, while supermercados lists the nearest and not the one with that sign.
Beside a listed kind, a word in no phrase is looked up alone, so restaurant twintig is the restaurant Twintig.
Beside another word, one that is only a misspelt kind is a town when a town is spelt just so: restaurant capellen lists the restaurants of Capellen, though Kapellen are chapels.
The word for and is read as the sign & only when no area is called what was typed, so berkel en rodenrijs is the town and not a petrol station there.
Of the places that lead, the one that leaves the fewest typed words unsaid comes first, then those within 5 km, then the one whose name holds the most of them, then the one with the fewest words more in its name.

A stop, an entrance or a bicycle dock often carries the name of the place it serves.
It comes after that place when the two are within 500 m, and when either its name holds the whole name of the place or Wikidata knows the place and its name holds every word of the stop's.

The places of a chain stand nearest first, since they differ in nothing else.
They keep their order when the search says where, as in lidl barendrecht.

A chain is a name and not a kind, so `sought.tsv` holds none: walgreens lists the shops of that name and not every pharmacy.
Post offices, networks of cash machines and words with a second sense stay in it.

Not solved.
A chain beside a town that is on no map of the server should list nothing, and costco in atlanta asked in Washington does so, but mcdonald's in london lists the branches nearby and mcdonald's in chicago other fast food.
Before, all three listed nothing. A server that holds the world finds the town.
A chain called the rest leads whatever it sells, so orange restaurants lists the phone shops of Orange in Luxembourg.
A part of a town that is not found as an area is not one: vondelgym amsterdam zuid lists other gyms before VondelGym.
A little known town far from the caller is not seen when its name is also a misspelt kind: restaurant huissen asked in Amsterdam lists restaurants there, though asked in Arnhem it lists those of Huissen.

Rejected.

- **Let the table of letter runs say whether a text names a place.** It is sure that kasteel loevestein asks for a castle, and the castles nearest to the caller stood before Loevestein.
- **Put any place with one of the words first.** Best restaurants would be the shop called Best.
- **Rank the branches of a chain by how well each is known.** In 359 real searches for a chain the nearest branch was the best answer for 71% and the second nearest for 17%.

Evidence.

POISS says of each search where it was asked, whether it names a place or asks for a kind, and which places answer it.
Its searches in and around Washington and up to 2,000 of each sort from the Netherlands were asked at those spots.
An answer is right when it has the name of one that POISS holds and lies within 1 km of it.
Many of its places are on no map of og's, which holds OpenStreetMap only, so the share that can be right is far below all.
Won and lost count the searches whose first answer only one of the two versions has right.

| Searches | Right first before | now | Right in five before | now | Won | Lost |
|---|---|---|---|---|---|---|
| 303 that name a place, Washington | 25% | 49% | 28% | 54% | 85 | 11 |
| the same, two letters to go | 17% | 48% | 18% | 52% | 102 | 7 |
| the same, half typed | 41% | 48% | 45% | 52% | 26 | 5 |
| 2,000 that name a place, Netherlands | 28% | 35% | 33% | 44% | 196 | 73 |
| 1,000 of them, two letters to go | 20% | 30% | 24% | 38% | 126 | 27 |
| 1,000 of them, half typed | 26% | 28% | 32% | 36% | 41 | 11 |
| 569 that ask for a kind, Washington | 9% | 25% | 14% | 47% | 111 | 17 |
| 2,000 that ask for a kind, Netherlands | 20% | 25% | 34% | 48% | 239 | 142 |

Before is the commit before this one, which already lists what is called as typed first.
In 41 of the 73 lost searches of the Netherlands the first answer before was only a town or district named in the text, which counts as right when the place asked for has that name in its own and lies within 1 km.
Of 2,000 more searches from the Netherlands that name a place 197 were won and 78 lost.

An earlier version of these rules was tried on 1,951 searches whose answers had not been read: against the version without searches for a kind 212 were won and 27 lost.
The 27 were read after that, and two of them, boerenschuur and restaurant twintig, led to the rule that a guess hides no place called just so.
The searches that ask for a kind were nearly all taught to the table of letter runs too, so for them these numbers say more of the rules than of the table.

1,500 names of places, streets and towns on each map were typed too.
Typed whole, 1,403 come first in Washington against 1,380 before, and 1,385 in and around Luxembourg against 1,384.
Typed by half, 876 come first against 873, and 732 against 750. The loss is one of kinds that begin a name: burger lists what sells burgers before Burger King.

Before the rule was made, searches for a kind already worked and cost 16 of the 303 searches that name a place in Washington.
A test puts places with made-up names behind eight nearer ones of their kind, for five kinds, and asks for each in six ways: each comes first.

### A rule for searches is judged in cities all over the world

Where. No code: this is how the rules about searches above and below are judged.

A rule that is right in one country can be wrong in the next, and a fault shows only where its language is spoken: no plural was read in Persian until Tehran was asked.
The cities are chosen from two counts and not by hand: the countries that load the most tiles of openstreetmap.org, and the cities with the most searches in POISS.
They are New York, Toronto, London, Paris, Madrid, Berlin, Mexico City, Rio de Janeiro, Turin, Istanbul, Tokyo, Delhi, Jakarta, Warsaw, Tehran, Moscow, Kyiv, Buenos Aires and Stockholm.
Each is asked in three ways.
Where POISS has searches, those of its test part, which nothing here was taught or listed from, at the spots where they were made.
Everywhere, 300 names of places, 100 of streets and up to 50 of towns taken at random from the map of the city, whole and half typed, since a rule for kinds may cost them nothing.
Everywhere but Jakarta, the phrases the wiki of OpenStreetMap lists for each kind in the city's language. They are share-alike, so they are only asked here and never copied into the catalog.
The answers of New York, Paris, Madrid, Berlin, Istanbul and Tokyo may be read while a rule is made. Of the other thirteen only the totals are, but for the plurals of Tehran and the names Stepney in London and Miranda in Buenos Aires.

Rejected.

- **Judge on the maps at hand.** Washington, Luxembourg and the Netherlands speak a handful of languages, all in the Latin script.
- **Judge on any search of POISS.** 85% of those in these cities are in its training part, which the word list and the table come from. The scores came out about the same as on the test part, but nobody could have known.

Evidence.

Before is the commit before this one. Won and lost count the searches whose first answer only one of the two has right.

| Asked | How many | Right first before | now | Right in five before | now | Won | Lost |
|---|---|---|---|---|---|---|---|
| Real searches that name a place, 9 cities | 2,629 | 30% | 54% | 36% | 63% | 717 | 74 |
| the same, two letters to go | 2,629 | 22% | 45% | 26% | 54% | 655 | 50 |
| the same, half typed | 2,629 | 34% | 37% | 43% | 48% | 133 | 44 |
| Real searches that ask for a kind, 9 cities | 2,436 | 11% | 25% | 19% | 50% | 463 | 115 |
| Phrases of the wiki, 18 cities | 5,429 | 52% | 72% | 58% | 78% | 1,308 | 241 |
| Names of places, 19 cities | 5,700 | 82% | 83% | 84% | 85% | 42 | 23 |
| the same, half typed | 5,700 | 44% | 44% | 61% | 60% | 21 | 25 |
| Names of streets, 19 cities | 1,900 | 93% | 93% | 97% | 97% | 3 | 0 |
| Names of towns and districts, 19 cities | 926 | 90% | 90% | 95% | 95% | 2 | 4 |

In the thirteen cities whose answers were not read the gains are the same: 28% to 55% of 1,509 searches that name a place, and 52% to 71% of 3,590 phrases.
A search may be right and count as wrong, as when a nearer branch of the chain leads than the one POISS holds, or when the place is on no map of OpenStreetMap.
Outside the 12 countries of POISS no public set of real searches was found, so there only names and phrases are asked.

All of it costs time and size.
Real searches, one at a time, take 10.3 ms at the median in Washington against 6.7 ms before, and 16.4 ms against 10.0 ms in the Netherlands. One in 20 takes more than 23 ms against 12 ms, and 37 ms against 20 ms.
Under load a server answers about half as many searches typed into the box: 773 a second against 1,799 in Luxembourg and 639 against 1,089 in the Netherlands, on four cores.
The program is 40,353,632 bytes against 36,738,016, which is 9.8% more.

### A phrase no list holds is read by a small table of letter runs

Where. `src/asks.rs`, `splits` and `both` in `src/categories.rs`, `request_and_where` in `src/http/server.rs` and `catalog/asks/README.md`.

People type replace watch battery nearby, tailoring services and axe throwing venue.
Of 20,000 real searches for a kind of place, 28% are a listed phrase once the words that say how are read past, 44% hold one beside other words, and 28% hold none at either end.
A listed word beside a place still answers first.
Else, where no word is listed, the letters of the text are read.
Every run of one to five letters and every two words side by side has a short vector, their mean goes through one linear layer, and an answer is a kind or a name of somewhere, each with its share.

The shares say how far to go.
A text surely asks for a kind when all kinds together have 77% of the shares and the likeliest a tenth: at that bar at most 2% of the towns and streets it was not taught are taken for a kind, and the bar is set by that.
Without the tenth, sheffeild was surely a kind while no kind had more than a fortieth.
It answers from a tenth on where nothing by that name is found, and those behind it that have a tenth too fill the list after it.
Below that it is right for one search in four and most texts are names, so no place is shown for it.
Where the text is split into what and where, the what must be surely a kind, as must the whole when it overrules a listed word: veterinary hospital asks for a vet, though hospital is listed.
Two listed words side by side ask for places that are both: pizza restaurants are restaurants with pizza, and vegan cafe is a cafe for vegans and no other cafe.
When nothing nearby is both, the letters of the whole text say which kind is meant, so bakery bread is a bakery.

The text is split where one side has at most four words, the longest place first, and the first split whose what is surely a kind and whose where is a known place answers there.
So a text has at most sixteen splits however long it is, and nothing is lost up to nine words.
A text that seems to name a place that is not known gets no answer, since one near the caller would be wrong.
It is taught on published sources only: real searches of POISS, the words map makers wrote for each kind, and the names of towns and streets as texts that ask for none.
One or two letters are never read, since they hold too little: Q8, a petrol station, was read as a doctor.
What stands after a word such as in is taken for a place, unless its letters are surely a kind, as in rent a canoe.
A word that ends a longer one of these, as de ends cerca de and a ends vicino a, only joins and says nothing of a place.
So magasin de fleurs is a florist, and hôtels à lyon answers when Lyon is a town on the map.
Of 6,426 real searches with de, 8% had a town behind it, against 36% to 63% with in, en and em.
A place is looked up as it was typed, and then with one joining word less at a time, since de joins in Spanish and is part of a name in Dutch: de pijp restaurant asks for the restaurants of De Pijp.
A word beside a kind that no joining word binds to it is a place only when it is a town, an area, a place that Wikidata knows or a street near the caller: study cafes are not the cafes around a company called Study.
A town counts when it is spelt just so, whether or not any source tells how well it is known, since most towns of the world have no such source.
It is looked for near the caller, and further off only when it is well known. A search that does not say where the caller is takes the best known of that name, and so does one that finds nothing at all from where the caller is.
Its name is looked up the way the index holds it, with the short forms of streets written out: without that no supermarket was found in Bury St Edmunds, whose St the index holds as street, nor in Ter Apel.
A street counts by its first words, whole, and its house nearest to the caller is where the list starts.
Someone inside a town or an area that is named is asked for what is around them, but the bounds of a street hold much that is far from it, so nobody counts as inside a street.
Of 3,692 real searches with in, what followed was a town, a district or a postcode in nearly all; the others were mostly de buurt and meiner Nähe, which are read past.
None of this is asked while a place found by name holds every word typed.

Rejected.

- **Answer only when a kind is nearly certain.** The bar that kept names out (99.8%) kept out most searches too: in Washington 24% of real searches got no answer at all. Names are kept apart by looking them up, not by the bar.
- **Show every kind with half the share of the best in one list, nearest first.** The second kind stood before the first whenever one was closer: a garage before the shop for car parts.
- **Put a narrower kind before a wider one that has a larger share.** Restaurants beside an unknown word became French ones, with no more searches right.
- **Leave the words that say how to the table.** Taught as an answer of their own and beside listed words, they still left it unsure of 9 in 10 such texts. They are few and closed, so a list says them better.
- **A larger model in the server.** Sentence models of 118 to 128 million weights were right on 60.8% and 62.3% of errands written for the trial, where the table was right on 59.3%, and on no more of the things people look for. They need a runtime of their own, in a program of 49 MB.
- **Teach it on searches written for og.** People type dentist near me and never my tooth hurts. Without them it is right on 77.2% of the real searches kept out, where it was right on 78.5% with them, and nothing in it is made up.
- **Count the words of the map makers eight times.** It was sure of 73% of the real searches where it is sure of 80%.
- **A table of half as many runs again, taught longer.** It is 4 MB and right on 0 to 1 point more searches.
- **Ask the table whether what is left is a place.** Real searches put famous towns beside kinds so often that it calls Paris a French restaurant and gives Barcelona a 2% chance of being a town.
- **Teach it every town of a thousand people.** With 93,000 more names from GeoNames it knew 75% of the German and French towns that stood beside a kind and on no map of ours, where it now knows 23%. It also took a word of 7% to 9% of the other searches for a town, and was right on 1 point fewer. Where the Pack holds the world a town is found by its name, so only maps of one country would gain.
- **Look the names of towns up in a list.** Buy, Tire, Date and Toast are towns: such a list silenced 7% to 11% of searches that name none.
- **Teach it on real searches alone.** Every town in them stands beside a kind, so chicago was surely pizza and leeds a florist. Names of towns are an answer of their own.
- **Numbers of a whole byte.** For the same size, twice the runs at seven steps a number answered more searches right than half the runs at 255.

Evidence.

All texts here were kept out of what the table was taught.
Of 3,178 real searches for a kind of place it is sure of 79.9%, and the kind it finds likeliest is among the answers POISS holds for 77.2%.
Of 4,000 names of towns and 4,000 of streets it takes 2.1% and 1.9% for a kind.

What it costs: a search that names a town the Pack does not hold got no answer for 93% of 54 such searches in Washington and 96% of 114 in Luxembourg, and gets one near the caller for 67% and 44% of them now.

### A word for and is the sign & where a name has it

Where. `with_the_sign` in `src/http/server.rs`, `is_and` in `src/categories.rs`, and `and_words` in `catalog/catalog.py`.

People type barnes and noble, and the sign over the door says Barnes & Noble, which a search for every typed word does not find.
The word is the one Unicode CLDR joins two things with in each of 142 languages.
Where a word for and in a language said there stands between two words, and a place is called by those two with an & or a + between them, the word is read as the sign.
The place has to exist, so nothing else changes: bed and breakfast stays a kind, and so does a street called Oak and Elm.
A listed phrase with such a word is known without it too, so bed & breakfast is bed and breakfast.

Rejected.

- **Leave the word out of every search.** The names that spell it, as Arts and Crafts Center does, would lose it, and a name with it and one without it would be the same.
- **Write the word into the index beside the sign.** It would have to be written in every language said there, for every such name.

Evidence.

200 places in Washington with the sign in their name, each typed with and: the first answer was the place for none of them before and for 196 now.

### A name beside an area is the nearest place of that name to it

Where. `of_a_name` and `request_and_where` in `src/http/server.rs`, and `place_point` in `src/search/place_search.rs`.

People type a chain and where it should be, as in lidl barendrecht or h&m naaldwijk.
The text is split at every word, and where one side is the whole name or brand of places nearby and the other a town or an area, those places answer, the nearest to the area first, in it or not.
Nothing else fills the list, since the person named what they want.
The chain goes before a listed word in its name, so a Burger King in some town is no search for burgers, but not before a listed word that is all of it.
Places that answer the search stand before those that only share a word with it, and those inside the area before those beside it: Georgetown has no TD Bank, and the nearest one leads before the banks that Georgetown has.
An area the caller stands in says nothing of where in it, so a chain beside Washington, asked for there, starts from the caller and not from the middle of the city.
When the other side is no area on the map, the chain nearest to the caller answers if it is of a kind the whole text asks for.

Rejected.

- **Ask for a place of that name inside the area only.** Most areas have no outline and the chain is often one street outside: 70 of 180 such searches were answered.
- **Leave it to the kinds.** The table knows that starbucks is a cafe, and every cafe in Georgetown stood before it.

Evidence.

60 brands of each map, each beside three of eight areas, none of them used while the rule was made: the first answer was a place of the brand for 11 of 180 in Washington and 15 of 180 in Luxembourg before, and for 158 and 175 now.
Most of those missed in Washington name Arlington, which lies outside that map.

### The search box lists names, and offers a kind of place or a chain as a search to pick

Where. `Lists`, `AskedKinds` and `searches` in `src/http/server.rs`, `src/http/chains.rs`, `becoming` and `in_words` in `src/categories.rs` and `Search` in `src/response.rs`.

A box has room for about five rows, and the letters of a street often spell a kind of place first: Kerkstraat begins with the Dutch word for a church.
So `/autocomplete` lists only what is called what is typed, and no place stands there for its kind alone.
The kinds come beside the places as `searches`, texts to pick, and `/places` lists the places of the one that is picked.
No kind of place can push out an address, a street, a town or a named place, whatever the words are, because the two are never in one list.

The first text is what was typed, when that asks for a kind as it stands: hotels, pharmacy near me or restaurant leiden.
Letters that no list holds as they are, such as kerks, are not offered while a street that begins with them is being typed, and the kind they may mean goes by its own name.
Then come the listed phrases that start with what is typed, in the languages said there.
The likeliest is the one whose kinds the table gives the largest share, divided by three and the letters still missing, so a common search leads and a short one wins among equals.
The table is taught on beginnings too, each with the answers of all it may become, so it reads those no list holds.
One of these is offered, the first that finds a place, because pharmacist under pharmacy is the same list twice.
When there is none, og guesses, and then the two likeliest kinds are offered, in the first language of `lang` that names them, else in one spoken there.
A text that is answered with a house number is an address, so it offers none: the letters of 100 queen are no search for a bar.
A search that would find nothing within reach is not offered, and beside a town only the typed text is, since a longer phrase would lose the town.
Without a location they are what og can say about banh mi: a person picks one, and the application asks where they are.

`/places` lists the kinds as before, reads the languages in `lang`, and still puts a place called what was typed before the others.

A chain is offered in the same way, with the `type` `chain`, so that a client can say see locations.
It is the first chain among the listed places whose name begins as typed, and it needs two branches within 50 km.
The name is that of the brand, or a name in another language of a branch that is called as its brand is.
`/places` answers that name with the branches nearest first, and other places that hold the words come after them.
Branches share the Wikidata item of the brand, or its name where one of them states no item.
A place without a brand is a branch when its name and category are those of the nearest branch, because mappers leave the brand out.
A town of the same name stays before the branches.
The branches stay in the box below the row, because many people want the nearest one and see it at once.
No guess at a kind is offered beside a chain, and neither is a kind with the name of the chain, since `/places` answers one text in one way.

HERE answers in the same way: its autosuggest returns a `categoryQuery` or a `chainQuery` beside the places, with the request that lists them.
The HERE endpoints of og take their chains from the same rule.
Google Maps shows Tim Hortons, See locations above four branches.
Google's autocomplete returns a `queryPrediction` apart from a `placePrediction`, with a text to send to its text search.

Rejected.

- **List the nearest places of the kind in the box, before or after the names.** It was built that way first. Typed letter by letter, 9 of 300 Dutch addresses lost their street for a letter or two: kerks listed five churches and spoors five stations. Every rule that tells a name from a kind is wrong for some word in some language, and here a wrong guess hid the address.
- **Keep some rows for names.** The number would be a guess, and a row given to a kind is still taken from an address.
- **Answer the kind of the word nearest in spelling.** birthday c is one letter from birthday, which is a party shop, and not from birthday cake.
- **Mix searches into `features`.** They have no coordinates, and every client that draws the list on a map would break.
- **Call places of one name and category a chain, brand or not.** In Kyiv 108 convenience stores are called Продукти, the word for groceries, and 18 pharmacies Аптека, and none of them is a branch of anything.
- **List every place that has the name of the chain among its names.** A chicken shop in Toronto was a 7-Eleven until lately and still says so in `old_name`, so it stood second among the branches.
- **Take a separate parameter for a chain.** A client would send one kind of row in one way and the other in another, for the few names that are also towns.

Evidence.

1,000 addresses of the national registers of the Netherlands and Luxembourg and of the registers of Vermont and Washington were typed letter by letter, 22,742 texts in all, from 3 km away.
Right is the house of the register, or its street while no number is typed.
Against a version with neither searches for a kind nor the rules for a typed street, 48 texts lead with the right address that did not before, and 4 no longer do.
It is in the first five for 43 more and for 4 fewer.
Five of the six texts that got worse hold an abbreviation, such as `Burg Poswe` for Burgemeester Posweg and `G.W` for G.W. Burgerplein.

The real searches, phrases and names of the 19 cities below were asked too.
A click sends the text of a row to `/places`.

Before is that same version, which had no rows to click, and half means that the first half of the text was typed.
The shares are in percent, and a row counts when its click lists the right place in the first five.

| Typed | Texts | First, before | First, now | In five, before | In five, now | In five or by a row |
| --- | --- | --- | --- | --- | --- | --- |
| Real searches for a kind | 2,436 | 11.1 | 11.9 | 19.5 | 18.5 | 54.3 |
| Half of them | 2,436 | 11.5 | 12.0 | 22.9 | 22.0 | 47.5 |
| Real searches for a name | 2,629 | 29.6 | 54.1 | 35.9 | 61.6 | |
| Half of them | 2,629 | 33.8 | 37.4 | 42.7 | 47.5 | |
| Words for a kind | 5,429 | 52.3 | 24.6 | 57.7 | 32.9 | 80.1 |
| Names of places | 5,700 | 82.5 | 83.4 | 84.4 | 85.2 | |
| Half of them | 5,700 | 43.9 | 44.2 | 60.9 | 61.4 | |
| Names of streets | 1,900 | 93.2 | 97.5 | 97.1 | 98.2 | |
| Half of them | 1,900 | 34.1 | 34.7 | 54.5 | 59.2 | |
| Names of towns | 926 | 90.5 | 90.9 | 95.5 | 95.2 | |
| Half of them | 926 | 37.8 | 38.2 | 59.4 | 59.3 | |

A word for a kind falls in the box on purpose, because its places are behind the row now.
Up to three rows were offered at first, and then the right place was in the box or behind a row for 56.1% of the searches for a kind and 50.5% of their halves.
That is a little more, and it filled the box with rows that list the same places.
A chain was offered for 343 halves of the searches for a name, and its row lists the place that was meant in the first five for 271 of them.

A test takes words for kinds from every part of the list, in all its languages, and puts a street that starts with each next to a place of that kind.
The street is in the box at every letter where a search for addresses alone finds it, the place of the kind never is, and the row offered leads to it.

### What a map shows is where the person is, when no point is given

Where. `middle_of_a_town` in `src/search/mod.rs`, `autocomplete_answer` and `places_answer` in `src/http/server.rs`.

A `bbox` only cut the answers, so pharmacy on a map of one town had no place to be near, and answered with names that hold the word.
The middle of a box now stands in for a missing `focus` when all of the box is within 50 km of it, the reach in which places count as near.
A wider box, such as a country, says nothing about where someone is.
A `focus` always goes first, and no distance is told from a point the caller did not give.
A text that asks for a kind, with no location at all, no longer answers with places whose names are a letter away from it: banh mi found the White House.

### A list of ids is bounded by reading one past the limit

Where. `place_ids` in `src/http/server.rs`.

The ids list takes at most one past the limit, which is enough to refuse it, so a list of a million ids costs no more than one just over the limit.
The limit is the server's batch item limit, so one setting caps lookups whether they come as items or as ids.

Evidence.

A million ids.

### Answers name a place one way, and highlights follow renames

Where. `name_stated_parts`, `move_highlights` and `relabel` in `src/response.rs`.

Each place the source states (town, region, country or a named part of a town) is written as the area of the result's context that it names, so one answer never names a place two ways.
An address tagged Vienna in Wien says Wien, and with lang says what the area does.
Codes such as CA or AT stay as written because a code is the same in every language.
A part that names no area stays as the source wrote it.
A highlight inside a renamed part is dropped, because the typed text matched the local name and not the new one.

Rejected.

- **Leave the source's own spelling of the town in the address.** The answer would name one place two ways, Vienna in the address and Wien in the context.

Evidence.

Vienna tagged in Wien.

### A language renames the street an answer states and nothing else

Where. `localize_street`, `read_street_names` and `relabel_own` in `src/response.rs`, `numbered_street` in `src/record/labels.rs`.

With `lang`, a stored house, a house on an interpolation line, a TIGER or neighbour estimate and a business on a street all go through one function.
It writes the line again from its parts, the number as it stands and then the street in the language asked, so no kind of answer can lose its number to a translated name.
The name, the label, the address lines and `address.street` take the same street, and the number, unit, id, layer, point and areas stay as they were.
A street with no name in the language asked leaves the answer byte for byte as it is without `lang`.
Every rule reads the names the map holds and none names a country, a language or a data source.
A TIGER estimate reads the names of the street its range is on.
Any other answer takes the nearest street within 500 m that goes by the stated name in any language, because a house may be tagged with any of its street's names.
Google's `route` is marked with the language of the name it shows.
In `/autocomplete` without `lang`, a street typed by one of its names in another language is shown by the name typed, as a town already is, so the suggestion shows why it matched.

Not done.

- A house answered without `lang` keeps the street name its own tag states, whichever name was typed.
- A street the map gives no name in the language asked is not transliterated and not machine translated.
- A block or place name standing where the street would (`addr:place`) is not looked up, because it names an area and not a street.

Rejected.

- **Replace an answer's whole name with the name of the record it points to.** An estimate points to its street, so `850 Grant Avenue` became the street alone.
- **A branch for each kind of house.** The kind that was not thought of is the one that breaks.
- **Store the translated street on each house.** Every house on the street would repeat it.

Evidence.

`lang_changes_the_street_of_an_answer_and_nothing_else` writes 24 streets named in ten scripts with random sets of languages, each with one kind of house or business, and compares every forward and reverse answer with and without `lang`.
`every_vendor_names_the_street_in_the_language_and_keeps_the_number` asks Google, Mapbox and HERE the same.

### Basemap is served raw with no guard and shutdown stops jobs first

Where. `build_router` in `src/runtime.rs`.

The basemap PMTiles is served raw with native range support and no full-file guard, as a local-dev convenience.
Abuse protection belongs to the deployment layer, where it is served from R2 with free egress.
HEAD is refused on single-method routes and not routed to a GET handler.
On shutdown jobs are cancelled first, because a job's upload is a request as long as the job, so requests drain only once jobs stop.

Rejected.

- **Guard full-file fetches of the basemap in the runtime.** That is a deployment-layer concern.

### Batch items go through the same query string as GET

Where. `item_query`, `RawItem` and `Lookup` in `src/http/batch.rs`.

Each batch item is turned into the query string a GET would have been sent (shared parameters overridden by the item's own) and parsed by the same code, so an item means what the same GET means with one parser, one set of rules and one set of errors.
A field named twice fails the item like a GET with a repeated parameter does.
A bad item never fails the batch.
The prepare step sees the server so operator limits and Pack-dependent rules refuse an item as the GET would.

Rejected.

- **Read the item as JSON straight into the typed parameters.** It would give a second parser with different rules and errors than GET.
- **Keep the last value of a repeated field.** GET with a repeated parameter fails to parse, so the item fails the same way.

### Batch slots equal usable CPUs and batch work runs at low priority

Where. `open` in `src/http/server.rs`.

Batch slots equal the usable CPU count, because batches and jobs share the pool's cores and running more at once than there are cores only slows each one down.
The batch pool uses every CPU at low priority so batches take what single lookups leave idle and a single lookup never waits for a core.

Rejected.

- **Allow more concurrent batches than cores.** It only slows each one down.

### Job directory is per port

Where. `default_dir` in `src/http/jobs.rs`.

Each server keeps its jobs in its own directory under the system temp directory, one per port, because a server starting up fails the jobs it finds running and two servers sharing one directory would fail each other's.

Rejected.

- **One shared jobs directory.** Two servers would fail each other's running jobs on startup.

### Lookups queue by class, refuse past a queue cap, and a timeout has no Retry-After

Where. `Lookups`, `QueueCaps` and `reap` in `src/http/admission.rs`; `timed_out` in `src/http/problem.rs`.

Autocomplete and reverse are interactive, every other single lookup is standard.
A free worker takes the oldest interactive lookup before any standard one, so a burst of forward geocodes cannot hold the workers away from a keystroke.
A lookup still waiting 50 ms (interactive) or 300 ms (standard) after it arrived is refused 503 busy with Retry-After 1, before any work, so a client never holds a connection longer than that for a refusal.
Every standard lookup is either taken or refused by its cap, so none waits forever.
Each lookup also puts one token on the rayon lookup pool, and a token runs whichever waiting lookup comes first by class, so the pool keeps its own wake and idle handling and priority is decided at the moment a worker frees.
The work deadline is the lookup timeout for both classes and starts when a worker takes the lookup.
A lookup past the timeout is answered 503 timeout with no Retry-After because the same lookup takes as long the next time.
The queue is bounded by time, so it holds at most one cap window of arrivals and needs no count limit.

Rejected.

- **A fixed count of lookup slots shared by every endpoint.** A burst of slow lookups took every slot and cheap lookups were refused at once.
- **Class work deadlines of 50 and 300 ms.** About 0.1 to 1 percent of autocomplete and forward answers on US+CA take longer and would become timeouts.
- **Start the work deadline at arrival.** Time in the queue would cut the time to answer and change answers under load.
- **Own worker threads that park on the queue.** At 16 concurrent reverse lookups they answered 7 to 11 percent fewer a second than the same queue served by tokens on the rayon pool.
- **A timer per waiting lookup.** It cost about 3 percent of the CPU of a reverse lookup, where one reaper thread wakes only while every worker is busy.
- **Refuse at once instead of queueing.** A worker frees about every millisecond under load, so a short queue answers requests a refusal would lose.
- **Send Retry-After on a timeout.** Retrying would take as long again.

### Missing, empty and valued parameters are told apart once

Where. `Param` in `src/http/param.rs`.

A parameter is Missing, Empty (only whitespace) or Value.
A form that always sends every key sends "locality=" for a blank field, so empty and missing are different answers to whether the caller gave the value.
They are separated once in Param and every handler matches all three cases.

Rejected.

- **Treat empty as missing.** Forms send blank fields as empty strings, which is not the same as the caller leaving them out.

### OpenAPI spec is generated and then adjusted to match what the server really sends

Where. `transform`, `drop_nulls`, `add_boundary_responses` and `bounds_match_the_constants` in `src/http/openapi.rs`.

The spec is generated from the Rust types, not written by hand, so a field cannot change shape without the spec changing, and contract_tests fails when contract/openapi.json and the code disagree.
After generation the null branch of every Option is dropped, because the API never emits a null and an absent value is an absent key.
Both shapes are handled, the type union and oneOf with a null.
A oneOf of one is inlined.
Every route's 405 is added by hand because it comes from router fallbacks, not a handler.
HEAD is never taken (the router answers 405 instead of routing it to GET).
404 is deliberately not hung on each operation, since it belongs to paths not in the document.
OpenAPI 3.1 has no query operation, so a batch is documented on its post.
Parameter bounds are literals because the attribute macro cannot read a constant, and bounds_match_the_constants stops drift.
Problem is described by a separate type from the one that renders it, so a test holds their field names together.

Rejected.

- **Hand-written spec.** It could drift from the types that serve the routes.
- **Leave generated nulls in the spec.** It would tell a client to expect a value the API never sends.
- **Attach 404 to every operation.** It belongs to paths that are not in the document, so it would say the wrong thing.

### A page on another origin is let in only when the operator names it

Where. `CorsOrigins` in `src/http/cors.rs`.

A browser keeps an answer from a page on another origin unless the server allows that origin.
og allows none until `--cors-origin` names some, or `*` for any.
Any page a visitor opens could otherwise use a server on their own machine or network.
A page let in may send any method and header, because og has no cookies or sessions such a request could borrow.
`og serve` and `open-geocode serve` share the option, since `og serve` is the command the guides start with.
A value that is not an origin, such as a bare host or a URL with a path, is refused at startup, because a browser never sends it and it would match nothing.
A preflight's answer is kept for an hour, so an autocomplete that needs one does not send two requests for each keystroke.

Rejected.

- **Allow any origin by default.** Nominatim and Pelias do. Their servers take only reads, while og also takes uploads and keeps their results.
- **List the headers a page may send.** A list held `Content-Type` and `Accept`, and refused `X-Goog-FieldMask`, which the Google-compatible API needs, and `Prefer`, which the TypeScript client sends with a job.
- **Leave it to a proxy.** A page under development often has none, and a browser then blocks every call its address box makes to og.

### A repeated lookup is answered from its ETag before it is searched

Where. `revalidate` and `AnswerSource` in `src/http/revalidate.rs`.

A lookup's answer depends only on the program, the Pack, the models fitted beside it and the URL, so its `ETag` is made from those and is known before the search.
A client that sends the tag back gets a 304 and no search runs.
The program is told apart by its path, size and time of change, since builds between two releases share a version and can answer differently.
The models are read as bytes, since `geocode calibrate` can refit them while the Pack keeps its fingerprint.
Servers running the same image and Pack give the same tag, so a client may ask any of them.
`Cache-Control: no-cache` lets a client keep an answer but makes it ask each time, so an update of og or the Pack shows at once.
Batches, jobs, errors and the vendor-compatible APIs carry no tag.

Rejected.

- **Let a client reuse an answer for a set time.** After the Pack changed, a browser still showed Paris in Texas for "Paris" where the new Pack leads with Paris in France.
- **Make the tag from the crate version.** The Docker image `latest` follows `main`, so its answers changed while the version and the tag did not.
- **Make the tag from the answer.** It never goes stale by mistake, but every repeat costs a full search.
- **Take `If-None-Match: *` as a match.** It turned the 400 for an empty query into a 304.

Evidence.

On 3,637 different lookups in Luxembourg the median search took 3.4 ms on `/geocode`, 9.9 ms on `/autocomplete`, 16.9 ms on `/places` and 2.1 ms on `/reverse`, and a repeat answered from its tag took 0.7 ms on each.
Four servers gave the same bytes for every one of them, and no two lookups shared a tag.

### Problem Details for 404 and 405

Where. `not_found` and `method_not_allowed` in `src/http/method.rs`.

Unknown paths return 404 and disallowed methods return 405, both as application/problem+json with the request id added by middleware.

Rejected.

- **An empty body.** Clients get no machine-readable problem.
- **A static-file 404.** It is not the Problem Details shape the rest of the API returns.

### Problem type stays about:blank and instance is omitted

Where. `DOCS_BASE` and `ProblemInner` in `src/http/problem.rs`.

DOCS_BASE is None, so type renders as about:blank, RFC 9457's default and the only honest value while nothing can be dereferenced.
A type that looks like a link but 404s is worse than one that never promised anything.
Setting a base later is additive but changes every error body, so it lands with the docs pages. instance is left out because request_id already identifies the occurrence and the logs are indexed by it. error_code is the stable extension value to branch on, since title and detail are prose that may be reworded.

Rejected.

- **Emit a documentation link in type before the pages exist.** It would 404.
- **Add an instance member or a separate link member.** request_id already does the job of instance, and type already is the link.

### Public origin never reads forwarded headers, and logs never carry the query

Where. `origin` in `src/http/server.rs`; `internal_error` in `src/http/request_id.rs`.

Absolute URLs use the operator's public URL, else the Host the client connected with.
A forwarded header is never read because any client can send one.
The 500 log line names the request, route and cause and not the query, which is personal data.
Path parameters can carry addresses too, so the route is logged by pattern.

Rejected.

- **Trust X-Forwarded headers for the origin.** Any client can send one.

### Query length is counted in characters after whitespace collapse

Where. `validate_query_length`, `BATCH_ITEM_BYTES` and `parse_bbox` in `src/http/bounds.rs`.

A query is trimmed and every run of whitespace becomes one space before its length is counted, in Unicode scalar values and not bytes.
An address pasted from a web page can carry hundreds of spaces and line breaks of its layout between a few words and is still a query for them.
Batch bodies read 4096 bytes per item, because an item with every field at full length is about 1.2 KiB of ASCII, which leaves room for escapes and non-Latin text.
A bbox across the antimeridian is two requests, as its west edge would lie east of its east edge.
A blank focus or bbox is treated as absent, as a map that always sends the key sends it blank when the caller has no point or box.

Rejected.

- **Count the raw length in bytes.** Layout whitespace in pasted addresses would reject real queries, and multibyte text would hit the limit at a third of its visible length.

Evidence.

A full item is about 1.2 KiB of ASCII, and the item budget is 4096 bytes.
A test checks 256 copies of the two-byte letter e-acute are accepted and one more is rejected.

### Startup warms the Pack and category tables before serving

Where. `open` in `src/http/server.rs`.

The Pack is read in at startup when it fits, so the first queries do not each wait on faults.
Tables built once per process, such as categories, are loaded up front.
They take up to a second on a slow build and would otherwise eat the first lookup's deadline.

Rejected.

- **Build the tables on first use.** They take up to a second on a slow build and eat the first lookup's deadline.

Evidence.

Up to a second on a slow build.

### Unknown layer or malformed country code is a 400, an uncovered country is an empty answer

Where. `parse_layer`, `parse_countries` and `parse_lang` in `src/http/server.rs`.

An unknown layer, a country code that is not two letters, or a malformed language is a 400 naming the problem, because a typo that silently matched nothing would look exactly like no results here.
A valid code for a country the Pack does not cover is not rejected, since that is a legitimate empty answer.
An empty value means no filter, as a form that always sends the key produces.
A blank locality, region or postcode narrows nothing.
An empty q next to an address is still a conflict, because which one the caller meant is a guess.
Layer is kept as a string so the error lists the valid layers instead of a serde unknown variant message.
A country filter that cannot be a code (country=Canada) is rejected like an unknown layer, as a typo.
A well-formed country the Pack does not cover (country=FR) is not an error and gives an empty answer.

Rejected.

- **Treat an unknown layer or bad country as a filter that matches nothing.** A typo would look exactly like no results and a client could not tell them apart.
- **Silently match nothing for a malformed country.** A typo would look like a real empty result.

Evidence.

Contract tests use /geocode?q=king&country=Canada and country=FR.

### Forward and reverse answers are separate types, not one generic

Where. `ForwardCollection`, `ReverseCollection`, `ForwardFeature`, `ReverseFeature` and `common` in `src/response.rs`.

The forward and reverse FeatureCollections and their features are written out as types of their own.
Building them is still shared, through `common` and the builders beside it.

Rejected.

- **One generic collection behind type aliases.** The schema generator sees through a type alias to the generic, so it emitted one `FeatureCollection` for both and described each endpoint with the other's fields.

### Error codes are a closed enum

Where. `ErrorCode` in `src/http/problem.rs`.

Every error the API answers with carries an `error_code` from one closed enum.
`detail` is prose that may be reworded, while `error_code` is the stable, machine-readable half of the contract.
The enum is closed so a new error cannot reach a client undocumented, and so the published contract can list every value the field may take.

### The container health check is the binary probing itself, with no proxy

Where. `health` in `src/main.rs`; `HEALTHCHECK` in `Dockerfile`.

`open-geocode health` asks the server's `/readyz` on the bound address, with a 3 second timeout.
The image ships no shell and no HTTP client, so the binary probes itself.
The probe ignores proxy settings from the environment.

Rejected.

- **Honour `HTTP_PROXY` in the probe.** A container's proxy setting would route the loopback probe away from the server.

### Reverse looks 30 m for the nearest house by default and 1 km at most

Where. `DEFAULT_RADIUS_M` and `MAX_RADIUS_M` in `src/reverse.rs`.

When the caller names no distance, reverse looks 30 m around the point for the nearest house, street or place.
Past that, a house says less about where the point is than the areas that hold it.
A caller may ask for at most 1,000 m, because candidates are read cell by cell and the cost grows with the square of the radius.
The radius never bounds areas, since they hold the point.

### Search, autocomplete and reverse read one list of areas

Where. `Covering` in `src/record/chain.rs`, `covering_record` and `covering_point` in `src/pack/mod.rs`, used by `Contexts` in `src/response.rs` and by `src/reverse.rs`.

The areas and tiers of an answer come from the atoms at one point and from `name_chain`.
The Pack stores the result for each record, and that copy is what search and autocomplete read.
Reverse reads the atoms at the query point.
The vendor-compatible answers are written from the same context.
A house placed between two others has no record at its point, so its areas are read from the atoms there.

The outlines that cover the point come first, and the record found beside it never replaces one of them.
That record fills each tier the outlines leave empty, unless the two lie in different countries.
When a side has no country it fills them too.
Where no outline covers the point at all, as beside a harbour, the answer takes all areas of the record it found.
An area taken from the record is not known to cover the point, so `hierarchy` lists it with the source `point`.
A country without an outline is taken from the region at the point.

What is not promised.

- **A filled tier can be wrong.** Inside one country the record can lie across a district border, and then its district does not hold the point.
- The town point of an estimated house is that of its street, not one measured from the estimated point.

Rejected.

- **Fill nothing but a town point from the nearest record.** Reverse then lost areas it had always returned.
- **Fill the tiers from a record in another country.** An address across a border then supplied its own district to a point outside it.
- **Give an estimated house the areas of its street or number line.** A house at the far end of a line that crosses a border was answered with the wrong region and country.
- **Name the tiers again for every search answer.** The build has done it, and one block read per answer costs more than the stored copy.

Evidence.

Tests in `src/builder/osm/areas/agreement_tests.rs` build a Pack of drawn, crossing areas in two countries, with houses on their edges and corners.
They compare the stored areas of addresses, streets, POIs and areas with the atoms, and estimated houses with their own point.
They also ask every endpoint that finds a house, batches and the vendor-compatible forward and reverse routes included, for the same areas.

### `hierarchy` lists every area around a result, with or without a tier

Where. `HierarchyArea` in `src/feature_properties.rs`, `Contexts::hierarchy` in `src/response.rs` and the `hierarchy` parameter in `src/http/server.rs`.

`context` has nine fields and a point can lie in more areas than that, so some areas had no place in an answer.
`hierarchy` lists each covering area once, largest first, with its id, name, code and OSM `admin_level`.
`tiers` names the `context` fields the area fills.
It is always a list, because Berlin is both a region and a locality, and an area that fills no field has none.
An area of `context` that is not known to cover the result, such as a town mapped as a point, stands before the first listed area of a finer tier and carries `"source": "point"`.
It keeps the area's own name where `context.locality` shows the settlement's.
`lang` changes its names as it does those of `context`.

`/geocode`, `/reverse` and `/places` list it unless `hierarchy=false` is given.
`/autocomplete` lists it only when `hierarchy=true` is given, because it answers on each keystroke.

Not promised.

- **An area need not lie inside the one before it.** The list is ordered by size, and mapped borders cross.
- **`admin_level` is not comparable between countries.** Level 6 is a county in one country and a town in another.
- An area found by name does not list itself, and an area found at a point does, because it covers that point.
- The vendor-compatible answers do not carry it. Their formats have no field for an area without a type.

Rejected.

- **One `tier`, and the area listed twice when it has two.** A reader that counts areas or joins by id would then count Berlin twice.
- **`tier` for one and `tiers` for two.** Every reader would have to handle both shapes for a case it meets in few places.
- **Add more fields to `context`.** The number of areas has no upper limit, and nobody could say what a tenth tier means.

Evidence.

`a_hierarchy_lists_every_drawn_area_around_a_point_once_from_the_outside_in` compares the list with drawn rectangles at 200 random points.

### A bare unit number is labelled "Unit N"

Where. `unit_label` in `src/record/labels.rs`.

A unit stated as a bare number, or a number with a letter, is labelled "Unit 1" or "Unit 4B", so it never reads as a place.
A unit stated with its own word, such as "Flat 2" or "Apt 4B", is shown as stated.

### Batch items run grouped by place, and the output keeps the input's bytes

Where. `map_in_order`, `locality_key` and `run_batch_geocode` in `src/batch.rs`.

Batch work runs items in order of a key, so items that share one run together and touch the same index and record pages.
Results still come back in input order.
`geocode batch` keys rows by postcode, region, locality and query.
The output and the audit carry each input row's own bytes, with the coordinates written in.
Only the columns a lookup reads are decoded, and bytes there that are not UTF-8 become replacement characters instead of failing the row.
Text in an encoding other than UTF-8 therefore comes out as it went in.

## Vendor-compatible APIs

### A cuisine matches a food type only by its whole name

Where. `named`, `NAMED` and `of_cuisine` in `src/compat/here/food_types.rs`.

A cuisine value is the food type of the same whole name, read with underscores as spaces and ignoring case and a plural s (ice_cream is Ice Cream, burger is Burgers).
Common values HERE files as a variation of one country's kitchen or spells otherwise sit in a small hand-reviewed table (sushi, ramen, tapas, kosher, cantonese, szechuan, sichuan, crepe, pastry).
A part of a variation's name names nothing, so chicken is Chicken and not Japanese-Yakitori/Chicken.
Fish, bakery and northwestern name no kitchen of one country.

Rejected.

- **Match a cuisine to a food type by any word of the food type's name.** Chicken would become a Japanese Yakitori/Chicken variation, which is a kitchen of one country.

Evidence.

chicken versus Japanese-Yakitori/Chicken.
Tests also cover fish, bakery and northwestern.

### Accept-Language that names no language is ignored

Where. `accept_language` in `src/compat/google/language.rs`.

Autocomplete reads the first tag of the Accept-Language header (de-CH of de-CH,de;q=0.9) when the body names no language.
A missing header, the wildcard, or a tag that is not a language code gives no language and the request still succeeds.
The language og names a record in is the language asked as og holds it (de when de-CH was asked and og has only a de name), else the language of the local name.

Rejected.

- **Refuse a request whose header names no language.** A browser's header is no request to refuse.

Evidence.

Test inputs are de-CH,de;q=0.9, *, and not a language.

### Each OpenAddresses data set is judged by the licence its job states now

Where. `judge` and `pinned` in `src/licences.rs`.

A build judges a data set by the licence OpenAddresses states on the job whose output it reads, not by the pinned snapshot, so terms a publisher changed since the pin decide.
Rules read a standard licence's URL and a few phrases of free text, restriction first, so CC BY-NC-ND is restricted.
A hand-read decision in the catalog overrules the rules, and only while the stated text is exactly the text that was read.
The pinned snapshot is used only for a job that states no licence.

Rejected.

- **Judge by the pinned snapshot's licence.** A publisher may have changed its terms since the pin.

Evidence.

CC BY-NC-ND is restricted.

### Google-compatible Places refuses what og cannot honour and answers every field without a mask

Where. `field_mask` and `Viewport::bbox` in `src/compat/google/mod.rs`; `restriction`, `photo_media` and `keeps_only_unheld` in `src/compat/google/places.rs`.

Google refuses a Places request without a field mask (X-Goog-FieldMask, else $fields, else fields). og answers every field instead.
A viewport that crosses the antimeridian is refused, because og cannot search such a box and dropping the restriction would return places outside it.
A circle restriction is searched as the box around it, results outside the circle are dropped afterwards, and the box is clamped at the poles and antimeridian, which loses only the part of the circle beyond them.
A request keeping only places of a rating, price or EV charging options is answered as no places, because og holds none of these.
Photo media is refused as Google refuses a name it never issued, because og holds no photos.
Nearby search answers nearest first under either rankPreference, since og has no popularity measure.

Rejected.

- **Drop an antimeridian-crossing restriction.** It would return places outside the box the client asked for.
- **Refuse a request with no field mask like Google.** og answers every field instead.

### HERE autocomplete and browse ask og for everything, then filter

Where. `autocomplete` and `browse` in `src/compat/here/search.rs`.

og suggests places and addresses in one list, but HERE autocomplete is addresses alone.
So og is asked for the most it gives, MAX_AUTOCOMPLETE_LIMIT, and the places are dropped afterwards.
Browse and types or route filters work the same way.
What a filter drops comes out of og's answer, so og is asked for all one search gives.
HERE's chains filter has no match in og, which carries no HERE chain.
A list that keeps only some chains returns nothing, and a list that only excludes keeps everything.

Rejected.

- **Pass the caller's limit straight to og.** Dropping places or filtered items afterwards would leave fewer results than the caller asked for.

Evidence.

MAX_AUTOCOMPLETE_LIMIT is 20.
The chains check returns an empty page when Listed::parse(params.get("chains")).included is not empty.

### HERE geocode uses og structured search only for a plain street address

Where. `Geocode::og_fields` in `src/compat/here/search.rs`.

A HERE forward geocode goes to og's structured geocode only when there is a street and no free text, no district, no county and no country given by name.
Anything else is sent as one text. og's structured form has no field for a district or a county, and text loses none of them.

Rejected.

- **Always use og's structured geocode for qualified queries.** It has no field for a district or a county, so those parts would be lost.

Evidence.

The structured branch is q none, street set, district none, county none and no country name.
Everything else goes through the q text branch.

### Mapbox autocomplete does not accept a weaker reading that drops the street

Where. `answers_whole` in `src/compat/mapbox/geocoding.rs`.

A numbered address query counts as read whole only when the number is matched or interpolated and the street is matched.
A weaker reading may match the number and city while dropping the street, and it cannot end the search.
An answer og judged on no part is left to completion, so a prefix such as Provid is completed because it may answer a street og judged on nothing.

Rejected.

- **Treat any reading that matches number and city as the whole query.** It may drop the street entirely.

Evidence.

Provid

### One house, many copies, merged within 1000 metres

Where. `House::is_same` and `DISPUTED_HOUSE_RADIUS_M` in `src/feature_properties.rs`; `one_per_house` in `src/http/house.rs`.

Sources place one house at its door, its parcel or its building's middle, which on a large building or lot is a few hundred metres apart.
Two copies with the same street, number and unit within DISPUTED_HOUSE_RADIUS_M (1000 m) are one house.
A postcode is written one way, so two postcodes that differ mean two houses.
A town has names in several languages (Wien and Vienna), so it tells houses apart only when one copy states no postcode.
The copy kept is the most precise point, then the one stating most of its address, then the best ranked, and it takes the building any copy is drawn as, because a point at a building's door and the outline are one house.

Rejected.

- **Tell houses apart by town name.** The same town has names in several languages (Wien and Vienna).
- **A tight distance threshold.** Sources disagree by a few hundred metres on a large building or lot.

Evidence.

Wien versus Vienna.
A few hundred metres between sources on large buildings.

### Opening hours are read only in plain weekly forms

Where. `Week` and `Span` in `src/compat/hours.rs`.

Only 24/7 and rules of days and times are read, such as Mo-Fr 08:00-18:00; Sa 09:00-13:00,14:00-02:00; Su off.
A rule after a semicolon replaces earlier rules for its days and one after a comma adds to them.
A value with holidays, months, weeks, sunrise, comments or open ends states hours a week cannot hold, so it is not read at all and every vendor slot for it stays empty.
A span whose close equals its open, or is more than a day after it, is not a span.

Rejected.

- **Read the plain part of a value and ignore the rest.** The rest states hours a week cannot hold, so a partial week would be wrong.
  An empty slot is better than a wrong one.

### Vendor answers keep only the best matches and the narrowest nested area

Where. `best_matches` in `src/compat/mod.rs`.

When the first result matches every part the query states, results that match worse are dropped, since a vendor answers the address it found and not near misses.
Of the areas kept, one that holds another kept area is dropped, so the narrowest of nested matches answers.
If the first result leaves a stated part unmatched, every result stays.

Rejected.

- **Return every result og holds.** Near misses leak out, for example Back Bay Road in Newark for the query Back Bay, Boston, where the district is the answer.
- **Keep nested areas.** Paris the city should answer and not the department of the same name that holds it.
  Köln and the Cologne in Italy both stay because neither holds the other.

Evidence.

Back Bay Boston district versus Back Bay Road in Newark.
Paris city versus Paris department.
Köln and Cologne in Italy.

### A vendor's town is the town of the context, and an address line keeps the stated one

Where. `town_of`, `postal_town` and `postal_lines` in `src/compat/mod.rs`, `address_components` in `src/compat/google/model.rs`, `address` in `src/compat/here/item.rs` and `Feature::build` in `src/compat/precisely/result.rs`.

Google's `locality`, HERE's `city`, Mapbox's `place` and Precisely's `city` are `context.locality`, so no two formats name different towns.
A printed address line is for the post, so it keeps the town the address states, also when that word names a part of the town.
A house in Ter Aar prints "2461GA Ter Aar" and not the municipality Nieuwkoop.
In the United States HERE and Precisely give this town as the city too, because that is the postal city of the ZIP code.
Google adds a `postal_town` component when the address states a town that no other component names.

Rejected.

- **Drop a stated town that names any other tier.** Ter Aar lies in Nieuwkoop, so the line named a town that the post does not use.
- **Keep every stated town.** Some sources write the county as the town ("Lycoming County"), so a word that names an area around the town gives way to the town.

### A town area inside a larger town is a part of it to every vendor

Where. `PlaceInTown` in `src/compat/mod.rs`, read by `Kind::of`, `postal_address` and `address_components` in `src/compat/google/model.rs`, `feature_type`, `place_line` and `context` in `src/compat/mapbox/mod.rs`, `item` and `address` in `src/compat/here/item.rs`, and `Feature::build` in `src/compat/precisely/result.rs`.

og files Scarborough as a locality and Brooklyn as a district, and names the city around each as its context's locality.
A vendor's answer has one slot for the town, so an area filed there while its city fills the slot contradicts itself.
A locality or district area with another town in its context is shown one step below that town.
Google gets `sublocality` with the city as the `locality` component, HERE `localityType` `district` with the city as `city`, Mapbox `locality` with the city as `place`, and Precisely `neighborhood` with the city as `city`.
A type filter follows the type shown, so a filter for cities leaves these areas out.
og's own answer keeps its layer, since its context names the city in a field of its own.
The rule reads only the layer, the area's box and the town in the context, and no country, name or id, so it holds for every country alike.
Whatever the nesting, a place typed as a city is never given another city.
`no_vendor_answer_contradicts_itself_about_the_town_of_a_place` checks that over generated places.
Asked for the areas around a house, og gives each of them its own stored context, which names only larger areas.
`no_area_around_a_house_names_an_area_it_holds_as_the_one_around_it` checks that over generated nestings.
Asked for one layer at a point, og lists the areas around the point and not around the area, so a county found there lists itself above the town it holds.
An area that its own answer lists at a tier around the town is therefore no part of the town.
`an_area_is_a_part_of_a_town_by_name_or_at_a_point_only_if_that_town_holds_it` checks this against the boxes of the areas in the shared test Pack.
An area named as the town around it stays a town, because a municipality and the village it grew from share the name.

Not done.

- **A town mapped only as a point is not made a part of the town around it.** A point has no outline to tell a village of a merged municipality from the city's own point, so it stays a town and is given its own name as the city.
  The municipality around it is left out of the Google, HERE and Precisely answers, and stays in og's own.
- **A county inside a city is a county at a point and a part of the city by name.** Kings County lies inside New York, and at a point nothing in the answer tells it from a county that holds a town.
- **The label does not gain the city.** Google writes "Brooklyn, NY, USA" as og does.
  HERE writes the city in its titles, and og does not.

The vendors' documents say the same.
Google's reverse geocoding example types "Brooklyn, NY, USA" as `political`, `sublocality` and `sublocality_level_1`, and calls a sublocality a first-order civil entity below a locality.
HERE lists "Back Bay, Boston, MA, United States" as a `locality` of `localityType` `district`.
Mapbox calls a locality an official sub-city feature and names the arrondissements of France, and writes `place_formatted` from the place, region, country and postcode of the context.
Precisely's documents were not consulted, and it follows the other three.

Rejected.

- **Show the area itself as the city.** Its houses name the larger city, so the area and its houses would disagree.
- **Move these areas to the neighbourhood layer in the Pack.** Scarborough and Brooklyn would leave og's own `layer=locality` and `layer=district` answers.

### Vendor error responses carry the Problem as Logged, not as a Problem extension

Where. `VendorError` in `src/compat/mod.rs`.

A vendor error inserts the Problem under the Logged extension.
The request-id middleware logs it but leaves the vendor body alone.

Rejected.

- **Insert it as a Problem extension.** The request-id middleware would rewrite the body into og's own problem document.

### Vendor ids carry the layer and label because og's id alone is ambiguous

Where. `OgRef` and `keep_named` in `src/compat/mod.rs`, and `RecordId` in `src/pack/ids.rs`.

A vendor id travels with the layer, and a record the catalogue cannot look up also carries its label, which finds it again.
An OSM node is both a POI and the address it states, and the catalogue holds no address, estimate or derived postcode, so og's id alone does not name one record.
Only a RecordId reaches /places?ids. keep_named keeps the record with id and label, else id, else label.
An id alone can be read otherwise, because a range the label names whole is also the house its last number names.
A label alone covers an imported row whose id a newer release renumbered.
A forged address id without its label is rejected because the catalogue never holds it.

Rejected.

- **Use og's id alone as the vendor id.** It does not name one record, since an OSM node is a POI and the address it states.

### Vendor reverse radius only widens, and the nearest-house reach is 150 m

Where. `NEAREST_HOUSE_RADIUS_M` and `radius` in `src/compat/mod.rs`.

A vendor that states no distance gets a 150 m reach for the nearest house, because vendors answer the nearest house wherever the point falls on its lot or the street before it and a lot runs to about 100 m deep.
A vendor's stated distance only widens og's search, up to the farthest og looks.
A nearer limit is the vendor's filter on what og finds, so og still answers the house and areas it would answer without one.

Rejected.

- **Narrow og's search to the vendor's smaller radius.** og would then lose the house and areas it would otherwise answer.

Evidence.

A lot runs to about 100 m deep.

### HERE county code is the vehicle plate code, never an ISO code

Where. `address` in `src/compat/here/item.rs`.

og answers HERE's `countyCode` with the vehicle plate code its county boundary states (`SIM` of Rhein-Hunsrück).
A county that states none gets no county code.

Rejected.

- **Use the county's ISO 3166-2 code.** It would invent a code where HERE writes none, such as `75C` for Paris.

### HERE's lang reaches og as sent

Where. `Params::lang` in `src/compat/here/mod.rs` and `first_language` in `src/compat/here/search.rs`.

HERE renders in one language picked from its list, so og names in the first language listed.
The code goes to og whole, because og already reads a region or script it holds no name in as its base language (de of de-CH).

Rejected.

- **Cut the code to its base language.** og could then no longer tell Traditional from Simplified Chinese (zh-Hant from zh-Hans).

### HERE notifications are listed as an array

Where. `list` in `src/compat/here/notify.rs`.

Listing notifications answers every stored one, oldest first, as a JSON array.

Rejected.

- **The single object HERE's docs declare for this response.** One object cannot hold more than one notification.

### Mapbox category names are English whatever language is asked

Where. `list` in `src/compat/mapbox/category.rs`.

The Search Box category list names each category in English, whatever `language` asks for.
og's catalog knows a kind's words in many languages but not which language each word is in.

### A Mapbox batch fails whole when og refuses one query

Where. `batch` in `src/compat/mapbox/geocoding.rs`.

A Mapbox batch runs og's batch engine once over every query, forward and reverse mixed, under one batch slot.
A query og refuses fails the whole request, because Mapbox's batch response has no slot for one query's error.

### Precisely answers use the US postal form only for US addresses

Where. `Feature::us_address` in `src/compat/precisely/result.rs`.

A candidate's address is written in the US postal form only for a US house on a street whose town and state og knows.
Every Precisely example of a US address is written so, and og writes no other country's address in a form Precisely has not shown.

## The og command

### A Pack is built from regions that do not overlap

Where. `overlaps` in `src/bin/og/regions.rs`.

A region overlaps itself and everything above or below it, and nothing beside it.
A Pack is built only from regions that are pairwise disjoint.

Rejected.

- **Allow nested regions in one Pack.** Overlapping extracts index the same places twice, so canada and canada/ontario together would hold Ontario's addresses once from each.

### Build time estimates only from a past build of similar size and format

Where. `estimate`, `ESTIMATE_RANGE` and `BuildRecord` in `src/bin/og/home.rs`.

An estimate scales the time of the finished build closest in input size, and only if it is within a factor of 4.
It must also be of the current Pack format and match on whether OpenAddresses was imported.
Otherwise there is no estimate.

Rejected.

- **Scale linearly from any past build.** Build time is not linear in input size over a wide range.
  A small build is mostly fixed costs and a large one spills to disk.
- **Use builds of another Pack format.** They did other work, so their time estimates nothing.

### Downloads for all inputs finish before any build starts

Where. `run` in `src/bin/og/job.rs`.

Every input that needs its extract is downloaded and checked before any of them is built, so a build never starts on a set it cannot finish.

Rejected.

- **Download and build each input in turn.** A later download failure would leave a build started on a set that cannot finish.

### Memory budget has a 64 MB floor

Where. `MIN_MEMORY_BUDGET_MB` in `src/main.rs`.

The memory budget option cannot go below 64 MB.
Under that, sorters spill so often that the build drowns in tiny run files.
The upper bound of 1 TiB only keeps the byte conversion far from overflow.

Rejected.

- **Allow any small memory budget.** Sorters would spill constantly and the build would be buried in tiny run files.

Evidence.

MIN_MEMORY_BUDGET_MB is 64 and MAX_MEMORY_BUDGET_MB is 1 << 20.

### Query fixtures are one compact JSON line per case

Where. `write_fixture_to_path` in `src/main.rs`.

A query fixture is written as one compact JSON object per case.
A line per case stays greppable and keeps a regenerated answer key to a readable diff.

Rejected.

- **Pretty-print the whole fixture.** 500 cases span 4,500 lines, which is hard to grep and gives noisy diffs.

Evidence.

500 cases pretty-printed span 4,500 lines.

### The sum and the download use the one URL the redirects land on

Where. `published`, `download` and `version_path` in `src/bin/og/net.rs`.

Geofabrik sends a -latest link to a dated file such as monaco-261109, or for its biggest extracts to a mirror that alone has the .md5.
The URL is resolved by following redirects once, then both the sum and the download use that one URL.
A new snapshot published between reading the sum and downloading cannot split them.
A partial download continues only while the server still reports the same ETag, or else Last-Modified, and starts over otherwise.

Rejected.

- **Read the sum beside the -latest link and download from -latest.** The biggest extracts redirect to a mirror that alone has the .md5, and a new snapshot could be published between the two requests.

Evidence.

Tests cover the biggest extracts redirecting to a mirror, and a snapshot published after the sum was read.

### og interface draws inline below the prompt and falls back to full screen

Where. `main` in `src/bin/og/main.rs`.

The interface is one window of fixed height drawn inline below the prompt, so finished steps are printed above it and stay in terminal history.
A terminal no taller than the window gets the full screen instead.
Without scrollback, what the window would have pushed up is printed on leaving.
Bracketed paste is enabled so a pasted CSV arrives in one piece, and terminals without it send keys.
An extract and the extract it is part of, such as canada and canada/ontario, or a region given twice, is refused rather than silently built, because it would index the same places twice.

Rejected.

- **Always use the full screen.** Finished steps would not stay in terminal history.
- **Silently build overlapping extracts.** The same places would be indexed twice.

### Extracts are downloaded from where the Geofabrik index says they are now

Where. `run` in `src/bin/og/job.rs`; `Index` in `src/bin/og/net.rs`.

Before downloading, og reads the Geofabrik index once and takes each extract's current link from it by the region's id.
The region catalog's own link is used only for what the index does not hold, the planet.

Rejected.

- **Download from the link stored in the region catalog.** A stored link goes stale when Geofabrik moves an extract, and the index does not.

## Platforms and resources

### A lookup stops itself because its blocking thread cannot be interrupted

Where. `check`, `within` and `Stop` in `src/stop.rs`.

A lookup runs on a blocking thread that nothing can interrupt from outside.
Dropping the future that waits for it drops only the answer and the thread works on.
So the lookup calls check between its steps and stops itself past its deadline or when cancelled.
The stop is held per thread because every step of a lookup runs on the thread that started it, and work handed to another thread does not see it. within restores the earlier stop also on panic, because a batch catches an item's panic and runs the next item on the same thread.

Rejected.

- **Cancel by dropping the waiting future.** It drops only the answer and the thread keeps working.

### External sort frees disk chunk by chunk because exFAT cannot punch holes

Where. `CHUNK_BYTES`, `BLOCK_BYTES` and `Cursor` in `src/extsort/block.rs`.

Runs are written to chunk files of about 8 MiB and a run read once deletes each chunk as soon as it is read, since exFAT cannot punch holes.
Small chunks keep low the partly read chunk each run still holds during a merge.
Large chunks keep the directory short, since exFAT searches it in order on every create.
Blocks of 256 KiB are large enough for zstd to find its matches and small enough for thousands of runs to hold two each.
A reader opens a chunk for each block and closes it after, so a merge of thousands of runs stays under any open file limit.

Rejected.

- **Hold files open between reads.** A merge of thousands of runs would exceed the open file limit.

### Heap counter keeps per-thread deltas and tests before storing

Where. `CountingAlloc`, `FLUSH_BYTES` and `mark_installed` in `src/alloc.rs`.

Each thread counts allocated bytes into a local delta and adds it to the shared count only once it passes 256 KiB, so the common path touches no shared cache line.
The count is behind by at most that much per thread.
The installed flag and the peak are read before they are stored, because even a store of the same value takes the cache line exclusive, every allocation of every thread passes there, and the peak rarely moves.
A thread being torn down has no local delta and counts straight into the shared total.

Rejected.

- **Update the shared counter on every allocation.** Every thread would fight over one cache line on the hottest path in the program.
- **Store the installed flag and peak unconditionally.** A store of the same value still takes the cache line exclusive.

Evidence.

FLUSH_BYTES is 256 << 10.

### Pack generations drop after every file writer inside them

Where. `Generation` and `InGeneration.generation` in `src/pack/mod.rs`.

A generation that no build keeps is removed when dropped.
Windows keeps a directory while a file in it is open, so every struct holding a generation declares it as its last field and whatever holds a file in it drops first.
The generation field is declared last in the build state so it drops last.
A failed build removes its generation's directory as it drops, and Windows keeps a directory while a file in it is still open, as the audit and the sorters' runs are until the fields before it drop.

Rejected.

- **Remove the directory in any drop order.** On Windows the removal fails while a file in the directory is still open.

Evidence.

Windows refuses to remove a directory holding open files.

### Resource probe reads what the process may use, not installed hardware

Where. `Resources::probe` in `src/resources.rs`.

Resources::probe reads the limits that bind this process.
For CPUs that is the affinity mask, cgroup quota or Windows Job object cap.
For memory it is MemAvailable, a cgroup v2 memory.max or v1 memory.limit_in_bytes less what the cgroup uses, RLIMIT_AS and RLIMIT_DATA, and on Windows the commit limit (allocations fail when it runs out however much RAM looks free) and a Job object memory limit.
Installed hardware is the wrong number, and memory in use by others is not free.
A long build probes again at a stage boundary, since it has by then used memory and page cache a fresh process would not have.
In tests, available memory is set to total memory, because many small builds run side by side and each would count the others' memory as taken, so a build's plan was refused or warned depending on what its neighbours held at that instant.

Rejected.

- **Use installed CPU and RAM.** A process may be held below that by affinity, a cgroup, a Job object, an rlimit or the commit limit.
- **Probe live free memory in tests.** Parallel test builds see each other's memory as taken, so plans flip between refused, warned and fine.

### The global allocator is mimalloc version 2, wrapped in a counter

Where. `ALLOCATOR` in `src/main.rs` and `src/bin/og/main.rs`; the `mimalloc` dependency in `Cargo.toml`.

Both binaries allocate through mimalloc, wrapped in `CountingAlloc`.
A build runs many threads that allocate and free all the time, and mimalloc keeps a heap per thread, so threads do not wait on one another to allocate.
The counter lets the build's memory pool see the heap that no budget tracks.

Rejected.

- **The system allocator.** The Windows process heap serializes a many-threaded build on its lock once the heap has churned.
- **mimalloc version 3, the crate's default.** It crashed a Germany build with a null read in its arena bitmap (`mi_bitmap_try_find_and_claim`).
- **Hold freed pages for longer during a build.** mimalloc returns them after 10 ms. Waiting 100 ms spent less kernel time, but a Netherlands build was no faster.

### A build runs at full speed but below normal priority

Where. `main` in `src/bin/og/main.rs`; the `pack build` command in `src/main.rs`; `opt_out_of_power_throttling` and `yield_to_interactive_programs` in `src/resources.rs`.

A build is a long run that no user seems to wait on.
On Windows it opts out of power throttling.
It also lowers its own priority, to below normal on Windows and niceness 10 elsewhere, so it does not slow what the user works in meanwhile.

Rejected.

- **Leave the default power policy.** Windows may move a long, unattended process to efficiency cores and lower clocks once it decides no user waits on it, which is what a build looks like.

### Batch threads lower their own priority only where the OS keeps it per thread

Where. `lower_this_thread` in `src/resources.rs`; `open` in `src/http/server.rs`.

Each thread of the batch pool lowers its own priority as it starts, to niceness 10 on Linux and the lowest thread priority on Windows.
On other systems the batch threads keep normal priority.

Rejected.

- **Lower the process's niceness where the OS keeps no niceness per thread.** Niceness there belongs to the whole process, so single lookups would slow down too.

## Benchmarks and calibration

### Calibration uses held-out rows and no clock

Where. `run` in `src/calibration.rs`.

Calibration queries are built from address rows the Pack was not built from.
The searcher gets an unlimited work budget, so every reading is searched and walked whole.

Rejected.

- **Fit the confidence model on rows the Pack was built from.** Such a row is found as itself, so a model fit to it rates every answer too high.
- **Use the normal request budget during calibration.** The model would learn from answers the budget cut short.

### Reverse areas come from the query point

Where. `builder/osm/areas/runtime.rs`, `PackReverseGeocoder` and `response::reverse_collection`.

The Pack stores administrative outlines in `areas/atoms`.
The nearest-address and street searches still choose address and street evidence.
The query point's atom supplies area tiers in a reverse answer, even with
no nearby address or street. Postcodes still use spatial point lookup.

The asset and the Pack use the same compressed geometry frames. The Pack
writes its area references once per source block and copies the frames
verbatim. The builder's point-in-area lookup keeps the exact crossing
predicates in memory and discards decoded endpoints. Reverse reads the
endpoints from the frames and caches them in degrees for boundary distances.
Each frame key belongs to one cache shard. Requests for the same absent frame
share one in-flight decode.
The export admits one verified block at a time under the memory budget and reserves the frame directory separately.
The staged section belongs to the configured scratch directory and remains accounted for across a checkpoint.
Sealing saves the Pack state after appending the section, so resume retains its directory entry and bytes.
The integer line coefficients fit in i64. A source edge spans at most 3.6
billion longitude and 1.8 billion latitude units, which bounds the intercept
by 6.48 quintillion. The decoder stores the coefficients compactly and uses
i128 for the crossing products and comparisons.

Each area row stores the label, the admin level, the size and the settlement rank that `name_chain` reads, so reverse names the tiers of a point as the build does.
An unoutlined place point cannot provide containment evidence.
An area listed around the point answers with its own stored context, as a search for it does.
The nearest edge that changes a selected level supplies its margin in metres
within the surrounding cells. `accuracy_m` describes up to 1,000 metres of point
uncertainty. Its circle can make a tier ambiguous and return the other named
areas it reaches.
Both endpoints move by the same longitude rotation, so a circle spanning a polar row measures the original edge.
Runtime decompression checks both declared sizes and grows the output buffer from bytes produced by the decoder.
The circle can also reach a named area in a tier absent at the exact center, including across a retained frame edge.
An edge whose latitude and longitude range alone puts it farther than the margins already held is passed over without measuring it, as it cannot change them.
The first feature carries the alternatives without a margin.
A native same-Pack replay matched all 1,144 Dutch center-only bodies and 55 of 58 accuracy bodies.
The other three added Amsterdam place evidence for absent center tiers and preserved the existing selections and evidence.

On the earlier matched Dutch input used by the reverse benchmark, the atom
section was 10,513,593 bytes. It retained 307 of 392 source frames byte for
byte. The Pack was 303,691,522 bytes, up 10,595,104 B from PR 2 and 3,345,353 B
from main (1.11%).
The same 1,144 queries improved from
1,140 to 1,144 correct official municipality answers and from 140 to 299
correct official neighbourhood answers. Counting the OSM outlines under the
fixed tier assignment, correct neighbourhood answers rose from 1,062 to 1,144.

Packs copy each frame that contains a cell from the same footprint used for
asset downloads and OpenAddresses coverage. The footprint keeps occupied
input cells and clips them to the declared bounds when present.
The serving lookup can use the rest of a copied frame for open land.
Margins and accuracy alternatives use retained frames, so an area beyond
the retained geometry can be absent even where the accuracy circle reaches it.

In an earlier pass using declared bounds with an accuracy halo, matched
OSM-only city Packs added 12,765 B in Monaco (0.68%),
165,491 B in Brussels (1.29%), 102,736 B in Berlin (0.86%) and 257,652 B in
Paris (1.67%). Brussels went from 72 copied frames to seven, Berlin from 48
to two and Paris from 261 to three. These builds use region-built assets and
every retained frame matches its source bytes.

The matched planet-backed extracts have more complete outlines and different
area records. They used the same input flags as main. Pack sizes and the cold
build times were as follows.

| Extract | Main Pack | Atom Pack | Atom section | Main time | Atom time |
| --- | ---: | ---: | ---: | ---: | ---: |
| Illinois | 80,005,335 B | 146,439,947 B | 7,099,468 B | 23.1 s | 55.7 s |
| Delaware | 17,387,891 B | 18,824,155 B | 1,153,907 B | 10.3 s | 13.6 s |
| Monaco | 1,879,897 B | 2,407,066 B | 382,914 B | 1.1 s | 5.2 s |

Illinois accepted 4,752,345 OpenAddresses rows after the coverage change.
The same archive supplied zero accepted rows on main. Delaware's 596,490
accepted rows were identical between builds. All embedded frames matched the
planet source bytes. The atom runs fetched 21,219,815 B for Illinois,
8,054,919 B for Delaware and 7,168,399 B for Monaco on an empty cache. The
three warm builds made zero requests.

The first cold Utrecht profile spent 95.2 ms parsing geometry, 0.55 ms in
Zstandard and 0.42 ms searching edges. The first shared decoder revision
reduced parsing to 49.4 ms across the same two frames. A detailed trace spent
13.2 ms constructing fractional line predicates in a 32.2 ms parse. The
decoder now constructs integer predicates without rational allocation and
normalizes the fractional slope once. Before and after decoding the same
Pack, 1,202 response bodies matched byte for byte, including 58 accuracy
circle requests. The median first Utrecht response over eight fresh servers
per binary fell from 32.21 ms to 26.38 ms on the shared host.
In an alternating trace of eight fresh servers per binary, median time for
the same two frame parses fell from 26.46 ms to 11.70 ms.
On the same Pack, eight first sweeps per binary gave thread CPU p99 of
0.396 ms before and 0.393 ms after, including lookup, hydration and JSON.

The earlier warm benchmark used 41,184 timed requests per Pack, with an
untimed warmup on each run. Thread CPU p50/p99, including lookup, response
hydration, and JSON serialization, was 124/333 µs on main and 125/341 µs on
the atom Pack. Per-run p99 pairs were 338/340, 332/340, and 328/345 µs.
Eight alternating HTTP trials with that Dutch Pack measured cold p50/p99
of 0.337/0.976 ms on main and 0.317/2.379 ms on the atom Pack. Warm HTTP
p50/p99 was 0.335/0.856 ms on main and 0.309/0.815 ms on the atom Pack.
In a second run with CPU affinity, pooled cold p99 was 1.375 ms on main,
0.656 ms before the final decoder, and 3.580 ms with it. The planet builds
were active throughout. Median warm p99 across its runs was 0.530 ms on
main and 0.552 ms on the final Pack. HTTP tail latency varied across trials.

Encoding the 16,062 verified planet blocks from 2026-10-26 at full coverage
produced 117,366 frames and a section of 1,979,636,744 B for 1,279,648 areas.
The compressed frames used 1,952,847,352 B and the directory and deduplicated
area references used 26,789,392 B. The source atom asset's compressed blocks
used 2,290,489,467 B. This measurement encodes the section independently of
rebuilding the planet's address and search indexes.

On the same 2026-10-26 OSM-only planet input, main built a 15,369,047,751 B
Pack and the earlier clipped-frame build produced 17,273,104,308 B. The net increase
was 1,904,056,557 B (12.39%). The 1,977,639,414 B atom section held 114,985
byte-identical source frames from 13,744 blocks. Geometry in those frames
used 1,944,122,214 B. Area references and the directory used 33,517,200 B.
Other sections shrank by a net 73,582,857 B, led by the text index, text
context postings, and gazetteer cells. All 59 main and 60 candidate Pack
section checksums passed. Direct reverse queries returned Nieuwegracht-Oost
in Utrecht and Cook County, Illinois, at 233 South Wacker Drive.

The local measurement harness ran out of memory entering context-record
writing. Compacting each in-memory edge from 96 to 64 bytes let the build
resume after street joining. For the remaining index and training work, the
production CLI resumed from the saved Pack sections with its normal
allocator and finished sealing the Pack.

The builder keeps verified compressed geometry and its area rows in memory.
It checks every frame as its block arrives, then discards the decoded geometry
until a lookup needs it. A sharded cache decodes one fine frame on a miss and
reserves space for the largest frame and decode workspace in each shard. Cell
coverage also checks vertices in adjoining frames of the same block when they
share the cell's edge. Containment uses the same exact predicates and returns
area rows from the verified input, which outlive decoded geometry.

Settlement and street containment work groups queries by cache shard and fine
frame. Record order sent settlement queries back to evicted geometry. Global
street-name order scattered points even more widely. Each shard now works
through its frames in order. Town names and dots keep their original row
order, and street joining still processes the original name runs.

The builder keeps every decoded frame when the whole selected geometry fits its cache allowance.
An earlier coarse-block cache exposed the impact of shard capacity on regional builds.
An even allowance per shard had evicted blocks from a small Dutch working set despite spare capacity in other shards.
Edge decoding, integer predicate setup, varints and decompression took about 41% of the samples in the affected stage.
With aggregate sizing and concurrent read hits, no atom decoder or decompression symbol exceeded 0.8% in a repeat profile.
The eight-worker first attempt still had not reached context-record writing at 11 minutes 32 seconds.
The repeat reached that stage at 4 minutes, including 73.1 seconds of town-reach and other context work after import.
The lookup mechanism and Pack sections use the same predicates and data.

On 96 dispersed verified planet blocks, 4,000 four-worker debug lookups
took 116.867 s with coarse-block decoding and 2.686 s with fine-frame
decoding. The same byte-budget test reserved 302,333,541 B and 143,952,484 B,
respectively. All 6,375 point and 10,560 inclusive cell checks across the
debug comparisons returned the same areas.

Final fixed-frame evidence.

The Dutch Pack was 302,204,688 B against 300,346,169 B for main, an increase of 1,858,519 B or 0.62%.
Its atom section used 8,732,325 B, and all 438 retained frames matched the producer bytes.
All 1,202 recorded HTTP responses, including 58 accuracy requests, matched the preceding build after grouping the builder lookups.
The official benchmark returned 1,144 of 1,144 correct countries on both Packs, 0 to 1,144 correct regions, 1,140 to 1,127 correct municipalities, and 28 to 299 correct neighbourhoods.
The source-outline benchmark returned 1,144 of 1,144 countries and localities on both Packs, 0 to 1,144 regions, and 785 to 1,144 neighbourhoods.
The municipality difference comes from choosing a smaller named outline at 17 official fixture points where the register expects Enschede.
The house, street and postcode grades did not change.
The production-asset Dutch rebuild scored 1,144 of 1,144 official municipalities and OSM-outline localities with the benchmark at `7066e02`.
All 17 estate points returned Enschede as locality.
Official postcode stayed at 763 of 1,143, and OSM-outline neighbourhood stayed at 1,144 of 1,144.
A context-only reverse ranks each atom feature by its most specific occupied tier before choosing the primary feature.
The reviewed production-pin Dutch Pack was 308,142,075 B, up 2.60% from main.
All 60 sections verified, and the 615 retained frames in its 13,182,307 B atom section matched the release byte for byte.
With 12 alternating trials on CPUs 24–25 and 1,144 queries per phase and trial, warm HTTP p50/p99 was 0.286/0.582 ms on main and 0.311/0.592 ms on the Pack rebuilt with the published release.
Cold p50/p99 was 0.287/0.715 ms and 0.317/0.883 ms in the same session.
A separate run on the same version 2 Pack compared the two reverse readers.
Cold p50/p99 was 0.317/0.727 ms before review and 0.313/0.741 ms afterward.
Warm p50/p99 was 0.311/0.574 ms and 0.319/0.587 ms respectively.
Dam Square returns Amsterdam, Noord-Holland and Netherlands. Main returned
Nederland in both the region and country tiers at that point.
The Utrecht probe returns Nieuwegracht-Oost.

In the controlled final HTTP session, twelve rotating trials measured 13,728
requests per Pack and phase. Main to exact reverse cold p50/p99 was
0.291/0.713 ms to 0.301/0.653 ms. Warm p50/p99 was 0.282/0.534 ms to
0.299/0.537 ms. This session used the accuracy-reviewed reader on the same
Packs. An earlier session during the planet build kept the builder off the
benchmark CPUs and measured cold p50/p99 of 0.303/0.618 ms to 0.310/0.703 ms
and warm p50/p99 of 0.300/0.571 ms to 0.311/0.553 ms.
A preceding isolated comparison measured cold
p99 of 1.030 ms on main and 1.444 ms with atoms, and warm p99 of 1.145 ms and
0.774 ms. With shared load and no such isolation, the earlier eight-trial
warm p99 was 2.932 ms on main and 3.568 ms on the atom Pack.
The warm thread-CPU check took 0.373 ms on main and 0.360 ms with atoms at p99
across 54,912 requests per Pack.
With the final frame reader, cold p99.9 thread CPU fell from 18.777 ms on
compact clipped frames to 5.725 ms, and first-request median fell from
10.841 to 3.688 ms.

The four city controls used matched OSM-only extracts, four workers and an 8,000 MiB build budget.
The candidate copied only source frames selected from the occupied cells clipped to the PBF bounds.

| Extract | Main Pack | Exact reverse Pack | Increase | Retained frames |
| --- | ---: | ---: | ---: | ---: |
| Monaco | 1,879,900 B | 1,890,489 B | 0.56% | 7 |
| Brussels | 12,811,081 B | 12,948,513 B | 1.07% | 4 |
| Berlin | 11,900,305 B | 12,005,094 B | 0.88% | 6 |
| Paris | 15,464,444 B | 15,580,346 B | 0.75% | 5 |

The next pairs used the planet asset, eight workers and an 8,192 MiB budget.
Illinois and Delaware used their respective OpenAddresses archives, and Monaco was OSM-only.
The paired builds shared a disk with the planet jobs.

| Extract | Main Pack | Exact reverse Pack | Main build | Cold build | Cold asset bytes | Warm requests |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Illinois | 80,005,336 B | 144,132,721 B | 22.943 s | 90.730 s | 12,050,489 | 0 |
| Delaware | 17,387,892 B | 18,296,362 B | 10.775 s | 14.083 s | 7,567,129 | 0 |
| Monaco | 1,879,899 B | 2,114,952 B | 1.176 s | 5.295 s | 6,813,162 | 0 |

Illinois used 79 Illinois sources and accepted 4,752,345 rows.
Delaware used six Delaware sources and accepted 596,490 rows.
The Wacker Drive address returns Cook County, Illinois and United States forward and in reverse.
The three Basel tripoint probes return Switzerland, France and Germany in order.
Every retained geometry frame passed byte comparison.

Label merges charge the growth of enclosing-area rows separately from the
compressed geometry reservation and its cache.

The final OSM-only planet comparison used the 2026-10-26 input and typed-query archive, 12 workers, a 16,000 MiB memory budget and a 150,000 MiB scratch budget on the same machine.
Main `67109f8` produced a 15,369,047,751 B Pack with 244,822,244 records.
The final builder and reverse code at `046a2f0` produced 17,142,695,319 B and 244,777,489 records.
The Pack grew by 1,773,647,568 B (11.54%).
The 1,799,227,655 B atom section contains 602,345 source-identical frames from 13,531 blocks.
The compressed geometry takes 1,747,496,843 B and its directory and references to existing records take 51,730,812 B.
All other sections and the container differ by a net decrease of 25,580,087 B.
All 59 main and 60 candidate section checksums passed.
The sealed planet Pack passed Dam Square, Utrecht, both Wacker Drive directions and all three Basel probes.
The final accuracy reader passed the same world queries with a 10-second lookup deadline after a cold Wacker forward query timed out under the default one-second deadline.
Two later pairs used the production one-second deadline, fresh servers on CPUs 24–25 and zero cached Pack pages before launch.
Both Packs timed out on their first Wacker query and on the immediate repeat, with the run order reversed for the second pair.
The first request read 419,672,064 B and 210,345,984 B from disk on main and 339,185,664 B and 453,459,968 B on atoms.

Peak process RSS was 24,515,100 KiB on main and 22,705,708 KiB across the candidate checkpoint processes, down 7.38%.
Every stage that stayed within the 16,000 MiB RSS threshold on main also stayed within it on the candidate.
Context-record writing peaked at 12,149 MiB on main and 10,258 MiB on the candidate.
Record writing peaked at 14,528 MiB and 15,443 MiB, respectively.
The resumed process's whole-run high water was 17,477,592 KiB, including the final generation verification outside the stage samples.
That peak fits the budget plus its 1,280 MiB overhead allowance.

Recorded build time was 1 h 49 m 27 s on main and 2 h 36 m 34 s on the candidate.
The candidate reused the scan, way assembly and ordered-context checkpoints and ran the last segment in 1 h 30 m 15 s.
The reported time includes work represented by those checkpoints and excludes discarded attempts.
Street and place joining took 600.3 s on main and 1,345.4 s on the candidate.
Record writing fell from 1,110.9 s to 906.8 s.

### Coordinate benchmark is separate from the equality benchmark

Where. `FixtureMeta` and `bucket_of` in `src/bench/geocode.rs`.

The geocoding benchmark that scores distance to an authoritative coordinate lives apart from the harness that checks whether a named object came back by osm_type and osm_id.
The first is an ordering test and the second is an equality test.
The distance buckets and geohash precisions are read from the fixture's own metadata and never derived from the run, so a later build cannot retune the scale it is measured against. hit@5 uses the best distance among the first five results, so a block of neighbouring houses cannot satisfy it by accident.
Cases whose street is not in the Pack are counted apart, and a query that returns nothing is a coverage outcome, so an OSM coverage gap is never read as a ranking failure.

Rejected.

- **Share one fixture between the equality and coordinate benchmarks.** The scoring rule would become implicit in which fields a case happened to populate.
- **Derive buckets or geohash precision from the run.** A later build could retune the scale it is measured against.

Evidence.

Geohash agreement is checked at precision 6 as an absolute grid that cannot be retuned.

### POI benchmark only expects names that are unique within their area

Where. `sample_poi_fixture` in `src/bench/pack.rs`.

A POI is drawn only if its name is unique within its locality, and POIs are counted over both the locality and the district they lie in.
A POI with no locality is not drawn.
Sampling is a seeded Fisher-Yates prefix, reproducible for one Pack and seed.

Rejected.

- **Count names within the locality only.** A query like Ali Baba, Toronto would find both when one is unique in North York but another sits elsewhere in Toronto.
  Toronto is a district with no locality over its core, so every POI in Toronto must be counted, including those in a locality inside it.

Evidence.

Tim Hortons has two in Toronto, so neither can be expected.

### The memory check adds a fixed overhead and a per-thread overhead to the budget

Where. `BuildPlan` and the memory constants in `src/builder/plan.rs`.

A build needs its memory budget plus 512 MiB plus 64 MiB for each worker thread, and the check wants that free beyond what the process already holds outside its heap.
The overhead covers allocator pages, thread stacks and read buffers that no budget counts.

Rejected.

- **Check the budget alone.** Builds then peaked above the memory the check had cleared.

Evidence.

Four extracts of 2 to 12 GB held at most 760 MiB beyond their budget with 6 workers, in 2026-11.

### The disk and node estimates before the scan cap at the planet's counts

Where. The estimate constants in `src/builder/plan.rs`.

The estimate before the scan reads item counts from input bytes at the densest input measured, and caps them at the planet's counts, as no input holds more.
A planet newer than the one counted is larger, at about the same density.

Rejected.

- **One ratio of items to PBF bytes for every input.** A byte of Germany holds four times the node references of a byte of Canada, so no ratio fits both.

Evidence.

The planet's counted build fit its 1.6 billion needed nodes in a 20 GiB budget and peaked at 65 GiB of scratch and Pack, so 80 GB free must pass the check.

### Measure speed separately from accuracy

Where. `bench/speed/`.

Moving a query away from a house can change the correct answer.
The speed benchmark uses exact address points and leaves geographic scoring to accuracy tests.
One HTTP client, `oha`, drives all three engines from the same sample.
Three windows at one rate test sustained throughput.
Three fresh starts at a fixed rate test whether a smaller configuration can serve the same operation reliably.

## Checks on the code

### Comments are checked by where they sit, over the whole tree, in Lint

Where. `scripts/comment_lint.py`, the `Check comments` step of the `Lint` job in `.github/workflows/ci.yml`, and `AGENTS.md#comments`.

A comment stays only when it ships to a reader or a tool checks it.
The lint allows `// SAFETY:`, docs that become OpenAPI or `--help`, and docs on the public library API, and fails on anything else.
It reads every tracked Rust file on every pull request in about two seconds, so a comment that got in some other way fails the next pull request.
Library modules that exist only for og's own binaries are `#[doc(hidden)]`, which keeps the public API, and the docs that must stay true, to `open_geocode::api` and `open_geocode::Error`.
A fact about something outside og is pinned by a test named for it, which fails when the fact changes.

Rejected.

- **List the comment lines a pull request adds and leave the judgement to review.** The check could never fail, and comments kept landing.
- **Check only the lines a pull request changes.** Comments already on main are never seen, and checking the whole tree costs under a second more.
- **Mark a kept note about something outside og with a tag, such as `EXTERNAL:`.** The tag says a fact holds without anything checking it, and a test does check it.
- **List kept comments in an allowlist file.** The list drifts from the code it describes.
- **Allow a plain comment only when it carries an issue or spec link.** Most platform facts have no link, and a link does not show the fact still holds.
- **Find the public API by compiling a stripped copy of the crate with `missing_docs`.** It takes a full compile, where reading `pub` and `pub use` from `src/lib.rs` takes about a second.

Evidence.

Before this check, the comment cop listed comments on every pull request and passed every time.
Pull requests merged after the comment cleanup of 2026-11-25 added 56 comment lines.
Main held 2,071 Rust comment lines in 159,881 lines of Rust on 2026-12-02.

### A failed file call names its path through one helper, checked in Lint

Where. `Error::io_path` and `IoPathExt::at` in `src/error.rs`, `scripts/construct_lint.py`, and the `Check errors are built by their helpers` step of the `Lint` job in `.github/workflows/ci.yml`.

A file call that fails returns `Error::IoPath`, which names the action and the path, such as `failed to open /packs/monaco: entity not found`.
Every site builds it with `.at(action, path)` on an `io::Result`, or with `Error::io_path` where one closure serves several calls or the error is returned from a match arm.
The path is copied only when the call fails.
The lint fails when any Rust file other than `src/error.rs` builds `IoPath` as a struct expression, and names the file, the line and the helper to use.
Patterns such as `Error::IoPath { .. }` in a `match`, a `let` or a `matches!` stay allowed, so code can still read the error.
The lint parses the code with tree-sitter, because a text search cannot tell a construction from a pattern.

Rejected.

- **Make the variant's fields private or add a constructor-only type.** `open_geocode::Error` is public API, and changing a variant's shape breaks callers.
- **Mark the variant `#[non_exhaustive]`.** It stops only other crates from building it, and og builds it in many modules of its own crate.
- **A Clippy lint.** `disallowed_methods` and `disallowed_types` match functions and types, and a struct variant is built with neither.
- **Leave it to review.** Before this check, main built the variant by hand at 69 sites, and two modules kept private helpers that built the same value.
