use super::*;

#[derive(Debug)]
struct NamedGroup {
    label: Label,
    places: Vec<Place>,
}

#[derive(Debug, Default)]
pub(super) struct NamedPlaces {
    country: Option<String>,
    groups: Vec<NamedGroup>,
}

impl NamedPlaces {
    fn is_empty(&self) -> bool {
        self.country.is_none() && self.groups.is_empty()
    }

    fn has(&self, label: Label) -> bool {
        self.groups.iter().any(|group| group.label == label)
    }

    fn holds(
        &self,
        structured: &StructuredIndex,
        point: [f64; 2],
        country: Option<&str>,
        level: Level,
    ) -> bool {
        if let (Some(named), Some(country)) = (&self.country, country)
            && !named.eq_ignore_ascii_case(country)
        {
            return false;
        }
        let lon = (point[0] * 1e7).round() as i32;
        let lat = (point[1] * 1e7).round() as i32;
        let cell = structured::cell(lon, lat);
        self.groups
            .iter()
            .filter(|group| level.keeps(group.label))
            .all(|group| {
                group
                    .places
                    .iter()
                    .any(|place| structured.place_holds(place, cell, lon, lat))
            })
    }

    fn levels(&self) -> Vec<Level> {
        let mut levels = vec![Level::All];
        if self.has(Label::Postcode) && self.has(Label::Locality) {
            levels.extend([Level::Postcode, Level::Town]);
        }
        levels.push(Level::Country);
        levels
    }

    fn holds_at(
        &self,
        structured: &StructuredIndex,
        point: Option<[f64; 2]>,
        country: Option<&str>,
        level: Level,
    ) -> bool {
        self.levels().contains(&level)
            && point.is_some_and(|point| self.holds(structured, point, country, level))
    }
}

fn keep_named<T>(
    structured: &StructuredIndex,
    named: &[NamedPlaces],
    items: &mut Vec<T>,
    reading_of: impl Fn(&T) -> usize,
    record_of: impl Fn(&T) -> RowIndex,
    point_of: impl Fn(&T) -> Option<[f64; 2]>,
    country_of: impl Fn(&T) -> Option<String>,
) {
    if named.first().is_none_or(NamedPlaces::is_empty) {
        return;
    }
    let mut found_by = HashMap::<RowIndex, Vec<usize>>::new();
    for item in items.iter() {
        found_by
            .entry(record_of(item))
            .or_default()
            .push(reading_of(item));
    }
    let stated = |item: &T| {
        let found = found_by.get(&record_of(item));
        named
            .iter()
            .enumerate()
            .filter(move |&(index, places)| {
                (index == 0 || found.is_some_and(|found| found.contains(&index)))
                    && !places.is_empty()
            })
            .map(|(_, places)| places)
    };
    let holds = |item: &T, level: Level| {
        stated(item).any(|places| {
            places.holds_at(
                structured,
                point_of(item),
                country_of(item).as_deref(),
                level,
            )
        })
    };
    for level in Level::ORDER {
        if items.iter().any(|item| holds(item, level)) {
            items.retain(|item| holds(item, level));
            return;
        }
    }
    items.clear();
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    All,
    Postcode,
    Town,
    Country,
}

impl Level {
    const ORDER: [Self; 4] = [Self::All, Self::Postcode, Self::Town, Self::Country];

    fn keeps(self, label: Label) -> bool {
        match self {
            Self::All => matches!(label, Label::Postcode | Label::Locality),
            Self::Postcode => label == Label::Postcode,
            Self::Town => label == Label::Locality,
            Self::Country => false,
        }
    }
}

fn placeholder_postcode(words: &str) -> bool {
    let digits = words.chars().filter(|character| !character.is_whitespace());
    let mut any = false;
    for character in digits {
        if character != '0' {
            return false;
        }
        any = true;
    }
    any
}

fn hit_country(hit: &TextSearchHit) -> Option<String> {
    if let Some(country) = hit.features.country {
        return Some(country.as_str().to_string());
    }
    hit.record
        .address
        .country
        .as_deref()
        .filter(|country| country.len() == 2)
        .map(str::to_string)
}

