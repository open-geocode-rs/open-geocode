use std::{
    cmp::Ordering,
    collections::HashMap,
    sync::{Mutex, PoisonError},
};

use rayon::prelude::*;

use crate::{
    record::{
        ObjectType, PlaceLayer, RowIndex,
        chain::{AreaSource, ChainTown, TownBasis},
    },
    util::{fold::search_key, text::normalize_for_compare},
};

use super::{AcceptedBoundary, Settlement, TownDot, links::TownLinks, town_rank};

const NEIGHBOURS_THAT_DECIDE: u32 = 5;
const NEIGHBOURS_THAT_COUNT: u32 = 3;
const TOWN_SUFFIX_CHARS: usize = 2;
const SHARDS: usize = 64;

#[derive(Debug, Clone, Default)]
pub(super) struct Names {
    plain: String,
    key: String,
    others: Vec<String>,
}

impl Names {
    pub(super) fn new<'a>(name: &str, others: impl IntoIterator<Item = &'a String>) -> Self {
        let key = search_key(name).unwrap_or_default();
        let mut others = others
            .into_iter()
            .filter_map(|other| search_key(other))
            .filter(|other| *other != key)
            .collect::<Vec<_>>();
        others.sort_unstable();
        others.dedup();
        Self {
            plain: normalize_for_compare(name),
            key,
            others,
        }
    }

    fn is_another(&self, said: &str) -> bool {
        self.others
            .binary_search_by(|other| other.as_str().cmp(said))
            .is_ok()
    }

    fn is_with_a_suffix(&self, said: &str) -> bool {
        extension(said, &self.key)
            .is_some_and(|suffix| (1..=TOWN_SUFFIX_CHARS).contains(&suffix.chars().count()))
    }

    fn is_said(&self, said: &str) -> bool {
        said == self.key || self.is_another(said) || self.is_with_a_suffix(said)
    }

    fn is_part_of(&self, longer: &str) -> bool {
        !self.key.is_empty()
            && self.key != longer
            && (longer.starts_with(&self.key) || longer.contains(&format!(" {}", self.key)))
    }
}

fn extension<'a>(said: &'a str, name: &str) -> Option<&'a str> {
    (!name.is_empty())
        .then(|| said.strip_prefix(name)?.strip_prefix(' '))
        .flatten()
}

#[derive(Debug, Clone, Default)]
pub(super) struct AreaTown {
    own: Names,
    linked: Vec<Names>,
    rank: Option<u8>,
    settlement: Option<Names>,
    is_named_after_it: bool,
    towns_inside: Vec<String>,
    is_part_of_a_town: bool,
}

impl AreaTown {
    pub(super) fn new(name: &str, alt_names: &[String], links: &TownLinks) -> Self {
        let own = Names::new(name, alt_names);
        let named = |town: &super::links::LinkedTown| Names::new(&town.name, &town.alt_names);
        let settlement = (links.settlement().map(named)).filter(|town| town.key != own.key);
        let is_named_after_it = links.has_one_settlement_name()
            && settlement
                .as_ref()
                .is_some_and(|town| town.is_part_of(&own.key));
        Self {
            linked: links.linked.iter().map(named).collect(),
            rank: links.rank(),
            settlement,
            is_named_after_it,
            towns_inside: (links.towns_inside.iter())
                .filter_map(|town| search_key(town))
                .collect(),
            is_part_of_a_town: links.is_part_of_a_town,
            own,
        }
    }

    fn keys(&self) -> impl Iterator<Item = &str> {
        std::iter::once(&self.own)
            .chain(&self.linked)
            .map(|names| names.key.as_str())
    }

