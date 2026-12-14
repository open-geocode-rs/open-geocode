use super::{
    decode::{self, Lattice, Span},
    dictionary::Entry,
    features::by_name,
    *,
};

fn code(code: &str) -> CountryCode {
    CountryCode::parse(code).expect("country code")
}

fn entry(count: u64, country: &str) -> Entry {
    Entry {
        count,
        country: CountryCode::parse(country),
        levels: 0,
    }
}

fn dictionaries() -> Dictionaries {
    Dictionaries::from_entries([
        (Field::Street, "king street west", entry(400, "CA")),
        (Field::Street, "king street east", entry(300, "CA")),
        (Field::Street, "rue jules raimu", entry(10, "FR")),
        (Field::Locality, "toronto", entry(90_000, "CA")),
        (Field::Locality, "le mans", entry(5_000, "FR")),
        (Field::Region, "ontario", entry(100_000, "CA")),
        (Field::Region, "on", entry(80_000, "CA")),
        (Field::Country, "canada", entry(100_000, "CA")),
        (Field::Country, "ca", entry(100_000, "CA")),
        (Field::StreetType, "street", entry(1, "")),
        (Field::StreetType, "st", entry(1, "")),
        (Field::StreetType, "rue", entry(1, "")),
        (Field::StreetType, "str", entry(1, "")),
        (Field::Unit, "unit", entry(1, "")),
        (Field::Unit, "apt", entry(1, "")),
        (Field::Word, "king", entry(2, "")),
        (Field::Word, "street", entry(2, "")),
        (Field::Word, "west", entry(1, "")),
        (Field::Word, "east", entry(1, "")),
        (Field::Word, "toronto", entry(1, "")),
        (Field::Word, "rue", entry(1, "")),
        (Field::Word, "jules", entry(1, "")),
        (Field::Word, "raimu", entry(1, "")),
        (Field::Word, "le", entry(1, "")),
        (Field::Word, "mans", entry(1, "")),
        (Field::Word, "ontario", entry(1, "")),
        (Field::Word, "on", entry(1, "")),
        (Field::Word, "canada", entry(1, "")),
    ])
}

fn with_places(tagger: LatticeTagger, places: &[(&str, PlaceLayer, &[u32])]) -> LatticeTagger {
    let mut builder = places::Builder::default();
    for &(key, tier, extent) in places {
        let id = builder.add(
            places::Entry {
                row: Some(u64::from(builder.len() as u32)),
                point: [0, 0],
                bbox: [0, 0, 0, 0],
                parent: None,
                kind: places::Kind::Outline,
                tier: Some(tier),
                secondary: None,
                country: None,
                importance: 0,
                prominence: 0,
                reach: 0,
            },
            extent.to_vec(),
        );
        builder.name(key.to_string(), id);
    }
    let dir = crate::test_support::TempDir::new("lattice-places");
    let path = dir.join("table.places");
    builder.write(&path, 1).expect("write");
    tagger.with_places(Arc::new(places::Reader::open(&path, 1).expect("open")))
}

fn verdict(tagger: &LatticeTagger, lattice: &Lattice, path: &decode::Path) -> Verdict {
    tagger.nesting(lattice).of(path)
}

fn tagger() -> LatticeTagger {
    LatticeTagger::new(dictionaries(), Weights::built_in())
}

fn lattice_of(tagger: &LatticeTagger, text: &str) -> Lattice {
    tagger.lattice(&Tokens::new(text), &Suppression::default())
}

fn span_features(lattice: &Lattice, start: usize, end: usize) -> &[u32] {
    &lattice
        .spans
        .iter()
        .find(|span| (span.start, span.end) == (start, end))
        .expect("span")
        .features
}

fn labels(tagged: &[Tagged]) -> Vec<Label> {
    tagged.iter().map(|tagged| tagged.label).collect()
}

#[test]
fn tokens_are_the_index_words_with_the_field_breaks_between_them() {
    let tokens = Tokens::new("Unit 602, 670 King St. W;Toronto\nON M5V-1M9");
    assert_eq!(
        tokens.words,
        [
            "unit", "602", "670", "king", "st", "w", "toronto", "on", "m5v", "1m9"
        ]
    );
    assert_eq!(
        tokens.breaks,
        [
            false, false, true, false, false, false, true, true, false, false
        ]
    );
    assert_eq!(
        tokens.words.join(" "),
        crate::util::fold::search_key("Unit 602, 670 King St. W;Toronto\nON M5V-1M9").unwrap()
    );
    assert_eq!(Tokens::new(", toronto").breaks, [false]);
    assert!(Tokens::new(" ,; ").is_empty());
}

#[test]
fn the_lattice_has_every_token_and_the_spans_the_dictionaries_know() {
    let tagger = tagger();
    let tokens = Tokens::new("670 king st w toronto on m5v 1m9");
    let lattice = tagger.lattice(&tokens, &Suppression::default());
    let spans = lattice
        .spans
        .iter()
        .map(|span| (span.start, span.end))
        .collect::<Vec<_>>();
    for index in 0..tokens.len() {
        assert!(spans.contains(&(index, index + 1)), "token {index}");
    }
    assert!(spans.contains(&(1, 4)), "{spans:?}");
    assert!(spans.contains(&(6, 8)), "{spans:?}");
    assert!(!spans.contains(&(0, 2)), "{spans:?}");
    assert_eq!(lattice.candidates[0], code("CA"));
    assert!(lattice.candidates.len() <= 3);
}

