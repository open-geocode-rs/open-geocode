# open-geocode

A self-hosted geocoder: it turns written addresses and place names into locations, and locations back into addresses, from OpenStreetMap and other open data.

## Data

**Pack**:
One file holding everything og answers from: the records, their text index, their structured index and their spatial index, built once from an extract.
_Avoid_: database, index (alone), dataset

**Structured index**:
The part of a Pack that finds a street by its key without a text search: the street index and the gazetteer, keyed from the sealed Pack as the last step of its build.
A Pack built without one answers every query with the text search.
_Avoid_: fast path, fast lane, sidecar

**Street index**:
Each street's key, by country, to its records, in map-cell order, so the records of a street inside a place are a few ranges of the list.
_Avoid_: street map, street lists

**Gazetteer**:
Each place name, by country, to its footprint: the map cells where the Pack's records use the name, or only its extent for a place too large to list.
_Avoid_: place index, places

**Record**:
One thing a Pack can answer with: an address, a street, a place, a postcode or a point of interest.
_Avoid_: document, entry, feature

**Layer**:
The kind of thing a record is: address, street, interpolation, postcode, locality, region, country or POI.
_Avoid_: type, category

**Enclosing area**:
Any area of the Pack a record lies in, whether or not it holds a tier of the record's context.
A Pack keeps them, smallest first, with the OSM `place`, `boundary` and `admin_level` tags of each.
_Avoid_: parent, ancestor

**Atom**:
One piece of the map that lies inside the same areas everywhere, so one lookup gives every area that covers a point.
A Pack keeps them in `areas/atoms`, and reverse geocoding reads them.
_Avoid_: polygon

**Hierarchy**:
The list in a response of every area that covers the result's point, largest first, each with the tiers it holds, if any.
A town mapped only as a point stands in it with its source stated.
_Avoid_: admin chain, parents

**Place type**:
The size class the source gave a place (city, town, village, hamlet, or an administrative level), which breaks ties between places of the same name.
_Avoid_: importance, population

**Disputed address**:
An address that another source places farther away than sources placing one house disagree, though not so far it could be another house.
The Pack keeps one record of it, at OSM's point when OSM has it, and ranks and rates it below an address no source disputes.
_Avoid_: duplicate, conflict

**Street postcodes**:
The postcodes the other addresses of a street state, lent to an address of that street that states none.
_Avoid_: inferred postcode

## Reading a query

**Reading**:
One way the parser labels the words of a query, as street, house number, unit, locality, region, postcode or country; the parser offers its best few, best first.
_Avoid_: parse, interpretation, labelling

**Subject**:
The words of a reading that say what the sought record is: its street, or its name.
_Avoid_: required words

**Street alias**:
A street's name without its type words ("pintor ribera" of "calle pintor ribera"), or its last name words ("łokietka" of "władysława łokietka"), as queries write it; the parser takes a span its street dictionary holds only this way as evidence of a street.
_Avoid_: bare street, short name

**Unplaced word**:
A query word the parser could not label; it ranks the answers, and only a query with no subject needs most of its unplaced words matched.
_Avoid_: other, unknown token, catch-all

**Stated area**:
A locality, region, postcode or country the query names as where the sought record is.
_Avoid_: context, area (alone), locality part

**Known area word**:
A word of a stated area that names some area the Pack holds; a stated area made only of words the Pack does not know is ranked on, never required.
_Avoid_: recognised place

**Postal town**:
The town addresses of a postcode state as theirs, whatever areas they lie in, as the Pack's own addresses show it ("Alexandria" for 22310, over part of Fairfax County).
A stated locality that is the postal town of the stated postcode agrees with a record in that postcode.
_Avoid_: mailing city, postal city

## Matching

**Search key**:
A word as og matches it: in compatibility form, lower case, with Latin letters folded to plain ASCII ("Łódź" is "lodz", "Straße" is "strasse").
_Avoid_: normalised text, folded text

**Exact key**:
A word as written, in lower case with its accents kept, which breaks ties in favour of the spelling the query used.
_Avoid_: original text

**Typo**:
An index word a query word may stand for: one edit away for a word of four to six letters, two for a longer one, with the first letter as written; numbers are never matched with a typo.
Each word's typos are looked up once per query, and every search matches them beside the word itself, scored below it; only the typos more common than the word as written count: a typo turns a common word into a rare one, rarely the reverse.
_Avoid_: fuzziness, fuzzy level, typo tier