    fn goes_by_its_settlement(&self) -> bool {
        self.settlement.is_some() && !self.linked.is_empty()
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Town<'a> {
    Area(&'a AcceptedBoundary),
    Dot(&'a TownDot),
}

impl<'a> Town<'a> {
    pub(super) fn record_id(self) -> RowIndex {
        match self {
            Self::Area(area) => area.record_id,
            Self::Dot(dot) => dot.record_id,
        }
    }

    pub(super) fn in_chain(self) -> ChainTown<RowIndex> {
        match self {
            Self::Area(area) => ChainTown::Area(area.record_id),
            Self::Dot(dot) => ChainTown::Point(dot.record_id, dot.settlement.rank),
        }
    }

    pub(super) fn area(self) -> Option<&'a AcceptedBoundary> {
        match self {
            Self::Area(area) => Some(area),
            Self::Dot(_) => None,
        }
    }

    fn names(self) -> &'a Names {
        match self {
            Self::Area(area) => &area.known.own,
            Self::Dot(dot) => &dot.names,
        }
    }

    fn short_name(self) -> Option<&'a Names> {
        let known = &self.area()?.known;
        known
            .settlement
            .as_ref()
            .filter(|_| known.is_named_after_it)
    }

    fn is_said_by_its_short_name(self, said: &str) -> bool {
        self.short_name().is_some_and(|name| name.is_said(said)) && !self.is_said_in_full(said)
    }

    fn is_said_in_full(self, said: &str) -> bool {
        let names = self.names();
        self.short_name().is_some_and(|short| short.key != said)
            && (names.key == said || names.is_another(said))
    }

    fn keys(self) -> impl Iterator<Item = &'a str> {
        let linked = self.area().map_or(&[][..], |area| &area.known.linked);
        std::iter::once(self.names())
            .chain(linked)
            .map(|names| names.key.as_str())
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Shown<'a> {
    pub(super) town: Town<'a>,
    pub(super) basis: TownBasis,
}

#[derive(Clone, Copy, Debug)]
struct Meaning<'a> {
    town: Town<'a>,
    settlement_name: bool,
}

impl<'a> Meaning<'a> {
    fn key(self) -> &'a str {
        match self.town {
            Town::Area(area) if self.settlement_name => (area.known.settlement.as_ref())
                .map_or(area.known.own.key.as_str(), |town| town.key.as_str()),
            town => town.names().key.as_str(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Statement<'a> {
    pub(super) town: &'a str,
    pub(super) is_a_vote: bool,
}

impl AcceptedBoundary {
    fn is_linked(&self) -> bool {
        self.known.rank.is_some()
    }

    fn is_linked_to_a_city(&self) -> bool {
        self.known.rank.is_some() && self.known.rank == town_rank("city")
    }

    fn lies_below_the_country(&self) -> bool {
        self.label != PlaceLayer::Country
    }

    fn is_the_same_as(&self, other: &Self) -> bool {
        self.record_id == other.record_id
    }
}

#[derive(Debug)]
pub(super) struct Spot<'a> {
    pub(super) areas: Vec<&'a AcceptedBoundary>,
    pub(super) reaching: Vec<(&'a TownDot, f64)>,
}

impl<'a> Spot<'a> {
    fn of_the_town_tier(&self, is_named: impl Fn(&Names) -> bool) -> Option<&'a AcceptedBoundary> {
        let best = |administrative: bool| {
            self.areas
                .iter()
                .copied()
                .filter(|area| area.layer == PlaceLayer::Locality)
                .filter(|area| area.admin_level.is_some() == administrative)
                .min_by(|left, right| {
                    is_named(&right.known.own)
                        .cmp(&is_named(&left.known.own))
                        .then_with(|| left.admin_level.cmp(&right.admin_level))
                        .then_with(|| left.area.total_cmp(&right.area))
                        .then_with(|| source_rank(left).cmp(&source_rank(right)))
                })
        };
        [best(true), best(false)]
            .into_iter()
            .flatten()
            .min_by(|left, right| {
                left.area
                    .total_cmp(&right.area)
                    .then_with(|| is_named(&right.known.own).cmp(&is_named(&left.known.own)))
            })
    }

    fn first_choice(&self, said: Option<&str>) -> Option<Town<'a>> {
        let is_named = |names: &Names| said == Some(names.plain.as_str());
        let tiered = self.of_the_town_tier(is_named);
        let areas = self
            .areas
            .iter()
            .filter(|area| area.layer != PlaceLayer::Place || area.admin_level.is_none())
            .filter(|area| tiered.is_none_or(|tiered| area.area >= tiered.area))
            .filter_map(|area| {
                Some(Candidate {
                    town: Town::Area(area),
                    is_named: is_named(&area.known.own),
                    settlement: area.town?,
                    size: area.area,
                })
            });
        let points = self
            .reaching
            .iter()
            .filter(|_| tiered.is_none())
            .map(|&(dot, share)| Candidate {
                town: Town::Dot(dot),
                is_named: is_named(&dot.names),
                settlement: dot.settlement,
                size: share,
            });
        [
            areas.min_by(Candidate::cmp_alike),
            points.min_by(Candidate::cmp_alike),
        ]
        .into_iter()
        .flatten()
        .min_by(Candidate::cmp_across)
        .map(|found| found.town)
        .or_else(|| tiered.map(Town::Area))
    }