pub(super) fn written_country(
    tagger: &LatticeTagger,
    pieces: &[Tagged],
) -> Option<(String, Range<usize>)> {
    let dictionaries = tagger.dictionaries();
    let covered = |country: &CountryCode| dictionaries.country_weight(*country) > 0.0;
    let country_of = |pieces: &[Tagged]| {
        let words = pieces
            .iter()
            .map(|piece| piece.token.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        dictionary_key(&words)
            .and_then(|key| dictionaries.get(NameField::Country, &key))
            .and_then(|entry| entry.country)
            .filter(covered)
    };
    let mut ends = vec![pieces.len()];
    if pieces.len() > 1
        && matches!(
            pieces[pieces.len() - 1].label,
            Label::Postcode | Label::Country
        )
    {
        ends.push(pieces.len() - 1);
    }
    for end in ends {
        for take in (1..=3.min(end)).rev() {
            let window = &pieces[end - take..end];
            if window.iter().any(|piece| {
                matches!(
                    piece.label,
                    Label::Region
                        | Label::Postcode
                        | Label::Street
                        | Label::HouseNumber
                        | Label::Unit
                )
            }) {
                continue;
            }
            if let Some(country) = country_of(window) {
                return Some((country.as_str().to_ascii_uppercase(), end - take..end));
            }
        }
    }
    None
}

fn named_places(
    tagger: &LatticeTagger,
    structured: &StructuredIndex,
    reading: &Reading,
) -> NamedPlaces {
    let pieces = &reading.pieces;
    let (stated, stated_at) = match written_country(tagger, pieces) {
        Some((country, at)) => (Some(country), at),
        None => (None, pieces.len()..pieces.len()),
    };
    let mut groups = Vec::<NamedGroup>::new();
    let mut at = 0;
    while at < pieces.len() {
        let label = pieces[at].label;
        let mut end = at + 1;
        while end < pieces.len() && pieces[end].label == label && !stated_at.contains(&end) {
            end += 1;
        }
        let run = at..end;
        at = end;
        if !matches!(label, Label::Locality | Label::Region | Label::Postcode)
            || stated_at.contains(&run.start)
        {
            continue;
        }
        let words = pieces[run]
            .iter()
            .map(|piece| piece.token.clone())
            .collect::<Vec<_>>();
        let key = words.join(" ");
        if label == Label::Postcode && placeholder_postcode(&key) {
            continue;
        }
        let mut places = structured.places(&key, &[], false);
        if places.is_empty() && words.len() > 1 && label == Label::Postcode {
            places = structured.places(&words.concat(), &[], false);
        }
        if !places.is_empty() {
            groups.push(NamedGroup { label, places });
        }
    }
    let mut votes = HashMap::<String, usize>::new();
    if let Some(country) = &stated {
        *votes.entry(country.clone()).or_default() += 1;
    }
    for group in &groups {
        let mut seen = HashSet::new();
        for place in group
            .places
            .iter()
            .filter(|place| !place.country.is_empty())
        {
            let country = place.country.to_ascii_uppercase();
            if seen.insert(country.clone()) {
                *votes.entry(country).or_default() += 1;
            }
        }
    }
    let best = votes.values().copied().max().unwrap_or(0);
    let mut top = votes
        .into_iter()
        .filter(|(_, count)| *count == best)
        .map(|(country, _)| country);
    let country = match (top.next(), top.next()) {
        (Some(country), None) => Some(country),
        _ => None,
    };
    if let Some(country) = &country {
        for group in &mut groups {
            group
                .places
                .retain(|place| place.country.eq_ignore_ascii_case(country));
        }
        groups.retain(|group| !group.places.is_empty());
    }
    NamedPlaces { country, groups }
}

fn named_by_reading(
    tagger: &LatticeTagger,
    structured: &StructuredIndex,
    readings: &[Reading],
    used: impl IntoIterator<Item = usize>,
) -> Vec<NamedPlaces> {
    let used = used.into_iter().collect::<std::collections::BTreeSet<_>>();
    readings
        .iter()
        .enumerate()
        .map(|(index, reading)| {
            if index == 0 || used.contains(&index) {
                named_places(tagger, structured, reading)
            } else {
                NamedPlaces::default()
            }
        })
        .collect()
}

pub(super) fn structured_named(
    tagger: &LatticeTagger,
    structured: &StructuredIndex,
    readings: &[Reading],
    found: &mut Vec<StructuredFound>,
) {
    let named = named_by_reading(
        tagger,
        structured,
        readings,
        found.iter().map(|found| found.reading),
    );
    keep_named(
        structured,
        &named,
        found,
        |found| found.reading,
        |found| found.hit.record_id,
        |found| Some(found.point),
        |found| hit_country(&found.hit),
    );
}

pub(super) fn pool_named(
    tagger: &LatticeTagger,
    structured: &StructuredIndex,
    readings: &[Reading],
    pool: &mut Pool,
) {
    let named = named_by_reading(
        tagger,
        structured,
        readings,
        pool.candidates.iter().map(|candidate| candidate.reading),
    );
    keep_named(
        structured,
        &named,
        &mut pool.candidates,
        |candidate| candidate.reading,
        |candidate| candidate.hit.record_id,
        |candidate| {
            candidate
                .hit
                .record
                .point
                .map(|point| [point.lon, point.lat])
        },
        |candidate| hit_country(&candidate.hit),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pack::fixture::PackFixture;
    use crate::search::test_corpus::*;
    use crate::test_support::TempDir;
    use std::sync::LazyLock;

    static SHARED_CODE: LazyLock<TempDir> =
        LazyLock::new(|| corpus("search-shared-code", write_shared_code));

    fn write_shared_code(writer: &mut PackFixture) {
        use crate::record::PlaceLayer::{Country, Locality, Region};

        let (here, there) = ([-122.08, 37.42], [-113.6, 49.13]);
        let [us, canada] = countries(
            writer,
            [
                ("US", "United States", 8101, here),
                ("CA", "Canada", 8102, there),
            ],
        );
        let california = boundary(
            writer,
            Region,
            "California",
            8103,
            here,
            chain(&[(Country, us)]),
        );
        let alberta = boundary(
            writer,
            Region,
            "Alberta",
            8104,
            there,
            chain(&[(Country, canada)]),
        );
        let mountain_view_us = boundary(
            writer,
            Locality,
            "Mountain View",
            8105,
            here,
            chain(&[(Country, us), (Region, california)]),
        );
        let mountain_view_ca = place(
            writer,
            Locality,
            "Mountain View",
            ObjectType::Node,
            8106,
            there,
            chain(&[(Country, canada), (Region, alberta)]),
        );
        writer.set_context_names(
            [
                (us, "United States"),
                (canada, "Canada"),
                (california, "California"),
                (alberta, "Alberta"),
                (mountain_view_us, "Mountain View"),
                (mountain_view_ca, "Mountain View"),
            ]
            .into_iter()
            .map(|(id, name)| (id, vec![name.to_string()]))
            .collect(),
        );
        let mut address = located(
            address_record("osm:node:8110", "1600", "Amphitheatre Parkway", None, None),
            here,
        );
        address.address.region = Some("CA".to_string());
        writer
            .add(
                &address.into(),
                chain(&[
                    (Country, us),
                    (Region, california),
                    (Locality, mountain_view_us),
                ]),
            )
            .expect("address");
        let mut elsewhere = located(
            address_record("osm:node:8111", "1600", "Amphitheatre Parkway", None, None),
            [-114.07, 51.05],
        );
        elsewhere.address.region = Some("AB".to_string());
        writer
            .add(
                &elsewhere.into(),
                chain(&[(Country, canada), (Region, alberta)]),
            )
            .expect("address elsewhere");
    }

    fn shared_code_reading(searcher: &TextSearcher, text: &str) -> Reading {
        Reading {
            plan: reading_plan(searcher, text),
            pieces: tagged(text),
            text: text.to_string(),
            score: 0.0,
        }
    }

    fn pooled(hits: Vec<TextSearchHit>, reading: usize) -> Vec<Candidate> {
        hits.into_iter()
            .map(|hit| Candidate {
                hit,
                reading,
                confirmed: false,
                contradicted: false,
            })
            .collect()
    }

    #[test]
    fn an_answer_is_judged_by_the_reading_that_found_it() {
        let searcher = TextSearcher::open(&*SHARED_CODE).expect("searcher");
        let structured = searcher.structured.as_ref().expect("structured index");
        let address =
            "1600/house_number amphitheatre/street parkway/street mountain/locality view/locality";
        let readings = ["ca/country", "ca/region"]
            .map(|code| shared_code_reading(&searcher, &format!("{address} {code}")));
        let hits = answer_plan(&searcher, &readings[1].plan);
        assert_eq!(
            hits.first().map(|hit| hit.record.id.as_str()),
            Some("osm:node:8110")
        );
        let mut pool = Pool {
            candidates: pooled(hits, 1),
        };
        named::pool_named(&searcher.tagger, structured, &readings, &mut pool);
        let answer = pool.chosen(&readings, 5).expect("an answer");
        assert_eq!(answer.hits[0].record.id, "osm:node:8110");
        assert_eq!(answer.plan, readings[1].plan);
        assert!(
            searcher
                .judging()
                .stated_places(&answer.plan.context)
                .countries
                .is_empty()
        );
    }

    #[test]
    fn an_answer_in_a_named_town_outranks_one_from_a_reading_that_names_none() {
        let searcher = TextSearcher::open(&*SHARED_CODE).expect("searcher");
        let structured = searcher.structured.as_ref().expect("structured index");
        let readings = [
            "1600/house_number amphitheatre/street parkway/street mountain/locality view/locality ca/region",
            "1600/house_number amphitheatre/street parkway/street mountain/street view/street ca/street",
        ]
        .map(|text| shared_code_reading(&searcher, text));
        let anywhere = answer_plan(
            &searcher,
            &reading_plan(
                &searcher,
                "1600/house_number amphitheatre/street parkway/street",
            ),
        );
        let mut found = hit_ids(&anywhere);
        found.sort_unstable();
        assert_eq!(found, ["osm:node:8110", "osm:node:8111"]);
        let mut pool = Pool {
            candidates: pooled(answer_plan(&searcher, &readings[0].plan), 0)
                .into_iter()
                .chain(pooled(anywhere, 1))
                .collect(),
        };
        named::pool_named(&searcher.tagger, structured, &readings, &mut pool);
        assert_eq!(
            pool.candidates
                .iter()
                .map(|candidate| candidate.hit.record.id.as_str())
                .collect::<HashSet<_>>(),
            HashSet::from(["osm:node:8110"]),
        );
    }
}