#[test]
fn spans_the_pack_does_not_explain_as_places_or_postcodes_say_so() {
    let tagger = tagger();
    let lattice = lattice_of(&tagger, "670 nowhere toronto m5v 1m9");
    let features = |start, end| span_features(&lattice, start, end);
    let [no_locality, no_region, no_country, no_postcode] =
        ["no_locality", "no_region", "no_country", "no_postcode"]
            .map(|name| by_name(&format!("grounding:{name}")));
    for feature in [no_locality, no_region, no_country, no_postcode] {
        assert!(features(1, 2).contains(&feature));
    }
    assert!(!features(2, 3).contains(&no_locality), "a known locality");
    assert!(features(2, 3).contains(&no_region), "but no region");
    assert!(!features(3, 5).contains(&no_postcode), "a postcode pattern");
    assert!(features(3, 5).contains(&no_locality));
}

#[test]
fn hidden_dictionary_hits_leave_only_the_token_spans() {
    let tagger = tagger();
    let tokens = Tokens::new("670 king street west");
    let mut suppression = Suppression::default();
    suppression.hide(Field::Street, 1, 4);
    let lattice = tagger.lattice(&tokens, &suppression);
    assert!(lattice.spans.iter().all(|span| span.end - span.start == 1));
}

#[test]
fn a_run_of_glued_characters_is_an_edge_whatever_its_length() {
    let tagger = tagger();
    let tokens = Tokens::new("み な と み ら い, 神奈川県横浜市西区みなとみらい");
    let units = Units::of(&tokens);
    assert_eq!(units.runs(), [(0, 6), (6, 21)]);
    let lattice = tagger.lattice(&tokens, &Suppression::default());
    let spans = lattice
        .spans
        .iter()
        .map(|span| (span.start, span.end))
        .collect::<Vec<_>>();
    assert!(spans.contains(&(0, 6)), "{spans:?}");
    assert!(spans.contains(&(6, 21)), "{spans:?}");
    assert!(
        span_features(&lattice, 6, 21)
            .iter()
            .any(|id| features::name(*id).starts_with("affix:suffix4:")),
        "the run carries its affixes"
    );
}

#[test]
fn fuzzy_lookup_corrects_long_unknown_words_only() {
    let tagger = tagger();
    let lookup = |field: Field, word: &str| {
        let info = features::TokenInfo::new(word, tagger.dictionaries());
        tagger.lookup(field, &mut SpanKey::new(word.to_string(), &[info]))
    };
    let (hit, name) = lookup(Field::Locality, "torontoo").expect("one edit from toronto");
    assert_eq!(name.as_deref(), Some("toronto"));
    assert_eq!(hit.distance, 1);
    assert_eq!(hit.entry.country, Some(code("CA")));
    assert!(lookup(Field::Street, "kng").is_none());
    assert!(lookup(Field::Locality, "king").is_none());
    assert!(lookup(Field::Locality, "roronto").is_none());
    let tagger = LatticeTagger::new(
        Dictionaries::from_entries([(Field::Locality, "千代田区", entry(10, "JP"))]),
        Weights::built_in(),
    );
    let info = |word: &str| features::TokenInfo::new(word, tagger.dictionaries());
    let span = ["千", "代", "田", "町"].map(info);
    assert!(
        tagger
            .lookup(Field::Locality, &mut SpanKey::new("千代田町".into(), &span))
            .is_none()
    );
}

#[test]
fn a_toy_model_decodes_the_best_labelling() {
    use Label::*;
    let mut weights = Weights::zero();
    let set = |weights: &mut Weights, feature: &str, label: Label, value: f32| {
        weights.edge[by_name(feature) as usize * decode::LABELS + label as usize] = value;
    };
    set(&mut weights, "shape:digits", HouseNumber, 2.0);
    set(&mut weights, "shape:alpha", Street, 1.0);
    set(&mut weights, "span_tokens:2", Locality, 2.5);
    let span = |start, end, feature: &str| Span {
        start,
        end,
        features: vec![by_name(feature)],
        country_features: Vec::new(),
    };
    let lattice = Lattice::new(
        Units::of(&Tokens::from_words(&["12", "main"])),
        vec![
            span(0, 1, "shape:digits"),
            span(1, 2, "shape:alpha"),
            span(0, 2, "span_tokens:2"),
        ],
        Vec::new(),
    );
    let paths = decode::best(&lattice, &weights, 3, None);
    assert_eq!(paths[0].labels(&lattice), [HouseNumber, Street]);
    assert_eq!(paths[0].score, 3.0);
    assert_eq!(paths[1].labels(&lattice), [Locality, Locality]);
    assert_eq!(paths[1].score, 2.5);
    weights.global[(HouseNumber as usize) * decode::STATES + Street as usize] = -1.0;
    let paths = decode::best(&lattice, &weights, 1, None);
    assert_eq!(paths[0].labels(&lattice), [Locality, Locality]);
}