    pub(super) fn town(&self, said: Option<Statement<'_>>, votes: &Votes) -> Option<Shown<'a>> {
        let plain = said.map(|said| normalize_for_compare(said.town));
        let first = self.first_choice(plain.as_deref());
        let key = said.and_then(|said| search_key(said.town));
        let key = key.as_deref();
        let own = key
            .filter(|_| said.is_some_and(|said| said.is_a_vote))
            .map(|key| self.voice(key, votes));
        let votes = VotesAround { votes, own };
        key.and_then(|key| self.stated(key, first, &votes))
            .or_else(|| self.stated_by_neighbours(first, &votes))
            .or_else(|| self.city_around(first, &votes))
            .or_else(|| {
                let town = first?;
                let settlement_name = key.is_some_and(|said| town.is_said_by_its_short_name(said))
                    || !key.is_some_and(|said| town.is_said_in_full(said))
                        && votes.use_the_short_name(town);
                let source = if settlement_name {
                    AreaSource::Map
                } else {
                    AreaSource::Fallback
                };
                Some(Shown {
                    town,
                    basis: TownBasis {
                        source,
                        settlement_name,
                    },
                })
            })
    }

    fn stated(
        &self,
        said: &str,
        first: Option<Town<'a>>,
        votes: &VotesAround<'_>,
    ) -> Option<Shown<'a>> {
        let shown = |town: Town<'a>, settlement_name: bool| Shown {
            town,
            basis: TownBasis {
                source: AreaSource::Address,
                settlement_name: settlement_name && !town.is_said_in_full(said)
                    || town.is_said_by_its_short_name(said),
            },
        };
        if let Some(first) = first.filter(|first| said == first.names().key) {
            return Some(shown(first, false));
        }
        let meant = self.meaning(said)?;
        if let Some(first) = first {
            if meant.key() == first.names().key {
                return Some(shown(first, false));
            }
            if !is_usable(said, meant, first) || is_refused(meant, first, votes) {
                return None;
            }
        }
        Some(shown(meant.town, meant.settlement_name))
    }

    fn stated_by_neighbours(
        &self,
        first: Option<Town<'a>>,
        votes: &VotesAround<'_>,
    ) -> Option<Shown<'a>> {
        let neighbours = votes.in_the_same_areas(self);
        if neighbours.total < NEIGHBOURS_THAT_DECIDE {
            return None;
        }
        let (key, named) = neighbours.most_named()?;
        if named.votes * 20 < neighbours.total * 19 {
            return None;
        }
        let Meaning { town, .. } = self.meaning(votes.votes.name(key))?;
        let settlement_name = named.by_settlement_name * 2 >= named.votes
            && town
                .area()
                .is_some_and(|area| area.known.goes_by_its_settlement());
        if let Some(first) = first {
            let meant = Meaning {
                town,
                settlement_name,
            };
            if extension(meant.key(), &first.names().key).is_some() {
                return None;
            }
            let is_first = town.record_id() == first.record_id();
            if !is_first && neighbours.naming(first, votes.votes) * 50 > neighbours.total {
                return None;
            }
        }
        if let Town::Area(area) = town {
            let around = first.and_then(Town::area);
            let is_no_larger = around.is_some_and(|first| area.area <= first.area);
            if !area.is_linked() && !is_no_larger {
                return None;
            }
        }
        Some(Shown {
            town,
            basis: TownBasis {
                source: AreaSource::NearbyAddresses,
                settlement_name,
            },
        })
    }

    fn city_around(&self, first: Option<Town<'a>>, votes: &VotesAround<'_>) -> Option<Shown<'a>> {
        let first = first?;
        let district = first.area().filter(|area| !area.is_linked())?;
        let around = || {
            self.areas
                .iter()
                .copied()
                .filter(|area| area.lies_below_the_country() && area.area > district.area)
        };
        let is_named_around = |town: &String| {
            around().any(|area| area.is_linked() && area.known.keys().any(|key| key == town))
        };
        if !district.known.towns_inside.iter().all(is_named_around) {
            return None;
        }
        let city = around()
            .filter(|area| area.is_linked_to_a_city())
            .max_by(|left, right| {
                (left.area.total_cmp(&right.area))
                    .then_with(|| right.record_id.cmp(&left.record_id))
            })?;
        let town = Town::Area(city);
        if town.keys().any(|key| key == first.names().key) {
            return None;
        }
        let of_the_district = votes.inside(district);
        if of_the_district.naming(first, votes.votes) * 50 > of_the_district.total {
            return None;
        }
        let of_the_city = votes.inside(city);
        if of_the_city.total >= NEIGHBOURS_THAT_COUNT
            && of_the_city.naming(town, votes.votes) * 2 < of_the_city.total
        {
            return None;
        }
        Some(Shown {
            town,
            basis: TownBasis {
                source: AreaSource::Map,
                settlement_name: city.known.goes_by_its_settlement(),
            },
        })
    }

    fn meaning(&self, said: &str) -> Option<Meaning<'a>> {
        type Means = fn(&Names, &str) -> bool;
        let passes: [(Means, bool); 3] = [
            (|names, said| names.key == said, true),
            (Names::is_another, true),
            (Names::is_with_a_suffix, false),
        ];
        let areas = || {
            self.areas
                .iter()
                .copied()
                .filter(|area| area.lies_below_the_country())
                .filter(|area| area.label != PlaceLayer::Region || area.is_linked())
        };
        passes
            .into_iter()
            .enumerate()
            .find_map(|(pass, (means, own_name_counts))| {
                areas()
                    .filter_map(|area| {
                        let by_link = area.known.linked.iter().any(|link| means(link, said));
                        let by_own_name = own_name_counts && means(&area.known.own, said);
                        let settlement_name = by_link || pass > 0;
                        (by_link || by_own_name).then_some((
                            area,
                            settlement_name && area.known.goes_by_its_settlement(),
                        ))
                    })
                    .min_by(|(left, _), (right, _)| {
                        (left.area.total_cmp(&right.area))
                            .then_with(|| left.record_id.cmp(&right.record_id))
                    })
                    .map(|(area, settlement_name)| Meaning {
                        town: Town::Area(area),
                        settlement_name,
                    })
                    .or_else(|| {
                        self.reaching
                            .iter()
                            .filter(|(dot, _)| means(&dot.names, said))
                            .min_by(|(left, left_share), (right, right_share)| {
                                (left_share.total_cmp(right_share))
                                    .then_with(|| left.record_id.cmp(&right.record_id))
                            })
                            .map(|(dot, _)| Meaning {
                                town: Town::Dot(dot),
                                settlement_name: false,
                            })
                    })
            })
    }

    fn voice(&self, said: &str, votes: &Votes) -> Voice {
        if let Some(meant) = self.meaning(said) {
            return Voice {
                name: votes.id(&meant.town.names().key),
                by_settlement_name: meant.settlement_name,
            };
        }
        let short = self.areas.iter().find_map(|area| {
            let town = area.known.settlement.as_ref()?;
            (area.known.is_named_after_it && town.is_said(said)).then_some(&town.key)
        });
        Voice {
            name: votes.id(short.map_or(said, String::as_str)),
            by_settlement_name: false,
        }
    }

    fn set(&self) -> Box<[RowIndex]> {
        let mut set = self
            .areas
            .iter()
            .map(|area| area.record_id)
            .collect::<Box<[_]>>();
        set.sort_unstable();
        set
    }
}

