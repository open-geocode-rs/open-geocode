use super::*;

pub(super) fn spelt(
    queries: &queries::Queries<'_>,
    plan: &QueryPlan,
    spellings: &Arc<Spellings>,
) -> Result<QueryPlan> {
    let mut spelt = plan.clone();
    for part in &mut spelt.context {
        let Some(words) = part.corrected.take() else {
            continue;
        };
        let reaches =
            words.len() == part.words.len()
                && part.words.iter().zip(&words).all(|(written, word)| {
                    written == word || typo_distance(written, word).is_some()
                });
        if reaches && queries.known_area_words(&part.words)?.len() < part.words.len() {
            part.words = words;
            part.respelt = true;
        }
    }
    spelt.spellings = Arc::clone(spellings);
    Ok(spelt)
}

pub(super) fn readings(
    queries: &queries::Queries<'_>,
    query_text: &str,
    context: &[ContextPart],
    parses: Parses,
) -> Result<Readings> {
    let mut plans = Vec::<QueryPlan>::new();
    let mut scores = Vec::<f32>::new();
    let mut pieces = Vec::<Vec<Tagged>>::new();
    let mut nestings = Vec::<PlaceNesting>::new();
    let compound_unit = query_text.rfind('#').and_then(|at| {
        let before = &query_text[..at];
        if queries.places || !before.contains(char::is_numeric) {
            return None;
        }
        let signed = &query_text[at..];
        let unit = number_reading::signed_unit(signed)?;
        let key = search_key(unit)?;
        if !key.contains(' ') {
            return None;
        }
        let following = &signed[1..].trim_start()[unit.len()..];
        Some((format!("{before}{following}"), key))
    });
    let parsing_text = compound_unit.as_ref().map_or(query_text, |(text, _)| text);
    let (parsed, explanation) = if parses == Parses::AddressLine {
        queries
            .tagger
            .parse_address_line_n(parsing_text, STRUCTURED_READINGS)
    } else {
        queries
            .tagger
            .parse_explained_n(parsing_text, STRUCTURED_READINGS)
    };
    let mut from_text = Vec::<bool>::new();
    let breaks = Tokens::new(parsing_text).breaks;
    for (index, parsed) in parsed.into_iter().enumerate() {
        let written = written_country(queries.tagger, &parsed.pieces);
        let read = country_not_town(parsed.pieces, written, parsed.country);
        let mut plan =
            QueryPlan::from_tagged(&read, &parsed.corrections, &breaks, context, |word| {
                queries.tagger.dictionaries().describes_street(word)
            });
        if let Some(plan) = &mut plan
            && plan.house_number.is_some()
            && let Some((_, unit)) = &compound_unit
        {
            plan.unit = Some(unit.clone());
            plan.unit_words = unit.split_whitespace().map(str::to_owned).collect();
        }
        if let Some(plan) = plan
            .map(|plan| queries.with_number_forms(plan))
            .transpose()?
            && !plans.contains(&plan)
        {
            plans.push(plan);
            scores.push(parsed.score);
            nestings.push(parsed.nesting);
            pieces.push(read);
            from_text.push(index < lattice::N_BEST);
        }
    }
    if parses == Parses::AddressLine
        && plans
            .first()
            .is_some_and(|plan| plan.house_number.is_some())
    {
        let kept = plans
            .iter()
            .map(|plan| plan.house_number.is_some())
            .collect::<Vec<_>>();
        let keep = |index: usize| kept[index];
        plans = filter_by(plans, keep);
        scores = filter_by(scores, keep);
        pieces = filter_by(pieces, keep);
        nestings = filter_by(nestings, keep);
        from_text = filter_by(from_text, keep);
    }
    let text_count = from_text.iter().take_while(|from| **from).count();
    Ok(Readings {
        plans,
        scores,
        pieces,
        nestings,
        explanation,
        text_count,
    })
}

pub(super) fn text_readings(
    tagger: &LatticeTagger,
    plans: Vec<QueryPlan>,
    scores: Vec<f32>,
    pieces: Vec<Vec<Tagged>>,
    nestings: Vec<PlaceNesting>,
    text_count: usize,
) -> (Vec<Reading>, Vec<Reading>, usize) {
    let mut readings = plans
        .into_iter()
        .zip(scores)
        .zip(pieces)
        .zip(nestings)
        .map(|(((plan, score), pieces), nesting)| Reading {
            text: plan.text(),
            plan,
            score,
            pieces,
            nesting,
        })
        .collect::<Vec<_>>();
    let extra = readings.split_off(text_count.min(readings.len()));
    let parsed = readings.len();
    for index in 0..parsed {
        if let Some(plan) = trim_plan(tagger, &readings[index].plan)
            && !readings.iter().any(|held| held.plan == plan)
        {
            readings.push(Reading {
                text: plan.text(),
                plan,
                score: readings[index].score,
                pieces: readings[index].pieces.clone(),
                nesting: readings[index].nesting,
            });
        }
    }
    (readings, extra, parsed)
}