#[test]
fn n_best_paths_are_distinct_labellings_best_first() {
    let tagger = tagger();
    let parses = tagger.parse("670 king st w toronto");
    assert_eq!(parses.len(), N_BEST);
    for pair in parses.windows(2) {
        assert!(pair[0].score >= pair[1].score);
        assert_ne!(labels(&pair[0].tokens), labels(&pair[1].tokens));
    }
    let lattice = lattice_of(&tagger, "670 king st w toronto");
    let gold = labels(&parses[1].tokens);
    let forced = decode::decode_gold(&lattice, tagger.weights(), parses[1].country, 1, &gold);
    assert_eq!(forced[0].labels(&lattice), gold);
    assert!((forced[0].score - parses[1].score).abs() < 1e-4);
}

#[test]
fn a_query_pointing_to_a_country_is_read_as_that_country_only() {
    let tagger = tagger();
    let parses = tagger.parse("670 king st w toronto");
    assert!(!parses.is_empty());
    assert!(
        parses
            .iter()
            .all(|parsed| parsed.country == Some(code("CA")))
    );
    let parses = tagger.parse("12 nowhere lane");
    assert!(parses.iter().all(|parsed| parsed.country.is_none()));
}

#[test]
fn labellings_whose_places_do_not_nest_are_kept_and_marked_apart() {
    use Label::*;
    let tagger = with_places(
        LatticeTagger::new(
            Dictionaries::from_entries([
                (Field::Region, "愛知県", entry(200_000, "JP")),
                (Field::Region, "京都府", entry(100_000, "JP")),
                (Field::Locality, "名古屋市", entry(90_000, "JP")),
                (Field::Locality, "京都市", entry(60_000, "JP")),
            ]),
            Weights::built_in(),
        ),
        &[
            ("愛知県", PlaceLayer::Region, &[1, 2]),
            ("名古屋市", PlaceLayer::Locality, &[2]),
            ("京都府", PlaceLayer::Region, &[3, 4]),
            ("京都市", PlaceLayer::Locality, &[4]),
        ],
    );
    let read = |query: &str| {
        tagger
            .parse(query)
            .into_iter()
            .map(|parsed| {
                let pieces = parsed
                    .pieces
                    .into_iter()
                    .map(|piece| (piece.token, piece.label))
                    .collect::<Vec<_>>();
                (pieces, parsed.nesting)
            })
            .collect::<Vec<_>>()
    };
    let city_and_region =
        |city: &str, region: &str| vec![(city.to_string(), Locality), (region.to_string(), Region)];
    assert_eq!(
        read("名古屋市, 愛知県")[0],
        (city_and_region("名古屋市", "愛知県"), PlaceNesting::Nested)
    );
    let parses = read("京都市, 愛知県");
    assert!(
        parses.contains(&(city_and_region("京都市", "愛知県"), PlaceNesting::Apart)),
        "{parses:?}"
    );
    let lattice = lattice_of(&tagger, "愛知県, 名古屋市, 京都府");
    let path = |gold: &[Label]| {
        let gold = lattice.units.expand(gold);
        decode::decode_gold(&lattice, tagger.weights(), Some(code("JP")), 1, &gold).remove(0)
    };
    let well_formed = |gold: &[Label]| LatticeTagger::is_well_formed(&lattice, &path(gold));
    assert!(well_formed(&[Region, Locality, Other]));
    assert!(!well_formed(&[Region, Locality, Region]));
    assert!(!well_formed(&[Region, Other, Region]));
    assert!(well_formed(&[Region, Locality, Locality]));
    assert_eq!(
        verdict(&tagger, &lattice, &path(&[Region, Locality, Locality])).nesting,
        PlaceNesting::Apart
    );
}

#[test]
fn a_place_written_twice_nests_with_itself() {
    use Label::*;
    let tagger = with_places(
        LatticeTagger::new(
            Dictionaries::from_entries([
                (Field::Region, "berlin", entry(100_000, "DE")),
                (Field::Locality, "berlin", entry(90_000, "DE")),
            ]),
            Weights::built_in(),
        ),
        &[("berlin", PlaceLayer::Region, &[9])],
    );
    let lattice = lattice_of(&tagger, "berlin, berlin");
    let gold = lattice.units.expand(&[Locality, Region]);
    let path = decode::decode_gold(&lattice, tagger.weights(), Some(code("DE")), 1, &gold);
    assert_eq!(
        verdict(&tagger, &lattice, &path[0]).nesting,
        PlaceNesting::Nested
    );
}

#[test]
fn a_town_nests_with_the_region_group_of_its_region() {
    use Label::*;
    let tagger = with_places(
        LatticeTagger::new(
            Dictionaries::from_entries([
                (Field::Region, "new england", entry(100_000, "US")),
                (Field::Locality, "exeter", entry(9_000, "US")),
            ]),
            Weights::built_in(),
        ),
        &[
            ("new england", PlaceLayer::Region, &[1, 2, 3]),
            ("exeter", PlaceLayer::Locality, &[2]),
            ("rhode island", PlaceLayer::Region, &[2, 3]),
        ],
    );
    let lattice = lattice_of(&tagger, "exeter, new england");
    let nesting = |gold: &[Label]| {
        let gold = lattice.units.expand(gold);
        let path = decode::decode_gold(&lattice, tagger.weights(), Some(code("US")), 1, &gold);
        verdict(&tagger, &lattice, &path[0]).nesting
    };
    assert_eq!(nesting(&[Locality, Region, Region]), PlaceNesting::Nested);
    assert_eq!(nesting(&[Locality, Other, Other]), PlaceNesting::Unchecked);
}