fn is_usable(said: &str, meant: Meaning<'_>, first: Town<'_>) -> bool {
    if extension(said, &first.names().key).is_some() {
        return false;
    }
    let Town::Area(area) = meant.town else {
        return true;
    };
    match first {
        Town::Area(first) => {
            area.is_the_same_as(first)
                || area.is_linked()
                || area.area <= first.area && !first.is_linked_to_a_city()
        }
        Town::Dot(_) => area.is_linked(),
    }
}

fn is_refused(meant: Meaning<'_>, first: Town<'_>, votes: &VotesAround<'_>) -> bool {
    let Town::Area(area) = meant.town else {
        return false;
    };
    let keeps_the_first = |held: &AcceptedBoundary| {
        let inside = votes.inside(held);
        inside.total >= NEIGHBOURS_THAT_COUNT
            && inside.naming(first, votes.votes) * 5 >= inside.total * 4
    };
    match first {
        Town::Dot(_) => keeps_the_first(area),
        Town::Area(first) if area.is_the_same_as(first) => false,
        Town::Area(first) if area.area < first.area => {
            let is_a_settlement =
                first.is_linked() || first.known.towns_inside.contains(&first.known.own.key);
            keeps_the_first(area)
                || !area.is_linked() && area.known.is_part_of_a_town && is_a_settlement
        }
        Town::Area(first) => keeps_the_first(first),
    }
}

