use std::{cell::Cell, collections::BTreeMap};

use geo::Rect;
use serde::Deserialize;

use super::*;
use crate::{
    builder::osm::boundary::links::LinkedTown,
    record::{ObjectType, Prominence},
    util::random::SplitMix64,
};

const PLACES: &str = include_str!("places.json");
const KNOWN_WRONG: &str = include_str!("known_wrong.tsv");
const KEPT: &str = include_str!("kept.json");
const FIRST_CHOICES: &str = include_str!("first_choices.tsv");
const CASES: u64 = 3_000;

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct DrawnTown {
    kind: String,
    name: String,
    other_names: Vec<String>,
    share: f64,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct DrawnArea {
    id: String,
    name: String,
    other_names: Vec<String>,
    level: Option<u8>,
    layer: Option<PlaceLayer>,
    settlement: Option<String>,
    size: f64,
    linked: Vec<DrawnTown>,
    tagged: Option<String>,
    central: Option<DrawnTown>,
    inside: Vec<String>,
    part_of_a_town: bool,
    region: bool,
    votes: BTreeMap<String, u32>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct DrawnPlace {
    place: String,
    country: String,
    said: Option<String>,
    is_a_vote: bool,
    areas: Vec<DrawnArea>,
    points: Vec<DrawnTown>,
    votes: BTreeMap<String, u32>,
    live: Option<String>,
    live_area: Option<String>,
    town: Option<String>,
    town_without_an_address: Option<String>,
    class: String,
}

fn linked(town: &DrawnTown) -> LinkedTown {
    LinkedTown {
        rank: town_rank(&town.kind).expect("a town kind"),
        name: town.name.clone(),
        alt_names: town.other_names.clone(),
        language_names: Vec::new(),
    }
}

fn accepted(row: usize, area: &DrawnArea) -> AcceptedBoundary {
    let links = TownLinks {
        linked: area.linked.iter().map(linked).collect(),
        tagged: area.tagged.as_deref().and_then(town_rank),
        central: area.central.as_ref().map(linked),
        towns_inside: area.inside.clone(),
        is_part_of_a_town: area.part_of_a_town,
    };
    let label = match area.level {
        Some(0..=2) => PlaceLayer::Country,
        _ if area.region => PlaceLayer::Region,
        None => PlaceLayer::Place,
        Some(_) => PlaceLayer::District,
    };
    AcceptedBoundary {
        record_id: row as RowIndex,
        layer: area.layer.unwrap_or(label),
        label,
        known: AreaTown::new(&area.name, &area.other_names, &links),
        admin_level: area.level,
        inferred_country_record_id: None,
        source_object_type: ObjectType::Relation,
        source_object_id: row as i64,
        bounds: Rect::new((0.0, 0.0), (1.0, 1.0)),
        area: area.size,
        interior_point: None,
        town: area.settlement.as_deref().map(settlement),
    }
}

fn settlement(kind: &str) -> Settlement {
    Settlement {
        rank: town_rank(kind).expect("a town kind"),
        prominence: Prominence::default(),
    }
}

struct World {
    place: DrawnPlace,
    areas: Vec<AcceptedBoundary>,
    dots: Vec<TownDot>,
}

impl World {
    fn new(place: DrawnPlace) -> Self {
        let areas = (place.areas.iter().enumerate())
            .map(|(row, area)| accepted(row, area))
            .collect();
        let dots = (place.points.iter().enumerate())
            .map(|(row, town)| {
                TownDot::new(
                    (1_000 + row) as RowIndex,
                    [0.0, 0.0],
                    town.name.clone(),
                    &town.other_names,
                    settlement(&town.kind),
                )
            })
            .collect();
        Self { place, areas, dots }
    }

    fn spot(&self) -> Spot<'_> {
        Spot {
            areas: self.areas.iter().collect(),
            reaching: (self.dots.iter().zip(&self.place.points))
                .map(|(dot, town)| (dot, town.share))
                .collect(),
        }
    }

    fn votes(&self) -> Votes {
        let mut votes = Votes::known(&self.areas, &self.dots);
        let spot = self.spot();
        let tally = |stated: &BTreeMap<String, u32>| {
            let mut tally = Tally::default();
            for (said, &count) in stated {
                let voice = search_key(said).map(|said| spot.voice(&said, &votes));
                let named = voice.and_then(|voice| {
                    let by_settlement_name = if voice.by_settlement_name { count } else { 0 };
                    let named = Named {
                        votes: count,
                        by_settlement_name,
                    };
                    Some((voice.name?, named))
                });
                tally.merge(Tally {
                    total: count,
                    named: named.into_iter().collect(),
                });
            }
            tally
        };
        let by_set = tally(&self.place.votes);
        let by_area = (self.areas.iter().zip(&self.place.areas))
            .map(|(area, drawn)| (area.record_id, tally(&drawn.votes)))
            .collect::<HashMap<_, _>>();
        votes.by_set.insert(spot.set(), by_set);
        votes.by_area = by_area;
        votes
    }

    fn without_its_own_vote(mut place: DrawnPlace) -> Self {
        let said = place.said.take().filter(|_| place.is_a_vote);
        if let Some(said) = said {
            let areas = place.areas.iter_mut().map(|area| &mut area.votes);
            for votes in areas.chain([&mut place.votes]) {
                if let Some(count) = votes.get_mut(&said) {
                    *count -= 1;
                }
                votes.retain(|_, count| *count > 0);
            }
        }
        Self::new(place)
    }

    fn first(&self, said: Option<Statement<'_>>) -> Option<Town<'_>> {
        let said = said.map(|said| normalize_for_compare(said.town));
        self.spot().first_choice(said.as_deref())
    }

    fn id(&self, town: Town<'_>) -> Option<&str> {
        let at = usize::try_from(town.record_id()).ok()?;
        self.place.areas.get(at).map(|area| area.id.as_str())
    }

    fn statement(&self) -> Option<Statement<'_>> {
        Some(Statement {
            town: self.place.said.as_deref()?,
            is_a_vote: self.place.is_a_vote,
        })
    }

    fn shown(&self, said: Option<Statement<'_>>) -> Option<(String, Shown<'_>)> {
        let votes = self.votes();
        let shown = self.spot().town(said, &votes)?;
        Some((printed(shown), shown))
    }

    fn town(&self) -> Option<String> {
        self.shown(self.statement()).map(|(name, _)| name)
    }

    fn town_without_an_address(&self) -> Option<String> {
        self.shown(None).map(|(name, _)| name)
    }
}

fn printed(shown: Shown<'_>) -> String {
    let settlement = |area: &AcceptedBoundary| {
        let town = area.known.settlement.as_ref().expect("a settlement");
        town.key.clone()
    };
    match shown.town {
        Town::Area(area) if shown.basis.settlement_name => settlement(area),
        town => town.names().key.clone(),
    }
}

fn places() -> Vec<DrawnPlace> {
    serde_json::from_str(PLACES).expect("places")
}

fn kept() -> Vec<DrawnPlace> {
    serde_json::from_str(KEPT).expect("places")
}

#[test]
fn every_real_place_shows_its_town_and_only_the_listed_ones_are_wrong() {
    let mut wrong = Vec::new();
    for place in places() {
        let without_the_house = World::without_its_own_vote(place.clone());
        let world = World::new(place);
        let place = &world.place;
        for (question, shown, expected) in [
            ("address", world.town(), &place.town),
            (
                "point",
                without_the_house.town_without_an_address(),
                &place.town_without_an_address,
            ),
        ] {
            if shown != expected.as_deref().and_then(search_key) {
                let said = world.statement().filter(|_| question == "address");
                let before = world.first(said).map(|first| first.names().key.as_str());
                wrong.push(format!(
                    "{}\t{question}\t{}\t{}\t{}",
                    place.place,
                    expected.as_deref().unwrap_or("-"),
                    shown.as_deref().unwrap_or("-"),
                    before.unwrap_or("-"),
                ));
            }
        }
    }
    let listed = KNOWN_WRONG.lines().skip(1).collect::<Vec<_>>();
    assert_eq!(
        wrong, listed,
        "place, question, right town, town shown, town shown before"
    );
}

#[test]
fn a_house_that_a_looser_rule_took_the_town_from_keeps_the_stated_one() {
    for place in kept() {
        let world = World::new(place);
        let place = &world.place;
        assert!(!place.class.is_empty(), "{}", place.place);
        assert_eq!(
            world.town(),
            place.town.as_deref().and_then(search_key),
            "{}",
            place.place
        );
    }
}

#[test]
fn the_first_choice_of_every_real_place_is_the_one_it_had_before() {
    let mut changed = Vec::new();
    for place in places().into_iter().chain(kept()) {
        let world = World::new(place);
        let first = world.first(world.statement());
        let name = first.map(|first| first.names().key.clone());
        let now = (name, first.and_then(|first| world.id(first)));
        let place = &world.place;
        let before = place.live.as_deref().and_then(search_key);
        if now != (before.clone(), place.live_area.as_deref()) {
            changed.push(format!(
                "{}: {now:?}, before {before:?} {:?}",
                place.place, place.live_area
            ));
        }
    }
    assert!(changed.is_empty(), "{changed:#?}");
}

const KIND_LETTERS: [(char, &str); 4] = [
    ('C', "city"),
    ('T', "town"),
    ('V', "village"),
    ('H', "hamlet"),
];
const LAYER_LETTERS: &str = "crstdlunbp";
const POINT: usize = 1_000;

fn drawn_shape(shape: &str) -> Vec<DrawnArea> {
    let mut size = 1_000.0;
    shape
        .split(' ')
        .enumerate()
        .map(|(at, token)| {
            if !token.starts_with('=') {
                size -= 1.0;
            }
            let token = token.trim_start_matches('=');
            let layer = LAYER_LETTERS.find(&token[..1]).expect("a layer");
            let kind = KIND_LETTERS
                .iter()
                .find(|(letter, _)| token.ends_with(*letter));
            let level = token[1..].trim_end_matches(char::is_alphabetic);
            DrawnArea {
                id: at.to_string(),
                name: format!("area {at}"),
                level: level.parse().ok(),
                layer: Some(PlaceLayer::ALL[layer]),
                settlement: kind.map(|(_, kind)| (*kind).to_string()),
                size,
                ..DrawnArea::default()
            }
        })
        .collect()
}

fn first_choice_in(areas: &[DrawnArea], said: Option<usize>, point: Option<&str>) -> char {
    let world = World::new(DrawnPlace {
        said: said.map(|at| format!("area {at}")),
        areas: areas.to_vec(),
        points: point
            .map(|kind| DrawnTown {
                kind: kind.to_string(),
                name: "point".to_string(),
                ..DrawnTown::default()
            })
            .into_iter()
            .collect(),
        ..DrawnPlace::default()
    });
    match world
        .first(world.statement())
        .map(|town| town.record_id() as usize)
    {
        None => '-',
        Some(POINT) => '*',
        Some(at) => char::from_digit(at as u32, 36).expect("few areas"),
    }
}

#[test]
fn the_first_choice_is_the_one_made_before_in_every_chain_of_the_planet() {
    let mut chains = 0;
    for line in FIRST_CHOICES.lines() {
        let [count, shape, plain, named] = line
            .split('\t')
            .collect::<Vec<_>>()
            .try_into()
            .expect("four columns");
        chains += count.parse::<u32>().expect("a count");
        let areas = drawn_shape(shape);
        let points = KIND_LETTERS.iter().map(|(_, kind)| Some(*kind));
        let shown = std::iter::once(None)
            .chain(points)
            .map(|point| first_choice_in(&areas, None, point))
            .collect::<String>();
        assert_eq!(shown, plain, "{shape}");
        let shown = (0..areas.len())
            .map(|at| first_choice_in(&areas, Some(at), Some("city")))
            .collect::<String>();
        assert_eq!(shown, named, "{shape}, an area named by the address");
    }
    assert_eq!(chains, 1_350_046);
}

const WORDS: [&str; 7] = [
    "ash",
    "birch",
    "cedar",
    "ash north",
    "birch 4",
    "elm",
    "oak",
];
const KINDS: [&str; 3] = ["city", "town", "village"];
const LAYERS: [PlaceLayer; 4] = [
    PlaceLayer::Region,
    PlaceLayer::District,
    PlaceLayer::Locality,
    PlaceLayer::Place,
];

fn word(random: &mut SplitMix64) -> String {
    WORDS[random.below(WORDS.len())].to_string()
}

fn drawn_town(random: &mut SplitMix64) -> DrawnTown {
    DrawnTown {
        kind: KINDS[random.below(KINDS.len())].to_string(),
        name: word(random),
        other_names: random
            .chance(0.2)
            .then(|| word(random))
            .into_iter()
            .collect(),
        share: random.below(100) as f64 / 100.0,
    }
}

fn drawn_votes(random: &mut SplitMix64) -> BTreeMap<String, u32> {
    (0..random.below(4))
        .map(|_| (word(random), 1 + random.below(60) as u32))
        .collect()
}

fn drawn_place(random: &mut SplitMix64) -> DrawnPlace {
    let areas = (0..=random.below(5))
        .map(|at| DrawnArea {
            id: at.to_string(),
            name: word(random),
            level: random.chance(0.9).then(|| 2 + 2 * at as u8),
            layer: Some(if at == 0 {
                PlaceLayer::Country
            } else {
                LAYERS[random.below(LAYERS.len())]
            }),
            settlement: (at > 0 && random.chance(0.3))
                .then(|| KINDS[random.below(KINDS.len())].to_string()),
            size: 100.0 - 10.0 * at as f64,
            linked: random
                .chance(0.4)
                .then(|| drawn_town(random))
                .into_iter()
                .collect(),
            inside: random
                .chance(0.3)
                .then(|| word(random))
                .into_iter()
                .collect(),
            part_of_a_town: random.chance(0.3),
            region: at == 1 && random.coin(),
            votes: drawn_votes(random),
            ..DrawnArea::default()
        })
        .collect::<Vec<_>>();
    let points = (0..random.below(3))
        .map(|_| drawn_town(random))
        .collect::<Vec<_>>();
    DrawnPlace {
        said: random.chance(0.8).then(|| word(random)),
        areas,
        points,
        votes: drawn_votes(random),
        ..DrawnPlace::default()
    }
}

fn every_place(check: impl Fn(u64, World)) {
    for seed in 0..CASES {
        check(seed, World::new(drawn_place(&mut SplitMix64(seed))));
    }
}

#[test]
fn with_no_statement_no_votes_and_no_links_the_first_choice_is_the_town() {
    every_place(|seed, world| {
        let mut place = world.place;
        place.said = None;
        place.votes.clear();
        for area in &mut place.areas {
            area.votes.clear();
            area.linked.clear();
            area.inside.clear();
        }
        let world = World::new(place);
        let first = world.first(None).map(Town::record_id);
        let shown = world.shown(None).map(|(_, shown)| shown);
        assert_eq!(
            shown.map(|shown| (shown.town.record_id(), shown.basis)),
            first.map(|first| (
                first,
                TownBasis {
                    source: AreaSource::Fallback,
                    settlement_name: false
                }
            )),
            "seed {seed}"
        );
    });
}

#[test]
fn a_result_with_a_town_never_loses_it() {
    every_place(|seed, world| {
        if world.first(None).is_some() {
            assert!(world.town().is_some(), "seed {seed}");
            assert!(world.town_without_an_address().is_some(), "seed {seed}");
        }
    });
}

#[test]
fn a_town_the_rules_choose_is_never_the_country_nor_an_unlinked_region() {
    every_place(|seed, world| {
        let Some((_, shown)) = world.shown(world.statement()) else {
            return;
        };
        let first = world.first(world.statement());
        let is_first = first.map(Town::record_id) == Some(shown.town.record_id());
        if let Some(area) = shown.town.area().filter(|_| !is_first) {
            assert!(area.lies_below_the_country(), "seed {seed}");
            assert!(
                area.is_linked() || area.label != PlaceLayer::Region,
                "seed {seed}"
            );
        }
    });
}

#[test]
fn a_statement_never_puts_an_unlinked_area_in_place_of_a_linked_city() {
    every_place(|seed, world| {
        let Some(first) = world.first(world.statement()).and_then(Town::area) else {
            return;
        };
        let Some((_, shown)) = world.shown(world.statement()) else {
            return;
        };
        if first.is_linked_to_a_city()
            && shown.basis.source == AreaSource::Address
            && let Some(area) = shown.town.area()
        {
            assert!(
                area.is_linked() || area.is_the_same_as(first),
                "seed {seed}: {:?}",
                world.place
            );
        }
    });
}

#[test]
fn a_statement_never_wins_where_four_in_five_of_three_votes_name_the_first_choice() {
    let kept = [Cell::new(false), Cell::new(false)];
    every_place(|seed, world| {
        let (Some(first), Some(_)) = (world.first(world.statement()), world.statement()) else {
            return;
        };
        let first = first.names().key.clone();
        let mut place = world.place;
        for area in &mut place.areas {
            area.votes = BTreeMap::from([(first.clone(), 4), (String::from("elsewhere"), 1)]);
        }
        let world = World::new(place);
        let (_, shown) = world.shown(world.statement()).expect("a town");
        let first = world.first(world.statement()).expect("a first choice");
        let spot = world.spot();
        let meaning = |said: &str| spot.meaning(&search_key(said)?);
        let votes_name_the_first = meaning(&first.names().key)
            .is_some_and(|meant| meant.town.record_id() == first.record_id());
        let states_another_area = (world.place.said.as_deref())
            .and_then(meaning)
            .is_some_and(|meant| meant.town.area().is_some() && meant.key() != first.names().key);
        if votes_name_the_first && states_another_area {
            let is_the_first = shown.town.names().key == first.names().key
                || shown.town.record_id() == first.record_id();
            assert!(
                shown.basis.source != AreaSource::Address || is_the_first,
                "seed {seed}: {:?}",
                world.place
            );
            kept[usize::from(first.area().is_none())].set(true);
        }
    });
    assert!(kept.iter().all(Cell::get));
}

#[test]
fn a_statement_that_only_extends_the_first_choice_never_replaces_it() {
    every_place(|seed, world| {
        let mut place = world.place;
        let Some(first) = World::new(place.clone())
            .first(None)
            .map(|first| first.names().key.clone())
        else {
            return;
        };
        place.said = Some(format!("{first} north"));
        let world = World::new(place);
        if world
            .first(world.statement())
            .map(|first| &first.names().key)
            != Some(&first)
        {
            return;
        }
        let (_, shown) = world.shown(world.statement()).expect("a town");
        if shown.basis.source == AreaSource::Address {
            assert_eq!(shown.town.names().key, first, "seed {seed}");
        }
    });
}

#[test]
fn the_vote_of_an_address_never_counts_for_itself() {
    every_place(|seed, world| {
        let Some(said) = world.place.said.clone() else {
            return;
        };
        let before = world.town();
        let mut place = world.place;
        *place.votes.entry(said.clone()).or_default() += 1;
        for area in &mut place.areas {
            *area.votes.entry(said.clone()).or_default() += 1;
        }
        place.is_a_vote = true;
        assert_eq!(World::new(place).town(), before, "seed {seed}");
    });
}

#[test]
fn votes_counted_in_parts_and_in_any_order_are_the_same_votes() {
    for seed in 0..CASES {
        let mut random = SplitMix64(seed);
        let mut cast = (0..random.below(40))
            .map(|_| Voice {
                name: random.chance(0.9).then(|| random.below(6) as NameId),
                by_settlement_name: random.coin(),
            })
            .collect::<Vec<_>>();
        let tally = |cast: &[Voice]| {
            let mut tally = Tally::default();
            for voice in cast {
                tally.add(*voice);
            }
            tally
        };
        let whole = tally(&cast);
        random.shuffle(&mut cast);
        let (left, right) = cast.split_at(random.below(cast.len() + 1));
        let mut merged = tally(left);
        merged.merge(tally(right));
        assert_eq!(merged, whole, "seed {seed}");
    }
}