fn banded(
    tagger: &LatticeTagger,
    query: &str,
    country: &str,
    golds: &[(&[Label], f32)],
) -> Vec<(usize, PlaceNesting)> {
    let lattice = lattice_of(tagger, query);
    let mut readings = golds
        .iter()
        .enumerate()
        .map(|(index, (gold, score))| {
            let gold = lattice.units.expand(gold);
            let path =
                decode::decode_gold(&lattice, tagger.weights(), Some(code(country)), 1, &gold)
                    .remove(0);
            let verdict = verdict(tagger, &lattice, &path);
            ParsedQuery {
                tokens: vec![Tagged {
                    token: index.to_string(),
                    label: Label::Other,
                }],
                pieces: Vec::new(),
                corrections: Vec::new(),
                country: path.country,
                score: *score,
                nesting: verdict.nesting,
                towns_apart: verdict.towns_apart,
            }
        })
        .collect::<Vec<_>>();
    LatticeTagger::band(&mut readings);
    readings
        .iter()
        .map(|reading| {
            (
                reading.tokens[0].token.parse().expect("an index"),
                reading.nesting,
            )
        })
        .collect()
}

#[test]
fn a_reading_with_a_wrong_region_keeps_its_place_by_score() {
    use Label::*;
    let tagger = with_places(
        LatticeTagger::new(
            Dictionaries::from_entries([
                (Field::Region, "愛知県", entry(200_000, "JP")),
                (Field::Region, "京都府", entry(100_000, "JP")),
                (Field::Locality, "名古屋市", entry(90_000, "JP")),
            ]),
            Weights::built_in(),
        ),
        &[
            ("愛知県", PlaceLayer::Region, &[1, 2]),
            ("名古屋市", PlaceLayer::Locality, &[2]),
            ("京都府", PlaceLayer::Region, &[3]),
        ],
    );
    let wrong_region: &[Label] = &[Locality, Region];
    let unchecked: &[Label] = &[Other, Region];
    assert_eq!(
        banded(
            &tagger,
            "名古屋市, 京都府",
            "JP",
            &[(wrong_region, 10.0), (unchecked, 5.0)]
        ),
        [(0, PlaceNesting::Apart), (1, PlaceNesting::Unchecked)]
    );
}

#[test]
fn a_street_split_into_towns_comes_after_a_reading_whose_places_nest() {
    use Label::*;
    let tagger = with_places(
        LatticeTagger::new(
            Dictionaries::from_entries([
                (Field::Locality, "otter", entry(500, "CA")),
                (Field::Locality, "georgina", entry(9_000, "CA")),
                (Field::Region, "ontario", entry(100_000, "CA")),
            ]),
            Weights::built_in(),
        ),
        &[
            ("otter", PlaceLayer::Locality, &[11]),
            ("georgina", PlaceLayer::Locality, &[12]),
            ("ontario", PlaceLayer::Region, &[12, 13]),
        ],
    );
    let split: &[Label] = &[HouseNumber, Locality, Street, Locality, Region];
    let nested: &[Label] = &[HouseNumber, Street, Street, Locality, Region];
    assert_eq!(
        banded(
            &tagger,
            "21 otter cove, georgina, ontario",
            "CA",
            &[(split, 10.0), (nested, 5.0)]
        ),
        [(1, PlaceNesting::Nested), (0, PlaceNesting::Apart)]
    );
}