fn source_rank(area: &AcceptedBoundary) -> (u8, i64) {
    (
        match area.source_object_type {
            ObjectType::Relation => 0,
            ObjectType::Way => 1,
            ObjectType::Node => 2,
            ObjectType::Row => 3,
        },
        area.source_object_id,
    )
}

struct Candidate<'a> {
    town: Town<'a>,
    is_named: bool,
    settlement: Settlement,
    size: f64,
}

impl Candidate<'_> {
    fn cmp_alike(left: &Self, right: &Self) -> Ordering {
        right
            .is_named
            .cmp(&left.is_named)
            .then(left.settlement.rank.cmp(&right.settlement.rank))
            .then(left.size.total_cmp(&right.size))
            .then_with(|| left.town.record_id().cmp(&right.town.record_id()))
    }

    fn cmp_across(left: &Self, right: &Self) -> Ordering {
        right
            .is_named
            .cmp(&left.is_named)
            .then(left.settlement.cmp_importance(right.settlement))
            .then(left.town.area().is_none().cmp(&right.town.area().is_none()))
    }
}

type NameId = u32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Voice {
    name: Option<NameId>,
    by_settlement_name: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Named {
    votes: u32,
    by_settlement_name: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Tally {
    total: u32,
    named: Vec<(NameId, Named)>,
}

impl Tally {
    fn of(&self, name: NameId) -> Named {
        self.named
            .binary_search_by_key(&name, |(held, _)| *held)
            .map_or_else(|_| Named::default(), |at| self.named[at].1)
    }

    fn add(&mut self, voice: Voice) {
        self.total += 1;
        let Some(name) = voice.name else { return };
        let at = match self.named.binary_search_by_key(&name, |(held, _)| *held) {
            Ok(at) => at,
            Err(at) => {
                self.named.insert(at, (name, Named::default()));
                at
            }
        };
        let named = &mut self.named[at].1;
        named.votes += 1;
        named.by_settlement_name += u32::from(voice.by_settlement_name);
    }

    fn merge(&mut self, other: Self) {
        if self.named.is_empty() {
            self.named = other.named;
        } else {
            let mut held = std::mem::take(&mut self.named).into_iter().peekable();
            let mut added = other.named.into_iter().peekable();
            while let Some((name, mut named)) = match (held.peek(), added.peek()) {
                (Some(left), Some(right)) if right.0 < left.0 => added.next(),
                (None, _) => added.next(),
                _ => held.next(),
            } {
                if let Some((_, same)) = added.next_if(|(next, _)| *next == name) {
                    named.votes += same.votes;
                    named.by_settlement_name += same.by_settlement_name;
                }
                self.named.push((name, named));
            }
        }
        self.total += other.total;
    }
}

#[derive(Clone, Copy)]
struct TallyWithoutOwn<'a> {
    total: u32,
    tally: Option<&'a Tally>,
    own: Option<Voice>,
}

impl TallyWithoutOwn<'_> {
    fn of(&self, name: NameId) -> Named {
        let mut named = self
            .tally
            .map_or_else(Named::default, |tally| tally.of(name));
        if let Some(own) = self.own.filter(|own| own.name == Some(name)) {
            named.votes = named.votes.saturating_sub(1);
            named.by_settlement_name =
                (named.by_settlement_name).saturating_sub(u32::from(own.by_settlement_name));
        }
        named
    }

    fn naming(&self, town: Town<'_>, votes: &Votes) -> u32 {
        let mut ids = town
            .keys()
            .filter_map(|key| votes.id(key))
            .collect::<Vec<_>>();
        ids.sort_unstable();
        ids.dedup();
        let of_its_areas = (ids.first().filter(|_| town.area().is_none()))
            .and_then(|id| votes.areas_of.get(id))
            .into_iter()
            .flatten()
            .map(|&area| self.of(area).by_settlement_name)
            .sum::<u32>();
        ids.into_iter().map(|id| self.of(id).votes).sum::<u32>() + of_its_areas
    }

    fn most_named(&self) -> Option<(NameId, Named)> {
        self.tally?
            .named
            .iter()
            .map(|(name, _)| (*name, self.of(*name)))
            .max_by(|(left_name, left), (right_name, right)| {
                (left.votes.cmp(&right.votes)).then_with(|| right_name.cmp(left_name))
            })
    }
}