pub(super) fn trim_plan(tagger: &LatticeTagger, plan: &QueryPlan) -> Option<QueryPlan> {
    let words = plan.subject_texts();
    if words.len() < 2 || tagger.names_street(&words) {
        return None;
    }
    let (start, end) = (1..words.len()).rev().find_map(|length| {
        (0..=words.len() - length)
            .map(|start| (start, start + length))
            .find(|&(start, end)| {
                let run = &words[start..end];
                run.iter()
                    .any(|word| !tagger.dictionaries().describes_street(word))
                    && tagger.names_street(run)
            })
    })?;
    let mut trimmed = plan.clone();
    let subject = std::mem::take(&mut trimmed.subject);
    let named = subject[start..end]
        .iter()
        .any(|word| !tagger.dictionaries().describes_street(&word.text));
    for (index, mut word) in subject.into_iter().enumerate() {
        if (start..end).contains(&index) {
            word.required = !named || !tagger.dictionaries().describes_street(&word.text);
            trimmed.subject.push(word);
        } else {
            trimmed.optional.push(word.text);
        }
    }
    Some(trimmed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Parses {
    All,
    AddressLine,
}

pub(super) struct Readings {
    pub(super) plans: Vec<QueryPlan>,
    pub(super) scores: Vec<f32>,
    pub(super) pieces: Vec<Vec<Tagged>>,
    pub(super) nestings: Vec<PlaceNesting>,
    pub(super) explanation: Option<Explanation>,
    pub(super) text_count: usize,
}

pub(super) fn clean_query(query: &str) -> String {
    let query = query.replace('\u{fffd}', "");
    let mut words = Vec::<String>::new();
    for word in query.split_whitespace() {
        let characters = word.chars().collect::<Vec<_>>();
        let mut piece = String::new();
        for (at, &character) in characters.iter().enumerate() {
            if at > 0 {
                let before = characters[at - 1];
                let run_before = characters[..at]
                    .iter()
                    .rev()
                    .take_while(|character| character.is_alphabetic())
                    .count();
                let run_after = characters[at..]
                    .iter()
                    .take_while(|character| character.is_alphabetic())
                    .count();
                let lower_before = characters[..at]
                    .iter()
                    .rev()
                    .take_while(|character| character.is_lowercase())
                    .count();
                let spaced = |character: char| {
                    use unicode_script::{Script, UnicodeScript};
                    !lattice::is_unspaced(character) && character.script() != Script::Hangul
                };
                let split = (before.is_alphabetic()
                    && spaced(before)
                    && character.is_ascii_digit()
                    && run_before >= 3)
                    || (before.is_ascii_digit()
                        && character.is_alphabetic()
                        && spaced(character)
                        && run_after >= 4
                        && !number_reading::is_french_suffix(&characters[at..at + run_after]))
                    || (before.is_lowercase() && character.is_uppercase() && lower_before >= 4);
                if split && !piece.is_empty() {
                    words.push(std::mem::take(&mut piece));
                }
            }
            piece.push(character);
        }
        if !piece.is_empty() {
            words.push(piece);
        }
    }
    let key = |word: &String| {
        word.chars()
            .filter(|character| character.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect::<String>()
    };
    let mut at = 0;
    while at < words.len() {
        let longest = (words.len() - at) / 2;
        let repeated = (2..=longest).rev().find(|&len| {
            (0..len).all(|offset| {
                let word = key(&words[at + offset]);
                !word.is_empty() && word == key(&words[at + len + offset])
            })
        });
        match repeated {
            Some(len) => {
                words.drain(at + len..at + 2 * len);
            }
            None => at += 1,
        }
    }
    words.join(" ")
}

fn written_country(tagger: &LatticeTagger, pieces: &[Tagged]) -> Option<(String, Range<usize>)> {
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

fn country_not_town(
    mut pieces: Vec<Tagged>,
    written: Option<(String, Range<usize>)>,
    parsed: Option<CountryCode>,
) -> Vec<Tagged> {
    if let Some((country, at)) = written
        && parsed.is_some_and(|parsed| parsed.as_str().eq_ignore_ascii_case(&country))
        && pieces[at.clone()]
            .iter()
            .all(|piece| piece.label == Label::Locality)
    {
        for piece in &mut pieces[at] {
            piece.label = Label::Country;
        }
    }
    pieces
}

#[derive(Debug, Clone)]
pub(super) struct Reading {
    pub(super) text: String,
    pub(super) plan: QueryPlan,
    pub(super) score: f32,
    pub(super) pieces: Vec<Tagged>,
    pub(super) nesting: PlaceNesting,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::test_corpus::*;

    fn tagged_plan(text: &str) -> Option<QueryPlan> {
        QueryPlan::from_tagged(&tagged(text), &[], &[], &[], |_| false)
    }

    #[test]
    fn a_query_is_read_once_unglued_and_without_replacement_characters() {
        assert_eq!(
            clean_query("191 Beaufort Street 191 Beaufort Street ACT 6000 AU"),
            "191 Beaufort Street ACT 6000 AU"
        );
        assert_eq!(
            clean_query("Site de Choranche2865 route des Grottes"),
            "Site de Choranche 2865 route des Grottes"
        );
        assert_eq!(clean_query("EmbarcadèreRue Haute"), "Embarcadère Rue Haute");
        assert_eq!(clean_query("rue de Beaus\u{fffd}jour"), "rue de Beausjour");
        assert_eq!(
            clean_query("116bis T5H 0W2 18th DeKalb"),
            "116bis T5H 0W2 18th DeKalb"
        );
        assert_eq!(
            clean_query("Zaragoza Zaragoza 50017"),
            "Zaragoza Zaragoza 50017"
        );
    }

    #[test]
    fn a_name_of_hangul_or_an_unspaced_script_keeps_its_numbers() {
        assert_eq!(
            clean_query("수성구 달구벌대로530길 145-2"),
            "수성구 달구벌대로530길 145-2"
        );
        assert_eq!(clean_query("東橄榄路4081号"), "東橄榄路4081号");
    }

    #[test]
    fn a_number_the_parser_labels_is_kept_with_its_designator_or_suffix() {
        let number = |text: &str| {
            let plan = tagged_plan(text).expect("plan");
            let plan = plan.with_base_house_number().unwrap_or(plan);
            (
                plan.house_number.map(|number| number.text),
                plan.number_kept,
            )
        };
        assert_eq!(
            number("116bis/house_number gracia/street barcelona/locality"),
            (Some("116".to_string()), true)
        );
        assert_eq!(
            number("no/house_number 2/house_number jalan/street stesen/street"),
            (Some("2".to_string()), true)
        );
        assert_eq!(
            number("lau/house_number 4/house_number 34a/house_number pham/street"),
            (Some("4".to_string()), true)
        );
        assert_eq!(
            number("12/house_number main/street street/street"),
            (Some("12".to_string()), false)
        );
        assert_eq!(number("near/house_number megha/street"), (None, false));
    }

    #[test]
    fn a_unit_is_read_from_a_letter_or_a_word_glued_to_the_number() {
        let unit = |text: &str| tagged_plan(text).expect("plan").unit;
        assert_eq!(
            unit("g/unit 9/house_number gore/street street/street").as_deref(),
            Some("g")
        );
        assert_eq!(
            unit("flat/unit b/unit 9/house_number gore/street street/street").as_deref(),
            Some("b")
        );
        assert_eq!(
            unit("g11/other 40/house_number rosedale/street road/street").as_deref(),
            Some("g11")
        );
        assert_eq!(
            unit("unit/unit 9/house_number gore/street street/street"),
            None
        );
        assert_eq!(
            unit("acme/other 40/house_number rosedale/street road/street"),
            None
        );
    }

    #[test]
    fn a_reading_whose_postcode_nothing_confirms_yields_to_one_confirmed() {
        let found = |confirmed: bool| Evidence {
            edits: 0,
            pass: Pass::Strict,
            confirmed,
            score: 2.0,
        };
        assert!(found(false).open());
        assert!(found(false).beaten_by(Pass::Strict));
        let house = Evidence {
            score: 1.0,
            ..found(true)
        };
        assert!(house.outweighs(found(false)));
        assert!(!found(true).open());
        let typo = Evidence {
            edits: 1,
            ..found(true)
        };
        assert!(typo.open());
        assert!(typo.beaten_by(Pass::Lenient));
    }

    #[test]
    fn plans_numbers_units_streets_and_places_from_labelled_tokens() {
        let plan = |text: &str| tagged_plan(text).expect("plan");
        let words = |words: &[&str]| words.iter().map(ToString::to_string).collect::<Vec<_>>();
        let part = |label: Label, words: &[&str]| ContextPart {
            label,
            words: words.iter().map(ToString::to_string).collect(),
            corrected: None,
            respelt: false,
            split: false,
        };

        let floor =
            plan("79/house_number wellington/street st/street w/street fl36/unit toronto/locality");
        assert_eq!(floor.house_number.as_ref().expect("number").text, "79");
        assert_eq!(
            floor.subject_texts(),
            words(&["wellington", "street", "west"])
        );
        assert_eq!(floor.unit.as_deref(), Some("fl36"));
        assert!(floor.optional.is_empty());
        assert_eq!(floor.context, [part(Label::Locality, &["toronto"])]);

        let unit = plan(
            "unit/unit 602/unit 670/house_number king/street st/street w/street \
             toronto/locality on/region m5v/postcode 1m9/postcode",
        );
        assert_eq!(unit.unit.as_deref(), Some("602"));
        assert!(unit.optional.is_empty());
        let unplaced = plan("unit/other 2/other 1/house_number balfour/street street/street");
        assert_eq!(unplaced.unit.as_deref(), Some("2"));
        assert!(unplaced.unplaced.is_empty());
        assert_eq!(unplaced.subject_texts(), words(&["balfour", "street"]));
        assert_eq!(
            unit.context,
            [
                part(Label::Locality, &["toronto"]),
                part(Label::Region, &["on"]),
                part(Label::Postcode, &["m5v", "1m9"]),
            ]
        );
        assert_eq!(unit.postcode().forms, ["m5v1m9"]);
        assert_eq!(
            unit.text(),
            "670 king street west unit 602, toronto, on, m5v 1m9"
        );
        assert_eq!(
            plan("306/unit 1333/house_number sheppard/street ave/street e/street")
                .house_number
                .expect("number")
                .text,
            "1333"
        );

        assert_eq!(
            plan("1000/house_number highway/street 7/street").subject_texts(),
            words(&["highway", "7"])
        );
        assert_eq!(
            plan("st/street clair/street ave/street w/street").subject_texts(),
            words(&["st", "clair", "avenue", "west"])
        );
        assert_eq!(
            plan("15/house_number the/street donway/street e/street").subject_texts(),
            words(&["the", "donway", "east"])
        );
        let german = plan("maximilianstr/street 5/house_number münchen/locality");
        assert_eq!(german.house_number.as_ref().expect("number").text, "5");
        assert_eq!(german.subject_texts(), words(&["maximilianstr"]));

        for (text, number, base) in [
            (
                "993/house_number 5/house_number bloor/street st/street",
                "993 5",
                993,
            ),
            (
                "1384/house_number 1/house_number 2/house_number queen/street",
                "1384 1 2",
                1384,
            ),
            ("407a/house_number yonge/street st/street", "407a", 407),
        ] {
            let plan = plan(text);
            let house = plan.house_number.as_ref().expect("number");
            assert_eq!((house.text.as_str(), house.base), (number, base), "{text}");
            let fallback = plan.with_base_house_number().expect("fallback");
            assert_eq!(
                fallback.house_number.expect("number").text,
                base.to_string()
            );
        }
        assert_eq!(
            plan("10/house_number king/street st/street").with_base_house_number(),
            None
        );
        for (text, number, rest) in [
            (
                "221/house_number b/house_number baker/street street/street",
                "221 b",
                &["b"][..],
            ),
            (
                "81/house_number к1/house_number вавилова/street",
                "81 к1",
                &["к1"][..],
            ),
            ("81к1/house_number вавилова/street", "81к1", &["81к1"][..]),
        ] {
            let compound = plan(text);
            let house = compound.house_number.as_ref().expect("number");
            assert_eq!(house.text, number, "{text}");
            assert!(compound.optional.is_empty(), "{text}");
            let short = compound.with_base_house_number().expect("short");
            assert_eq!(short.house_number.expect("number").base, house.base);
            assert_eq!(short.optional, words(rest), "{text}");
        }
        let slashed = plan("12/house_number 10/house_number king/street st/street");
        assert_eq!(slashed.house_number.expect("number").text, "12 10");

        let places = QueryPlan::from_tagged(
            &tagged("seaforth/locality huron/locality east/locality"),
            &[],
            &[],
            &[part(Label::Region, &["ontario"])],
            |_| false,
        )
        .expect("plan");
        assert_eq!(
            places.subject_texts(),
            words(&["seaforth", "huron", "east"])
        );
        assert_eq!(places.context, [part(Label::Region, &["ontario"])]);
        let number = plan("670/house_number");
        assert_eq!(
            (number.house_number.clone(), number.subject_texts()),
            (None, words(&["670"]))
        );
        assert!(QueryPlan::from_tagged(&[], &[], &[], &[], |_| false).is_none());
    }

    #[test]
    fn noise_around_an_address_leaves_the_address() {
        let searcher = TextSearcher::open(&*NUMBERS).expect("searcher");

        assert_eq!(
            answer(
                &searcher,
                "8600/house_number n/street main/street street/street suite/locality a/locality dayton/locality",
            )[0],
            "osm:node:1711"
        );
        assert_eq!(
            answer(
                &searcher,
                "7451/house_number warner/street ave/street ste/street g/street"
            )[0],
            "osm:node:1714"
        );
        assert_eq!(
            answer(&searcher, "5/house_number unit/street road/street")[0],
            "osm:node:1715"
        );

        let zip = answer_plan(
            &searcher,
            &reading_plan(
                &searcher,
                "8600/house_number n/street main/street street/street 45415/postcode 3457/postcode",
            ),
        );
        assert_eq!(zip[0].record.id, "osm:node:1711");
        assert_eq!(zip[0].features.postcode, Agreement::Agrees);

        let mail = reading_plan(
            &searcher,
            "1040/house_number w/street harrison/street street/street mail/street code/street 147/street",
        );
        assert!(answer_plan(&searcher, &mail).is_empty());
        let trimmed = trim_plan(&searcher.tagger, &mail).expect("trimmed");
        assert_eq!(
            answer_plan(&searcher, &trimmed)[0].record.id,
            "osm:node:1710"
        );
        assert!(
            trim_plan(&searcher.tagger, &trimmed).is_none(),
            "the whole street is one"
        );

        assert_eq!(
            answer(&searcher, "eibacher/street hauptstr/street 73/house_number"),
            ["osm:node:1712"]
        );

        let mangled = reading_plan(
            &searcher,
            "131/house_number impasse/street de/street la/street nor\u{fffd}a/street",
        );
        assert!(answer_plan(&searcher, &mangled).is_empty());
        let spellings = searcher
            .queries()
            .spellings(std::iter::once(&mangled))
            .expect("spellings");
        let spelt = spelt(&searcher.queries(), &mangled, &spellings).expect("spelt");
        let search = Search {
            query_words: &QueryWords::new("131 impasse de la nor\u{fffd}a"),
            filters: Filters::default(),
            focus: None,
            limit: 5,
        };
        let stated = searcher
            .judging()
            .placer()
            .resolve(&spelt, &[])
            .expect("stated places");
        let Judged { hits, .. } = searcher
            .search_plan(
                &spelt,
                &stated,
                Attempt::Scoped,
                &search,
                &Session::new(SEARCH_BUDGET),
                &mut |_, _, _, _| Ok(true),
            )
            .expect("search");
        assert_eq!(hits[0].record.id, "osm:node:1713");
        assert_eq!(typo_distance("\u{fffd}tretat", "etretat"), Some(1));
    }

    #[test]
    fn a_country_code_read_as_a_town_is_the_country() {
        let france = CountryCode::parse("FR");
        let read = tagged(
            "12/house_number rue/street paix/street lyon/locality 69002/postcode fr/locality",
        );
        let written = Some(("FR".to_string(), 5..6));
        let last = |pieces: Vec<Tagged>| pieces[5].label;
        assert_eq!(
            last(country_not_town(read.clone(), written.clone(), france)),
            Label::Country
        );
        assert_eq!(
            last(country_not_town(
                read.clone(),
                written.clone(),
                CountryCode::parse("CH")
            )),
            Label::Locality
        );
        let region =
            tagged("12/house_number rue/street paix/street lyon/locality 69002/postcode fr/region");
        assert_eq!(
            last(country_not_town(region, written, france)),
            Label::Region
        );
        assert_eq!(last(country_not_town(read, None, france)), Label::Locality);
    }
}