**Pass**:
How strictly an answer matches its reading: strict (the house number, in the stated localities), street (a nearby number or the street itself standing in for it) and lenient (the stated localities only rank).
One search in the stated localities finds strict and street answers together; a second, with the localities only ranking, runs only when it could find better evidence.
_Avoid_: mode, attempt

**Structured stage**:
The search a numbered reading gets first.
It finds the street in the street index inside the places Resolve gives, places the number on it and judges each spot as a text answer is judged.
When one spot settles, the query ends there; otherwise the text search runs as it always has.
_Avoid_: fast tier, fast lane

**Settle**:
A reading settles when exactly one of its structured spots is an address held by every stated place that resolves, with the house number exactly, its street by its own key, the unit as stated, and nothing unresolved, typed wrong, dropped or contradicted.
A settled reading ends the query.
_Avoid_: verifier, gate

**Pool**:
Every answer the searches of one query found, each with the reading that found it and the evidence it rests on, from which the answers are chosen or ranked.
_Avoid_: candidates (alone), results

**Budget**:
The work one request may do, counted in documents walked and searches run, before it answers with the best its pool holds.
It never counts time, so an answer does not depend on how loaded the machine is.
Readings run best first, so what the budget cuts off is what is least likely to answer.
_Avoid_: timeout, deadline

**Agreement**:
How a record relates to a stated area or postcode: it agrees, it contradicts, or nothing says either way.
A contradicting town, detail, region or country orders the record after the others and marks it as a fallback; in search, a contradicting postcode ranks it last.
A street whose type or direction contradicts the one the query writes is another street of that name, and ranks after the ones that agree.
_Avoid_: match, mismatch, verdict

**Focus**:
Where the caller says they are, a point that breaks ties between answers the query cannot tell apart, nearer first in widening distance bands.
It never outranks a word of the query, and a stated area is never relaxed for it.
_Avoid_: location bias, proximity boost

**Evidence**:
What makes one answer outrank another when the Pack has no ranker: fewer typos, then the stricter pass, then a confirmed postcode, then the parser's confidence in the reading that found it.
_Avoid_: score (alone), confidence (alone)

**Explanation**:
How well the parser reads the query as an answer reads it: its best labelling in which each word takes only the labels of the answer's parts it names, scored against its best labelling of all.
Joint decoding of the parse and the answer; an input of the ranker.
_Avoid_: reparse

**Ranker**:
A model fit per Pack to its own addresses that orders a query's pool, from each answer's features, its evidence and its explanation.
A Pack never calibrated chooses its answers by evidence alone.
_Avoid_: reranker, learning to rank (alone)

**Stand-in**:
A word answering for something it does not name: a street for a house number no record states, or a subject word for an area the Pack does not know.
_Avoid_: fallback

**Fallback**:
The finest area a query names that the Pack holds (its postcode, a place it names, its region or its country), given when nothing it asks for is found, and marked so.
An area given this way agrees with every area the query states, so it never lies where the query did not say.
A match outside a stated place is a fallback too, marked so and ordered after the answers inside the stated places.
_Avoid_: stand-in, approximate match, coarse answer

**Confidence**:
How often an answer like this one is the record its query asks for, from 0 to 1, comparable across queries.
It is read from what search knew of the answer (its pass, its typos, accuracy, agreement, and its margin over the next answer) by a model fit per Pack to its own addresses; a Pack never calibrated gives none.
_Avoid_: score, probability (alone)

## Building

**Scratch**:
The files a build writes beside the Pack and removes once it is done with them: sorted runs, spools and the Pack's sections before they are copied in.
Every byte is counted as it is written, by the sorter, spool or writer that owns it.
_Avoid_: temp files, spill (alone)

**Scratch budget**:
The most scratch a build may hold on disk at once, set with `--scratch-budget-mb` and never above what the scratch volume has free.
Near it the build compresses its scratch harder and merges older runs to free space; past it the build stops early, naming the stage, what each owner holds and what would fit.
_Avoid_: disk limit, quota

**Bound**:
The resource that held a build stage back, judged from what the stage measured: CPU, reading (the input or scratch), writing scratch, or waiting on something else.
_Avoid_: bottleneck (alone)

**Checkpoint**:
The point after a build step where everything the later steps need is durable in scratch and a manifest names it, with a fingerprint of the inputs, options and og version that decide the Pack.
A build that stops keeps its scratch and last checkpoint; `--resume` goes on from it, `--fresh` clears it, and a build given neither refuses to start beside it.
Files a step is done with stay on disk until the next checkpoint replaces the one that names them, and are given up first when scratch runs short.
_Avoid_: snapshot, savepoint