#[derive(Debug, Default)]
pub(super) struct Votes {
    ids: HashMap<String, NameId>,
    names: Vec<String>,
    areas_of: HashMap<NameId, Vec<NameId>>,
    by_set: HashMap<Box<[RowIndex]>, Tally>,
    by_area: HashMap<RowIndex, Tally>,
}

struct VotesAround<'a> {
    votes: &'a Votes,
    own: Option<Voice>,
}

impl<'a> VotesAround<'a> {
    fn without_own(&self, tally: Option<&'a Tally>) -> TallyWithoutOwn<'a> {
        let own = self.own.filter(|_| tally.is_some());
        TallyWithoutOwn {
            total: tally
                .map_or(0, |tally| tally.total)
                .saturating_sub(u32::from(own.is_some())),
            tally,
            own,
        }
    }

    fn in_the_same_areas(&self, spot: &Spot<'_>) -> TallyWithoutOwn<'a> {
        self.without_own(self.votes.by_set.get(&spot.set()))
    }

    fn inside(&self, area: &AcceptedBoundary) -> TallyWithoutOwn<'a> {
        self.without_own(self.votes.by_area.get(&area.record_id))
    }

    fn use_the_short_name(&self, town: Town<'_>) -> bool {
        let (Some(area), Some(settlement)) = (town.area(), town.short_name()) else {
            return false;
        };
        let inside = self.inside(area);
        let by_link =
            (self.votes.id(&area.known.own.key)).map_or(0, |own| inside.of(own).by_settlement_name);
        let as_written = (self.votes.id(&settlement.key)).map_or(0, |id| inside.of(id).votes);
        inside.total >= NEIGHBOURS_THAT_COUNT && (by_link + as_written) * 2 >= inside.total
    }
}

impl Votes {
    pub(super) fn known<'a>(
        areas: impl IntoIterator<Item = &'a AcceptedBoundary>,
        dots: impl IntoIterator<Item = &'a TownDot>,
    ) -> Self {
        let mut votes = Self::default();
        let areas = areas.into_iter().collect::<Vec<_>>();
        let names = areas.iter().flat_map(|area| {
            let settlement = area.known.settlement.iter().map(|town| town.key.as_str());
            area.known.keys().chain(settlement)
        });
        let dots = dots.into_iter().map(|dot| dot.names.key.as_str());
        for key in names.chain(dots).filter(|key| !key.is_empty()) {
            if !votes.ids.contains_key(key) {
                votes
                    .ids
                    .insert(key.to_owned(), votes.names.len() as NameId);
                votes.names.push(key.to_owned());
            }
        }
        for known in areas.iter().map(|area| &area.known) {
            let own = votes.id(&known.own.key);
            let settlement = known.settlement.as_ref();
            let settlement = settlement.and_then(|town| votes.id(&town.key));
            if let (Some(own), Some(settlement)) = (own, settlement)
                && own != settlement
                && known.goes_by_its_settlement()
            {
                let held = votes.areas_of.entry(settlement).or_default();
                held.push(own);
            }
        }
        for areas in votes.areas_of.values_mut() {
            areas.sort_unstable();
            areas.dedup();
        }
        votes
    }