#[test]
fn a_town_sharing_its_name_with_a_neighbourhood_elsewhere_is_checked_for_nesting() {
    use crate::record::{
        ObjectType,
        PlaceLayer::{Locality as Town, Neighbourhood, Region as State},
    };
    use crate::search::test_corpus::{address_record, chain, corpus, place, write_located};
    let enclosed = |tiers: &[(PlaceLayer, u64)], enclosing: &[u64]| {
        let mut context = chain(tiers).expect("a chain");
        context.enclosing = enclosing.to_vec();
        Some(context)
    };
    let dir = corpus("lattice-namesake-town", |writer| {
        let region = |writer: &mut _, name: &str, id: i64, at: [f64; 2]| {
            place(writer, State, name, ObjectType::Relation, id, at, None)
        };
        let indiana = region(writer, "Indiana", 1, [-86.1, 39.8]);
        let ohio = region(writer, "Ohio", 2, [-83.0, 40.0]);
        let utah = region(writer, "Utah", 3, [-111.9, 40.6]);
        let town = place(
            writer,
            Town,
            "Columbus",
            ObjectType::Relation,
            4,
            [-85.92, 39.2],
            enclosed(&[(State, indiana)], &[indiana]),
        );
        let namesake = place(
            writer,
            Neighbourhood,
            "Columbus",
            ObjectType::Node,
            5,
            [-83.1, 40.1],
            enclosed(&[(State, ohio)], &[ohio]),
        );
        let mut house = |id: u64, region: &str, at: [f64; 2], context| {
            let mut record = address_record(
                &format!("osm:node:{id}"),
                "100",
                "Main Street",
                Some("Columbus"),
                None,
            );
            record.address.region = Some(region.to_string());
            write_located(writer, record, at, context);
        };
        house(
            10,
            "Indiana",
            [-85.92, 39.2],
            enclosed(&[(State, indiana), (Town, town)], &[town, indiana]),
        );
        house(
            11,
            "Ohio",
            [-83.1, 40.1],
            enclosed(&[(State, ohio), (Neighbourhood, namesake)], &[ohio]),
        );
        house(
            12,
            "Utah",
            [-111.9, 40.6],
            enclosed(&[(State, utah)], &[utah]),
        );
    });
    let searcher = crate::search::TextSearcher::open(&dir).expect("searcher");
    let opened = LatticeTagger::open(&dir).expect("tagger");
    for tagger in [searcher.tagger(), &opened] {
        let read = |text: &str| {
            let lattice = lattice_of(tagger, text);
            let gold = lattice.units.expand(&[
                Label::HouseNumber,
                Label::Street,
                Label::Street,
                Label::Locality,
                Label::Region,
            ]);
            let path = decode::decode_gold(&lattice, tagger.weights(), None, 1, &gold).remove(0);
            verdict(tagger, &lattice, &path)
        };
        let verdict = |nesting, towns_apart| Verdict {
            nesting,
            towns_apart,
        };
        assert_eq!(
            read("100 main street, columbus, indiana"),
            verdict(PlaceNesting::Nested, false)
        );
        assert_eq!(
            read("100 main street, columbus, ohio"),
            verdict(PlaceNesting::Nested, false),
            "the neighbourhood of that name lies in Ohio"
        );
        assert_eq!(
            read("100 main street, columbus, utah"),
            verdict(PlaceNesting::Apart, false),
            "a town with ids stated with the wrong region keeps its place by score"
        );
    }
}

#[test]
fn a_town_without_an_id_comes_after_a_reading_whose_places_nest() {
    use Label::*;
    let tagger = with_places(
        LatticeTagger::new(
            Dictionaries::from_entries([
                (Field::Locality, "corbeil", entry(500, "CA")),
                (Field::Locality, "montreal", entry(90_000, "CA")),
                (Field::Region, "qc", entry(100_000, "CA")),
                (Field::Country, "canada", entry(100_000, "CA")),
            ]),
            Weights::built_in(),
        ),
        &[
            ("corbeil", PlaceLayer::Locality, &[21]),
            ("qc", PlaceLayer::Region, &[22]),
            ("canada", PlaceLayer::Country, &[21, 22]),
        ],
    );
    let unverified: &[Label] = &[HouseNumber, Locality, Locality, Region, Country];
    let nested: &[Label] = &[HouseNumber, Street, Locality, Region, Country];
    assert_eq!(
        banded(
            &tagger,
            "169 corbeil, montreal, qc, canada",
            "CA",
            &[(unverified, 10.0), (nested, 5.0)]
        ),
        [(1, PlaceNesting::Nested), (0, PlaceNesting::Apart)]
    );
}

#[test]
fn built_in_weights_read_common_address_shapes() {
    use Label::*;
    let tagger = tagger();
    for (query, expected) in [
        (
            "670 king st w toronto",
            vec![HouseNumber, Street, Street, Street, Locality],
        ),
        (
            "unit 602 670 king st w toronto on m5v 1m9",
            vec![
                Unit,
                Unit,
                HouseNumber,
                Street,
                Street,
                Street,
                Locality,
                Region,
                Postcode,
                Postcode,
            ],
        ),
        (
            "80 rue jules raimu le mans 72100",
            vec![
                HouseNumber,
                Street,
                Street,
                Street,
                Locality,
                Locality,
                Postcode,
            ],
        ),
        ("maximilianstr 5", vec![Street, HouseNumber]),
    ] {
        assert_eq!(labels(&tagger.tag(query)), expected, "{query}");
    }
}

#[test]
fn a_query_ending_in_its_country_is_read_as_the_words_before_it_and_the_country() {
    let tagger = tagger();
    let without = tagger.parse("670 king st w toronto on m5v 1m9");
    let with = tagger.parse("670 king st w toronto on m5v 1m9 ca");
    let expected = labels(&without[0].tokens)
        .into_iter()
        .chain([Label::Country])
        .collect::<Vec<_>>();
    assert!(
        with.iter()
            .any(|reading| labels(&reading.tokens) == expected),
        "{with:?}"
    );
    assert!(with.len() <= N_BEST);
    for reading in &with {
        assert_eq!(reading.pieces.len(), reading.corrections.len());
        assert_eq!(reading.tokens.len(), 9);
    }
    assert_eq!(
        tagger.parse("canada"),
        tagger.parse_tokens(&Tokens::new("canada"), N_BEST)
    );
    assert_eq!(
        tagger.parse("670 king st w toronto"),
        tagger.parse_tokens(&Tokens::new("670 king st w toronto"), N_BEST)
    );
}