    fn id(&self, key: &str) -> Option<NameId> {
        self.ids.get(key).copied()
    }

    fn name(&self, id: NameId) -> &str {
        &self.names[id as usize]
    }

    pub(super) fn count<'a>(&mut self, cast: impl ParallelIterator<Item = (Spot<'a>, String)>) {
        type Shard<K> = Mutex<HashMap<K, Tally>>;
        fn add<K: Eq + std::hash::Hash>(shard: &Shard<K>, key: K, voice: Voice) {
            let mut held = shard.lock().unwrap_or_else(PoisonError::into_inner);
            held.entry(key).or_default().add(voice);
        }
        let sets: [Shard<Box<[RowIndex]>>; SHARDS] = std::array::from_fn(|_| Mutex::default());
        let areas: [Shard<RowIndex>; SHARDS] = std::array::from_fn(|_| Mutex::default());
        let known = &*self;
        cast.for_each(|(spot, said)| {
            let Some(said) = search_key(&said) else {
                return;
            };
            let voice = spot.voice(&said, known);
            for area in spot
                .areas
                .iter()
                .filter(|area| area.lies_below_the_country())
            {
                let shard = area.record_id as usize % SHARDS;
                add(&areas[shard], area.record_id, voice);
            }
            let set = spot.set();
            let shard = set.iter().sum::<RowIndex>() as usize % SHARDS;
            add(&sets[shard], set, voice);
        });
        let held = |shard: Mutex<_>| shard.into_inner().unwrap_or_else(PoisonError::into_inner);
        for (key, tally) in sets.into_iter().flat_map(held) {
            self.by_set.entry(key).or_default().merge(tally);
        }
        let held = |shard: Mutex<_>| shard.into_inner().unwrap_or_else(PoisonError::into_inner);
        for (key, tally) in areas.into_iter().flat_map(held) {
            self.by_area.entry(key).or_default().merge(tally);
        }
    }
}

#[cfg(test)]
mod tests;