#[test]
fn a_number_after_the_number_sign_is_a_unit() {
    let tagger = tagger();
    for query in [
        "1700 District Ave #300, Burlington, MA",
        "1700 District Ave # 300, Burlington, MA",
    ] {
        let best = &tagger.parse(query)[0];
        assert_eq!(
            best.words(Label::HouseNumber).collect::<Vec<_>>(),
            ["1700"],
            "{query}"
        );
        assert_eq!(
            best.words(Label::Unit).collect::<Vec<_>>(),
            ["300"],
            "{query}"
        );
    }
    let best = &tagger.parse("District Ave #300, Burlington, MA")[0];
    assert!(best.words(Label::HouseNumber).next().is_none());
    assert_eq!(best.words(Label::Unit).collect::<Vec<_>>(), ["300"]);

    assert_eq!(
        super::after_number_sign("#5 Main St"),
        [false, false, false]
    );
    assert_eq!(
        super::after_number_sign("5 Main St #"),
        [false, false, false]
    );
    assert_eq!(
        super::after_number_sign("5 Main St, #2"),
        [false, false, false, true]
    );
    assert_eq!(
        super::after_number_sign("5 Main St #-2"),
        [false, false, false, false]
    );
}

#[test]
fn queries_without_words_tag_nothing() {
    let tagger = tagger();
    assert!(tagger.tag("").is_empty());
    assert!(tagger.parse(" , ").is_empty());
    let empty = LatticeTagger::new(Dictionaries::empty(), Weights::built_in());
    assert_eq!(empty.tag("670 king street").len(), 3);
}

#[test]
fn weights_round_trip_and_refuse_other_layouts() {
    let mut weights = Weights::built_in();
    let mut table = vec![0.0; decode::STATES * decode::STATES];
    table[3] = 1.5;
    weights.countries.insert(code("CA"), table);
    let bytes = weights.to_bytes();
    assert_eq!(Weights::from_bytes(&bytes).expect("round trip"), weights);
    assert!(weights.knows(code("CA")) && !weights.knows(code("FR")));
    assert_eq!(
        weights.transitions(Some(code("CA"))).get(0, 3),
        weights.global[3] + 1.5
    );

    let mut other_schema = bytes.clone();
    other_schema[12] ^= 1;
    assert!(Weights::from_bytes(&other_schema).is_err());
    assert!(Weights::from_bytes(&bytes[..bytes.len() - 1]).is_err());
    assert!(Weights::from_bytes(b"not weights").is_err());
}

#[test]
fn a_number_written_in_parts_is_one_house_number() {
    use Label::*;
    let tagger = tagger();
    let tokens = Tokens::new("1384 1/2 Queen St, 306-1333 King");
    assert_eq!(
        tokens.joiners,
        [None, None, Some('/'), None, None, None, Some('-'), None]
    );
    for (query, expected) in [
        (
            "1384 1/2 queen st e",
            vec![
                HouseNumber,
                HouseNumber,
                HouseNumber,
                Street,
                Street,
                Street,
            ],
        ),
        (
            "993.5 king st w",
            vec![HouseNumber, HouseNumber, Street, Street, Street],
        ),
        (
            "306-1333 king st w",
            vec![Unit, HouseNumber, Street, Street, Street],
        ),
    ] {
        let parsed = tagger.parse(query);
        assert_eq!(labels(&parsed[0].tokens), expected, "{query}: {parsed:?}");
    }
}

fn unit_shape(text: &str) -> (Vec<String>, Vec<bool>, Vec<bool>, Vec<Option<char>>) {
    let units = Units::of(&Tokens::new(text));
    (
        units.tokens.words,
        units.glued,
        units.tokens.breaks,
        units.tokens.joiners,
    )
}

fn unit_labels(tagger: &LatticeTagger, text: &str) -> Vec<Vec<Label>> {
    let lattice = lattice_of(tagger, text);
    decode::best(&lattice, tagger.weights(), N_BEST, None)
        .iter()
        .map(|path| path.labels(&lattice))
        .collect()
}

#[test]
fn spaced_and_unspaced_writing_are_the_same_units_and_labels() {
    let tagger = LatticeTagger::new(
        Dictionaries::from_entries([
            (Field::Region, "愛知県", entry(200_000, "JP")),
            (Field::Locality, "名古屋市", entry(90_000, "JP")),
            (Field::Locality, "中区", entry(9_000, "JP")),
            (Field::Locality, "4丁目", entry(30_000, "JP")),
            (Field::Poi, "アニメイト", entry(40, "JP")),
            (Field::Street, "ถนนสุขุมวิท", entry(500, "TH")),
            (Field::Locality, "ວຽງຈັນ", entry(500, "LA")),
            (Field::Locality, "ភ្នំពេញ", entry(500, "KH")),
            (Field::Locality, "ရန်ကုန်", entry(500, "MM")),
        ]),
        Weights::built_in(),
    );
    for forms in [
        &[
            "愛知県名古屋市中区栄4丁目5番2号",
            "愛知県 名古屋市 中区 栄 ４丁目 5番2号",
            "愛 知 県 名 古 屋 市 中 区 栄 ４ 丁 目 5 番 2 号",
            "愛知県 名古屋市 中区 栄 4 丁目 5 番 2 号",
        ][..],
        &["４丁目", "４ 丁目", "４ 丁 目", "4丁目"],
        &["5番2号", "5 番 2 号"],
        &["とうきょうとちよだく1", "と う きょう と ち よ だ く 1"],
        &["アニメイト福岡天神3階", "ア ニ メ イ ト 福 岡 天 神 3 階"],
        &["ｱﾆﾒｲﾄ2", "ｱ ﾆ ﾒ ｲ ﾄ 2"],
        &["ถนนสุขุมวิท 15", "ถ น น ส ุ ข ุ ม ว ิ ท 15"],
        &["ນະຄອນຫຼວງວຽງຈັນ 3", "ນ ະ ຄ ອ ນ ຫ ຼ ວ ງ ວ ຽ ງ ຈ ັ ນ 3"],
        &["ភ្នំពេញ 12", "ភ្ ន ំ ព េ ញ 12"],
        &["ရန်ကုန် 7", "ရ န် က ု န် 7"],
    ] {
        let expected = unit_shape(forms[0]);
        let pieces = |text: &str| {
            tagger
                .parse(text)
                .into_iter()
                .map(|parsed| parsed.pieces)
                .collect::<Vec<_>>()
        };
        for form in &forms[1..] {
            assert_eq!(unit_shape(form), expected, "{form} as {}", forms[0]);
            assert_eq!(pieces(form), pieces(forms[0]), "{form}");
            assert_eq!(
                unit_labels(&tagger, form),
                unit_labels(&tagger, forms[0]),
                "{form}"
            );
        }
    }
    assert_eq!(dictionary_key("5 番 2 号"), dictionary_key("５番２号"));
}

#[test]
fn units_map_labels_back_to_tokens_and_written_words() {
    use Label::*;
    let units = Units::of(&Tokens::new("東京都千代田区 2"));
    let labels = [
        Region,
        Region,
        Region,
        Locality,
        Locality,
        Locality,
        Locality,
        HouseNumber,
    ];
    assert_eq!(units.collapse(&labels), [Locality, HouseNumber]);
    assert_eq!(
        units.expand(&[Street, HouseNumber]),
        [Street; 7]
            .iter()
            .copied()
            .chain([HouseNumber])
            .collect::<Vec<_>>()
    );
    let mut segments = (0..3)
        .map(|unit| (unit, unit + 1, Region))
        .collect::<Vec<_>>();
    segments.extend([(3, 7, Locality), (7, 8, HouseNumber)]);
    let pieces = units.pieces(&segments);
    assert_eq!(
        pieces
            .iter()
            .map(|piece| (piece.token.as_str(), piece.label))
            .collect::<Vec<_>>(),
        [
            ("東京都", Region),
            ("千代田区", Locality),
            ("2", HouseNumber)
        ]
    );
    let names = Units::of(&Tokens::new("千代田区丸の内"));
    let segments = [
        (0, 4, Locality),
        (4, 5, Locality),
        (5, 6, Locality),
        (6, 7, Locality),
    ];
    let words = names
        .pieces(&segments)
        .into_iter()
        .map(|piece| piece.token)
        .collect::<Vec<_>>();
    assert_eq!(words, ["千代田区", "丸の内"]);
    let spaced = Units::of(&Tokens::new("100-0005 king st"));
    let segments = [(0, 2, Postcode), (2, 4, Street)];
    let words = spaced
        .pieces(&segments)
        .into_iter()
        .map(|piece| piece.token)
        .collect::<Vec<_>>();
    assert_eq!(words, ["100", "0005", "king", "st"]);
    let tie = Units::of(&Tokens::new("丸の内二丁"));
    assert_eq!(
        tie.collapse(&[Street, Street, Locality, Locality, Other]),
        [Street]
    );
}

#[test]
fn names_of_unspaced_scripts_are_found_however_they_are_spaced() {
    use Label::*;
    let tagger = LatticeTagger::new(
        Dictionaries::from_entries([
            (Field::Region, "東京都", entry(200_000, "JP")),
            (Field::Locality, "千代田区", entry(5_000, "JP")),
            (Field::Locality, "丸の内", entry(300, "JP")),
        ]),
        Weights::built_in(),
    );
    for query in [
        "東京都千代田区丸の内",
        "東京都 千代田区 丸の内",
        "東 京 都 千 代 田 区 丸 の 内",
    ] {
        let parsed = &tagger.parse(query)[0];
        assert_eq!(
            parsed
                .pieces
                .iter()
                .map(|piece| (piece.token.as_str(), piece.label))
                .collect::<Vec<_>>(),
            [
                ("東京都", Region),
                ("千代田区", Locality),
                ("丸の内", Locality)
            ],
            "{query}: {parsed:?}"
        );
    }
}

#[test]
fn every_token_of_the_normalized_query_gets_one_label_in_order() {
    let tagger = tagger();
    for query in [
        "東京都千代田区丸の内2-7-2",
        "千代田区 丸の内 2-7-2",
        "100-0005 東京都千代田区丸の内二丁目7番2号",
        "丸の内 2-7-2 千代田区 東京都",
        "tokyo chiyoda marunouchi 2-7-2",
        "東 京 都 千 代 田 区 丸 の 内 2 7 2",
        "Unit 602, 670 King St. W;Toronto\nON M5V-1M9",
        "กรุงเทพมหานคร 10200",
    ] {
        let normalized = crate::util::fold::search_key(query).unwrap();
        let tagged = tagger.tag(query);
        assert_eq!(
            tagged
                .iter()
                .map(|tagged| tagged.token.as_str())
                .collect::<String>(),
            normalized.split_whitespace().collect::<String>(),
            "{query}"
        );
    }
}

#[test]
fn a_span_known_only_as_a_street_alias_is_evidence_of_a_street() {
    let dictionaries = Dictionaries::from_entries([
        (Field::StreetBare, "pintor ribera", entry(3, "ES")),
        (Field::StreetTail, "lokietka", entry(2, "PL")),
        (Field::Street, "lokietka street", entry(1, "PL")),
    ]);
    let tagger = LatticeTagger::new(dictionaries, Weights::zero());
    let lattice = lattice_of(&tagger, "pintor ribera 5 lokietka");
    let features = |start, end| span_features(&lattice, start, end);
    let [bare, tail] = ["bare", "tail"].map(|name| by_name(&format!("street_alias:{name}")));
    assert!(features(0, 2).contains(&bare));
    assert!(!features(0, 2).contains(&tail));
    assert!(features(3, 4).contains(&tail));
    assert!(!features(3, 4).contains(&bare));
    assert!(
        !features(0, 1).contains(&bare),
        "a word of the alias is no alias"
    );
}

#[test]
fn vocabulary_phrases_are_spans_and_tell_their_neighbours() {
    let dictionaries = Dictionaries::from_entries(
        dictionary::vocabulary("post office box|po box|p o box\n私 書 箱|shishobako")
            .iter()
            .map(|(key, entry)| (Field::PoBox, key.as_str(), *entry)),
    );
    let tagger = LatticeTagger::new(dictionaries, Weights::zero());
    let has = |lattice: &Lattice, start, end, feature: &str| {
        span_features(lattice, start, end).contains(&by_name(feature))
    };
    let lattice = lattice_of(&tagger, "p o box 29");
    assert!(has(&lattice, 0, 3, "phrase:po_box"));
    assert!(has(&lattice, 3, 4, "phrase_before:po_box"));
    assert!(!has(&lattice, 2, 3, "phrase:po_box"));
    let lattice = lattice_of(&tagger, "私書箱 819");
    assert!(has(&lattice, 0, 3, "phrase:po_box"));
    assert!(has(&lattice, 3, 4, "phrase_before:po_box"));
}

#[test]
fn glued_area_names_are_a_chain() {
    let dictionaries = Dictionaries::from_entries([
        (Field::Region, "神奈川県", entry(100, "JP")),
        (Field::Locality, "横浜市", entry(50, "JP")),
        (Field::Locality, "西区", entry(10, "JP")),
    ]);
    let tagger = LatticeTagger::new(dictionaries, Weights::zero());
    let lattice = lattice_of(&tagger, "神奈川県横浜市西区");
    let features = |start, end| span_features(&lattice, start, end);
    assert!(features(0, 9).contains(&by_name("chain:3")));
    assert!(features(0, 9).contains(&by_name("chain:with_region")));
    assert!(features(4, 9).contains(&by_name("chain:2")));
    assert!(!features(4, 9).contains(&by_name("chain:with_region")));
    let lattice = lattice_of(&tagger, "横浜市, 西区");
    assert!(
        lattice
            .spans
            .iter()
            .all(|span| !span.features.contains(&by_name("chain:2")))
    );
}

#[test]
fn numbered_names_share_one_form_of_any_numerals() {
    assert_eq!(mask_numerals("5丁目").as_deref(), Some("#丁目"));
    assert_eq!(mask_numerals("四丁目").as_deref(), Some("#丁目"));
    assert_eq!(mask_numerals("１２丁目").as_deref(), Some("#丁目"));
    assert_eq!(mask_numerals("北9条西3").as_deref(), Some("北#条西#"));
    assert_eq!(mask_numerals("sector 12").as_deref(), Some("sector #"));
    assert_eq!(mask_numerals("toronto"), None);
    assert_eq!(mask_numerals("12"), None);
}

#[test]
fn a_number_glued_to_a_unit_or_level_word_is_one_token_of_that_kind() {
    let tagger = LatticeTagger::new(
        Dictionaries::from_entries([
            (Field::Level, "og", entry(1, "")),
            (Field::Unit, "apt", entry(1, "")),
        ]),
        Weights::built_in(),
    );
    assert_eq!(tagger.glued_phrase("4og"), Some(Glued::Level));
    assert_eq!(tagger.glued_phrase("apt4"), Some(Glued::Unit));
    assert_eq!(tagger.glued_phrase("4chome"), Some(Glued::AdminType));
    assert_eq!(tagger.glued_phrase("12a"), None);
    assert_eq!(tagger.glued_phrase("4og5"), None);
    assert_eq!(tagger.glued_phrase("og"), None);
}
