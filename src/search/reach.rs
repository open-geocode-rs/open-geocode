use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
};

use crate::{
    error::Result,
    record::{Layer, place_rank},
    util::geo::haversine_m,
};

use crate::{
    country::CountryCode,
    pack::{Reader, RowIndex},
};

use super::{
    BIAS_BANDS, TextSearchHit, TextSearchOptions, TextSearcher, autocomplete_number,
    autocomplete_query_tokens, famed::Lookup, search_key,
};

mod typed_street;
pub(crate) use typed_street::ReadAs;

pub(super) const REACH_BANDS_M: [f64; 7] = [
    50_000.0,
    100_000.0,
    200_000.0,
    500_000.0,
    1_000_000.0,
    2_000_000.0,
    5_000_000.0,
];

const REACH_IMPORTANCE: [u8; 7] = [81, 91, 101, 115, 125, 135, 148];

const HOME_DEPTH: usize = 3;

pub(super) const LOCAL_BANDS: usize = 3;

pub(crate) const FAME_GROUP: u8 = 30;

const OTHER_NAME_WIDTH: usize = 5;

pub(super) const TYPO_WIDTH: usize = 6;

const PART_TYPED_WORLDWIDE: u8 = 158;

pub(crate) const WEAK_ROW: usize = 2;

const KNOWN_NATIONWIDE: usize = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KnownFrom {
    Near,
    Everywhere,
    Afar,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Tier {
    Out,
    Reach,
    Home,
    Here,
}

pub(super) fn reach_band(importance: u8) -> usize {
    REACH_IMPORTANCE
        .iter()
        .position(|top| importance <= *top)
        .unwrap_or(REACH_BANDS_M.len())
}

fn distance_band(distance_m: f64) -> usize {
    REACH_BANDS_M
        .iter()
        .position(|band| distance_m <= *band)
        .unwrap_or(REACH_BANDS_M.len())
}

fn is_branch_category(category: &str) -> bool {
    category.starts_with("shop:") && category != "shop:mall"
        || [
            "amenity:cafe",
            "amenity:fast_food",
            "amenity:restaurant",
            "amenity:bar",
            "amenity:pub",
            "amenity:bank",
            "amenity:fuel",
            "amenity:pharmacy",
        ]
        .contains(&category)
}

pub(super) fn is_famed(layer: &str) -> bool {
    is_place(layer) || layer == Layer::Poi.as_str()
}

pub(super) fn is_place(layer: &str) -> bool {
    [
        Layer::Country,
        Layer::Region,
        Layer::District,
        Layer::Locality,
        Layer::Neighbourhood,
        Layer::Place,
    ]
    .iter()
    .any(|place| place.as_str() == layer)
}

pub(crate) fn ranks(options: &TextSearchOptions) -> bool {
    let tokens = search_key(options.query.trim())
        .map(|key| autocomplete_query_tokens(&key))
        .unwrap_or_default();
    !tokens.is_empty()
        && autocomplete_number(&tokens).is_none()
        && options.layer.as_deref().is_none_or(is_place)
}

struct Ranked {
    hit: TextSearchHit,
    begins: bool,
    other_only: bool,
    tier: Tier,
    importance: Option<u8>,
    whole: bool,
    own_whole: bool,
    weak: Option<Tier>,
    depth: usize,
    strong: bool,
    local: bool,
    yields: bool,
    settlement: Option<(bool, std::cmp::Reverse<u8>)>,
    called: Called,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Called {
    PoiFurtherIn,
    Otherwise,
    AsTyped,
}

#[derive(Debug)]
struct Folded {
    key: Option<String>,
    words: Option<String>,
}

impl Folded {
    fn of(name: &str) -> Self {
        let key = search_key(name);
        Self {
            words: key
                .as_deref()
                .map(|key| autocomplete_query_tokens(key).join(" ")),
            key,
        }
    }

    fn starts_as(&self, tokens: &[String], typos: bool) -> bool {
        self.words
            .as_deref()
            .is_some_and(|words| super::words_start_as(words, tokens, typos))
    }

    fn holds_further_in(&self, tokens: &[String], typos: bool) -> bool {
        self.words
            .as_deref()
            .is_some_and(|words| super::words_held_further_in(words, tokens, typos))
    }

    fn key_words(&self) -> impl Iterator<Item = &str> {
        self.key.iter().flat_map(|key| key.split_whitespace())
    }
}

#[derive(Debug)]
pub(super) struct RankNames {
    own: Vec<Folded>,
    alt: Vec<Folded>,
}

impl RankNames {
    fn of(pack: &Reader, record_id: RowIndex, name: &str, layer: &str) -> Result<Self> {
        let alt = if is_famed(layer) {
            alt_names(pack, record_id)?
        } else {
            Vec::new()
        };
        Ok(Self {
            own: std::iter::once(name)
                .chain(pack.language_names(record_id))
                .map(Folded::of)
                .collect(),
            alt: alt.iter().map(|name| Folded::of(name)).collect(),
        })
    }
}

impl TextSearcher {
    fn rank_names(&self, hit: &TextSearchHit) -> Result<Arc<RankNames>> {
        let layer = hit.record.layer.as_str();
        if is_famed(layer) {
            return self.known_rank_names(hit.record_id);
        }
        RankNames::of(&self.pack, hit.record_id, &hit.record.name, layer).map(Arc::new)
    }

    fn known_rank_names(&self, record_id: RowIndex) -> Result<Arc<RankNames>> {
        self.rank_names.get_or(record_id, || {
            let summary = self.pack.record_summary(record_id)?;
            RankNames::of(&self.pack, record_id, &summary.name, &summary.layer).map(Arc::new)
        })
    }
}

impl TextSearcher {
    pub(crate) fn settlements_called(
        &self,
        options: &TextSearchOptions,
        limit: usize,
    ) -> Result<Vec<TextSearchHit>> {
        let name = search_key(options.query.trim()).unwrap_or_default();
        settlements_named(self, options, &name, limit)
    }

    pub(crate) fn famed_settlements(
        &self,
        options: &TextSearchOptions,
        request: &super::Request,
    ) -> Result<Vec<TextSearchHit>> {
        let Some(famed) = &self.famed else {
            return Ok(Vec::new());
        };
        let mut found = self.famed_places(famed, options, Lookup::Forgiving, request)?;
        found.retain(|hit| is_settlement(&hit.record.layer));
        Ok(found)
    }

    pub(crate) fn known_from(
        &self,
        hit: &TextSearchHit,
        focus: Option<[f64; 2]>,
        country: Option<CountryCode>,
    ) -> Result<Option<KnownFrom>> {
        let Some(focus) = focus else {
            return Ok(Some(KnownFrom::Near));
        };
        if super::within_bias(hit, focus) {
            return Ok(Some(KnownFrom::Near));
        }
        if hit.record.layer == Layer::Country.as_str() {
            return Ok(Some(KnownFrom::Everywhere));
        }
        let Some(prominence) = self.pack.records().prominence(hit.record_id)? else {
            return Ok(None);
        };
        if prominence.importance == 0 {
            let known =
                super::known_abroad(prominence.rank()) && self.is_at_least_a("city", hit)?;
            return Ok(known.then_some(KnownFrom::Afar));
        }
        let distance = hit
            .record
            .point
            .map(|point| haversine_m(focus[0], focus[1], point.lon, point.lat));
        let at_home = country.is_some() && country_of(&self.pack, hit.record_id)? == country;
        if reach_tier(prominence.importance, distance, at_home) == Tier::Out {
            return Ok(None);
        }
        let nationwide = at_home && reach_band(prominence.importance) >= KNOWN_NATIONWIDE;
        Ok(Some(if nationwide {
            KnownFrom::Everywhere
        } else {
            KnownFrom::Afar
        }))
    }
}

pub(crate) fn rank(
    searcher: &TextSearcher,
    options: &TextSearchOptions,
    hits: Vec<TextSearchHit>,
    famous: Vec<TextSearchHit>,
    caller: &super::Caller,
    limit: usize,
) -> Result<Vec<TextSearchHit>> {
    let pack = &searcher.pack;
    let records = pack.records();
    let key = search_key(options.query.trim()).unwrap_or_default();
    let tokens = autocomplete_query_tokens(&key);
    let typed = tokens.join(" ");
    let width = super::typed_width(&typed);
    let mut around = Vec::new();
    for &id in &caller.areas {
        let names = searcher.known_rank_names(id)?;
        if names.own.iter().any(|name| name.starts_as(&tokens, false)) {
            let hit = TextSearchHit::of_record(id, pack.record_summary(id)?);
            if searcher.in_scope(options, &hit)? {
                around.push(hit);
            }
        }
    }
    let settlements = settlements_named(searcher, options, &key, limit)?;
    let mut home_names = Vec::new();
    for &id in &caller.areas {
        let names = searcher.known_rank_names(id)?;
        home_names.extend(names.own.iter().filter_map(|name| name.words.clone()));
    }
    let mut seen = HashSet::new();
    let hits = hits
        .into_iter()
        .chain(around)
        .chain(famous)
        .chain(settlements)
        .filter(|hit| seen.insert(hit.record_id))
        .collect::<Vec<_>>();
    let distance_of = |hit: &TextSearchHit| {
        options
            .focus
            .zip(hit.record.point)
            .map(|([lon, lat], point)| haversine_m(lon, lat, point.lon, point.lat))
    };
    let near = hits
        .iter()
        .filter(|hit| {
            hit.record.layer == Layer::Poi.as_str()
                && distance_of(hit).is_some_and(|distance| distance <= REACH_BANDS_M[0])
        })
        .filter_map(|hit| search_key(&hit.record.name))
        .collect::<HashSet<_>>();
    let mut ranked = Vec::with_capacity(hits.len());
    for hit in hits {
        let distance = distance_of(&hit);
        let is_poi = hit.record.layer == Layer::Poi.as_str();
        let folded = searcher.rank_names(&hit)?;
        let local_names = folded
            .own
            .iter()
            .filter_map(|name| name.words.as_deref())
            .filter_map(|name| {
                home_names.iter().find_map(|home| {
                    name.strip_prefix(home.as_str())
                        .and_then(|rest| rest.strip_prefix(' '))
                        .map(Folded::of)
                })
            })
            .collect::<Vec<_>>();
        let names = folded
            .own
            .iter()
            .chain(&local_names)
            .chain(&folded.alt)
            .collect::<Vec<_>>();
        let mut areas = Vec::new();
        let first_named = || {
            names.iter().any(|name| {
                name.key_words()
                    .any(|word| super::types_word(&tokens[0], word, false))
            })
        };
        if tokens.len() > 1
            && is_famed(&hit.record.layer)
            && first_named()
            && !named_then_placed(&names, &hit.record.label, &[], &tokens)
            && let Some(context) = pack.boundary_context(hit.record_id)?
        {
            for entry in context.admin_context.entries() {
                areas.push(searcher.known_rank_names(entry.record_id)?);
            }
        }
        let chain = is_poi
            && (is_branch(&hit)
                || distance.is_some_and(|distance| distance > REACH_BANDS_M[0])
                    && names
                        .iter()
                        .filter_map(|name| name.key.as_ref())
                        .any(|name| {
                            near.iter().any(|near| {
                                name == near
                                    || name
                                        .strip_prefix(near.as_str())
                                        .is_some_and(|rest| rest.starts_with(' '))
                            })
                        }));
        let importance = if is_famed(&hit.record.layer) && !chain {
            records
                .prominence(hit.record_id)?
                .map_or(0, |prominence| prominence.importance)
        } else {
            0
        };
        let rest = super::without_words_of_kind(&tokens, &hit);
        let is_typed = |name: &str| name == typed || rest.as_deref() == Some(name);
        let own_whole = folded.own[0].words.as_deref().is_some_and(is_typed);
        let mut weak = None;
        let mut strong = false;
        let mut yields = false;
        let (begins, other_only, whole, own_whole, tier, importance) = match importance {
            0 => (
                true,
                false,
                own_whole,
                own_whole,
                legacy_tier(&hit, distance, own_whole),
                None,
            ),
            known => {
                let starts = |at: usize, name: &Folded| {
                    (at == 0 || width >= OTHER_NAME_WIDTH) && name.starts_as(&tokens, false)
                        || width >= TYPO_WIDTH && name.starts_as(&tokens, true)
                };
                let whole_at = names
                    .iter()
                    .position(|name| name.words.as_deref().is_some_and(is_typed));
                let whole = whole_at.is_some();
                let translated = names.len() - folded.alt.len();
                let own_whole = whole_at.is_some_and(|at| at < translated);
                let covered = names
                    .iter()
                    .enumerate()
                    .filter(|(at, name)| starts(*at, name))
                    .filter_map(|(_, name)| name.key.as_deref())
                    .any(|name| 2 * width >= super::typed_width(name));
                let ends = width >= OTHER_NAME_WIDTH
                    && names[..translated].iter().any(|name| {
                        name.key
                            .as_deref()
                            .and_then(|name| name.strip_suffix(typed.as_str()))
                            .is_some_and(|head| head.ends_with(' '))
                    });
                let begins = whole
                    || ends
                    || names[..translated]
                        .iter()
                        .filter_map(|name| name.words.as_deref())
                        .any(|name| words_in_order(name, &tokens))
                    || names.iter().enumerate().any(|(at, name)| starts(at, name))
                    || named_then_placed(&names, &hit.record.label, &areas, &tokens);
                let begins_own = own_whole
                    || names[..translated]
                        .iter()
                        .enumerate()
                        .any(|(at, name)| starts(at, name))
                    || named_then_placed(&names[..translated], &hit.record.label, &areas, &tokens);
                let home =
                    caller.country.is_some() && country_of(pack, hit.record_id)? == caller.country;
                let known_for = if whole || known > PART_TYPED_WORLDWIDE {
                    known
                } else {
                    known.min(REACH_IMPORTANCE[REACH_IMPORTANCE.len() - 1])
                };
                let reach = reach_tier(known_for, distance, home);
                let tier = match (distance, reach) {
                    _ if begins_own && caller.areas.contains(&hit.record_id) => Tier::Here,
                    (Some(distance), _) if own_whole && distance <= REACH_BANDS_M[0] => {
                        yields = reach != Tier::Home;
                        Tier::Here
                    }
                    (Some(distance), Tier::Reach | Tier::Home)
                        if !(whole || covered || begins_own && known > PART_TYPED_WORLDWIDE) =>
                    {
                        if distance <= REACH_BANDS_M[0] {
                            Tier::Reach
                        } else {
                            Tier::Out
                        }
                    }
                    (_, tier) => tier,
                };
                weak = (begins && tier == Tier::Out && reach == Tier::Home).then_some(reach);
                strong = reach == Tier::Home;
                (
                    begins,
                    begins && !begins_own,
                    whole,
                    own_whole,
                    tier,
                    Some(known),
                )
            }
        };
        let depth = if caller.areas.contains(&hit.record_id) {
            usize::MAX - 1 - fineness(&hit.record.layer)
        } else {
            usize::MAX
        };
        let local =
            distance.is_some_and(|distance| usize::from(super::focus_band(distance)) < LOCAL_BANDS);
        let strong = strong || local;
        let named = || {
            let mut own = folded.own.iter().chain(&folded.alt);
            own.any(|name| name.words.as_deref().is_some_and(is_typed))
        };
        let settlement = if importance.is_none() && is_settlement(&hit.record.layer) && named() {
            Some((own_whole, size(pack, hit.record_id)?))
        } else {
            None
        };
        let typos = width >= TYPO_WIDTH;
        let mut own = folded.own.iter();
        let called = if own_whole
            || is_place(&hit.record.layer) && own.any(|name| name.starts_as(&tokens, typos))
        {
            Called::AsTyped
        } else if is_poi && own.any(|name| name.holds_further_in(&tokens, typos)) {
            Called::PoiFurtherIn
        } else {
            Called::Otherwise
        };
        ranked.push(Ranked {
            hit,
            begins,
            other_only,
            tier,
            importance,
            whole,
            own_whole,
            weak,
            depth,
            strong,
            local,
            yields,
            settlement,
            called,
        });
    }

    let mut ranked = merge_items(pack, ranked)?;
    let band_of = |entry: &Ranked| distance_of(&entry.hit).map(super::focus_band);
    let nearest_famed = ranked
        .iter()
        .filter(|entry| entry.importance.is_some() && entry.begins && entry.tier > Tier::Out)
        .filter_map(band_of)
        .min();
    for entry in &mut ranked {
        if entry.importance.is_none()
            && entry.tier == Tier::Here
            && band_of(entry)
                .zip(nearest_famed)
                .is_some_and(|(own, famed)| own > famed)
        {
            entry.tier = Tier::Reach;
        }
    }
    let best = ranked
        .iter()
        .filter(|entry| entry.begins && entry.tier > Tier::Out)
        .filter_map(|entry| entry.importance)
        .max()
        .unwrap_or_default();
    for entry in &mut ranked {
        if entry.yields
            && entry
                .importance
                .is_some_and(|importance| best - importance >= FAME_GROUP)
        {
            entry.tier = Tier::Reach;
        }
    }
    let promoted = |entry: &Ranked| {
        entry.tier > Tier::Out
            && entry.whole
            && entry
                .importance
                .is_some_and(|importance| best - importance < FAME_GROUP)
    };
    let own_promoted = ranked
        .iter()
        .any(|entry| promoted(entry) && entry.own_whole);
    let mut buckets: BTreeMap<(bool, bool, bool, Tier), Vec<Ranked>> = BTreeMap::new();
    for entry in ranked {
        buckets
            .entry((
                entry.begins && !(own_promoted && entry.other_only),
                entry.tier > Tier::Out,
                entry.tier == Tier::Here || promoted(&entry) && (entry.own_whole || !own_promoted),
                entry.tier,
            ))
            .or_default()
            .push(entry);
    }

    let mut out = Vec::new();
    for entries in buckets.into_values().rev() {
        let one_is_called_so = entries
            .iter()
            .any(|entry| entry.tier > Tier::Out && entry.called == Called::AsTyped);
        let (famed, legacy): (Vec<_>, Vec<_>) = entries
            .into_iter()
            .partition(|entry| entry.importance.is_some());
        let (strong, weak): (Vec<_>, Vec<_>) = famed.into_iter().partition(|entry| entry.strong);
        let (weak_local, weak): (Vec<_>, Vec<_>) = weak.into_iter().partition(|entry| entry.local);
        let (local, legacy): (Vec<_>, Vec<_>) = legacy.into_iter().partition(|entry| {
            entry.local && !(one_is_called_so && entry.called == Called::PoiFurtherIn)
        });
        let (mut settled, legacy): (Vec<_>, Vec<_>) = legacy
            .into_iter()
            .partition(|entry| entry.settlement.is_some());
        settled.sort_by_key(|entry| std::cmp::Reverse(entry.settlement));
        out.extend(fame_ordered(strong));
        out.extend(fame_ordered(weak_local));
        out.extend(local);
        out.extend(fame_ordered(weak));
        out.extend(settled);
        out.extend(legacy);
    }
    if let Some(at) = out
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.weak.is_some())
        .max_by_key(|(at, entry)| (entry.weak, entry.importance, std::cmp::Reverse(*at)))
        .map(|(at, _)| at)
        && at > WEAK_ROW
    {
        let entry = out.remove(at);
        out.insert(WEAK_ROW, entry);
    }
    super::rank_window::nearer_first(
        &mut out,
        options.focus,
        |entry| &entry.hit,
        |entry| (entry.begins, entry.other_only, entry.whole, entry.own_whole),
    );
    let mut out = out.into_iter().map(|entry| entry.hit).collect::<Vec<_>>();
    out.truncate(limit);
    Ok(out)
}

fn is_settlement(layer: &str) -> bool {
    is_place(layer)
        && ![Layer::Neighbourhood, Layer::Place]
            .map(Layer::as_str)
            .contains(&layer)
}

fn size(pack: &Reader, record_id: RowIndex) -> Result<std::cmp::Reverse<u8>> {
    let rank = pack
        .records()
        .place_type(record_id)?
        .as_deref()
        .and_then(place_rank);
    Ok(std::cmp::Reverse(rank.unwrap_or(u8::MAX)))
}

fn settlements_named(
    searcher: &TextSearcher,
    options: &TextSearchOptions,
    name: &str,
    limit: usize,
) -> Result<Vec<TextSearchHit>> {
    let records = searcher.pack.records();
    let mut found = Vec::new();
    for id in searcher.queries().area_rows(name)? {
        if !is_settlement(records.header(id)?.layer.as_str()) {
            continue;
        }
        let known = records
            .prominence(id)?
            .map_or(0, |prominence| prominence.importance);
        let (_, lon, lat) = records.point(id)?;
        let distance = options.focus.map_or(0.0, |[from_lon, from_lat]| {
            haversine_m(from_lon, from_lat, lon, lat)
        });
        found.push((
            std::cmp::Reverse((known, size(&searcher.pack, id)?)),
            distance,
            id,
        ));
    }
    found.sort_by(
        |(rank, distance, id), (other_rank, other_distance, other)| {
            rank.cmp(other_rank)
                .then(distance.total_cmp(other_distance))
                .then(id.cmp(other))
        },
    );
    let mut settlements = Vec::new();
    for (_, _, id) in found {
        if settlements.len() == limit {
            break;
        }
        let mut hit = TextSearchHit::of_record(id, searcher.pack.record_summary(id)?);
        if searcher.in_scope(options, &hit)? {
            hit.highlights = super::typed_highlights(&options.query, &hit.record.label);
            settlements.push(hit);
        }
    }
    Ok(settlements)
}

fn fame_ordered(mut famed: Vec<Ranked>) -> impl Iterator<Item = Ranked> {
    famed.sort_by_key(|entry| std::cmp::Reverse(entry.importance));
    let mut grouped = Vec::with_capacity(famed.len());
    let mut leader = None;
    let mut group = 0usize;
    for entry in famed {
        let importance = entry.importance.unwrap_or_default();
        match leader {
            Some(top) if top - importance < FAME_GROUP => {}
            _ => {
                leader = Some(importance);
                group += 1;
            }
        }
        grouped.push((group, entry));
    }
    grouped.sort_by_key(|(group, entry)| {
        (
            *group,
            !entry.whole,
            entry.other_only,
            entry.depth,
            !entry.local,
            std::cmp::Reverse(entry.importance),
        )
    });
    grouped.into_iter().map(|(_, entry)| entry)
}

pub(super) fn names_in_order(name: &str, tokens: &[String]) -> bool {
    super::name_words(name).is_some_and(|name| words_in_order(&name, tokens))
}

fn words_in_order(name: &str, tokens: &[String]) -> bool {
    let mut words = name.split_whitespace();
    let last = tokens.len().saturating_sub(1);
    tokens.len() > 1
        && tokens
            .iter()
            .enumerate()
            .all(|(at, typed)| words.any(|word| super::types_word(typed, word, at == last)))
}

fn named_then_placed(
    names: &[&Folded],
    label: &str,
    areas: &[Arc<RankNames>],
    tokens: &[String],
) -> bool {
    if tokens.len() < 2 {
        return false;
    }
    let named = names
        .iter()
        .flat_map(|name| name.key_words())
        .collect::<Vec<_>>();
    if !named
        .iter()
        .any(|word| super::types_word(&tokens[0], word, false))
    {
        return false;
    }
    let label = search_key(label).unwrap_or_default();
    let placed = label
        .split_whitespace()
        .chain(
            areas
                .iter()
                .flat_map(|area| &area.own[1..])
                .flat_map(Folded::key_words),
        )
        .collect::<Vec<_>>();
    let last = tokens.len() - 1;
    tokens.iter().enumerate().all(|(at, typed)| {
        named
            .iter()
            .chain(&placed)
            .any(|word| super::types_word(typed, word, at == last))
    })
}

fn merge_items(pack: &Reader, ranked: Vec<Ranked>) -> Result<Vec<Ranked>> {
    let mut kept: Vec<(Ranked, Twin)> = Vec::with_capacity(ranked.len());
    'entries: for mut entry in ranked {
        let mut entry_item = item(pack, &entry.hit)?;
        for (held, held_item) in &mut kept {
            let Some(swap) = twin(pack, (&held.hit, *held_item), (&entry.hit, entry_item))? else {
                continue;
            };
            if swap {
                std::mem::swap(&mut held.hit, &mut entry.hit);
                std::mem::swap(held_item, &mut entry_item);
            }
            let own = held.begins && !held.other_only || entry.begins && !entry.other_only;
            held.begins |= entry.begins;
            held.other_only = held.begins && !own;
            held.whole |= entry.whole;
            held.own_whole |= entry.own_whole;
            held.tier = held.tier.max(entry.tier);
            held.importance = held.importance.max(entry.importance);
            held.settlement = match (held.settlement, entry.settlement) {
                (Some(one), Some(other)) => Some(one.max(other)),
                (one, other) => one.or(other),
            };
            held.called = held.called.max(entry.called);
            continue 'entries;
        }
        kept.push((entry, entry_item));
    }
    Ok(kept.into_iter().map(|(entry, _)| entry).collect())
}

pub(crate) fn merge_twins(pack: &Reader, hits: Vec<TextSearchHit>) -> Result<Vec<TextSearchHit>> {
    let mut kept: Vec<(TextSearchHit, Twin)> = Vec::with_capacity(hits.len());
    'hits: for hit in hits {
        let hit_item = item(pack, &hit)?;
        for (held, held_item) in &mut kept {
            if let Some(swap) = twin(pack, (held, *held_item), (&hit, hit_item))? {
                if swap {
                    *held = hit;
                    *held_item = hit_item;
                }
                continue 'hits;
            }
        }
        kept.push((hit, hit_item));
    }
    Ok(kept.into_iter().map(|(hit, _)| hit).collect())
}

type Twin = Option<Option<u32>>;

fn item(pack: &Reader, hit: &TextSearchHit) -> Result<Twin> {
    let poi = hit.record.layer == Layer::Poi.as_str();
    if !(is_place(&hit.record.layer) || poi) || is_branch(hit) {
        return Ok(None);
    }
    Ok(Some(pack.records().wikidata(hit.record_id)?))
}

fn twin(
    pack: &Reader,
    (held, held_item): (&TextSearchHit, Twin),
    (entry, entry_item): (&TextSearchHit, Twin),
) -> Result<Option<bool>> {
    let (held_place, entry_place) = (is_place(&held.record.layer), is_place(&entry.record.layer));
    let (Some(held_item), Some(entry_item)) = (held_item, entry_item) else {
        return Ok(None);
    };
    if let (Some(left), Some(right)) = (held_item, entry_item)
        && left == right
    {
        return Ok(Some(if held_place && entry_place {
            fineness(&entry.record.layer) > fineness(&held.record.layer)
        } else {
            names_count(pack, entry)? > names_count(pack, held)?
        }));
    }
    let outer = |hit: &TextSearchHit| hit.record.layer == Layer::District.as_str();
    let town = |hit: &TextSearchHit| hit.record.layer == Layer::Locality.as_str();
    let (district, locality, swap) = match (outer(held), town(held), outer(entry), town(entry)) {
        (true, _, _, true) => (held, entry, true),
        (_, true, true, _) => (entry, held, false),
        _ => return Ok(None),
    };
    let near = district
        .record
        .point
        .zip(locality.record.point)
        .is_some_and(|(a, b)| haversine_m(a.lon, a.lat, b.lon, b.lat) <= REACH_BANDS_M[0]);
    if !near {
        return Ok(None);
    }
    let names = |hit: &TextSearchHit| -> Result<HashSet<String>> {
        let alt_names = alt_names(pack, hit.record_id)?;
        Ok(std::iter::once(hit.record.name.as_str())
            .chain(pack.language_names(hit.record_id))
            .chain(alt_names.iter().map(String::as_str))
            .filter_map(search_key)
            .collect())
    };
    if names(district)?.is_disjoint(&names(locality)?) {
        return Ok(None);
    }
    let inside = pack
        .boundary_context(locality.record_id)?
        .is_some_and(|context| {
            context
                .admin_context
                .entries()
                .iter()
                .any(|area| area.record_id == district.record_id)
        });
    Ok(inside.then_some(swap))
}

fn names_count(pack: &Reader, hit: &TextSearchHit) -> Result<usize> {
    let alt_names = alt_names(pack, hit.record_id)?.len();
    Ok(pack.language_names(hit.record_id).count() + alt_names)
}

pub(super) fn alt_names(pack: &Reader, record_id: RowIndex) -> Result<Vec<String>> {
    Ok(match pack.records().record(record_id)? {
        crate::record::Record::Poi(record) => record.alt_names,
        crate::record::Record::Place(_, record) => record.alt_names,
        _ => Vec::new(),
    })
}

fn is_branch(hit: &TextSearchHit) -> bool {
    hit.record.brand.is_some()
        || hit
            .record
            .category
            .as_deref()
            .is_some_and(is_branch_category)
}

fn fineness(layer: &str) -> usize {
    [
        Layer::Country,
        Layer::Region,
        Layer::District,
        Layer::Neighbourhood,
        Layer::Locality,
    ]
    .iter()
    .position(|place| place.as_str() == layer)
    .unwrap_or(0)
}

pub(crate) fn country_of(pack: &Reader, record_id: RowIndex) -> Result<Option<CountryCode>> {
    if let Some(code) = pack.country_code(record_id) {
        return Ok(Some(code));
    }
    Ok(pack.boundary_context(record_id)?.and_then(|context| {
        context
            .admin_context
            .entries()
            .iter()
            .find_map(|entry| pack.country_code(entry.record_id))
    }))
}

pub(crate) fn in_countries(pack: &Reader, record: RowIndex, asked: &[String]) -> Result<bool> {
    let wanted = |code: &CountryCode| {
        asked
            .iter()
            .any(|asked| CountryCode::parse(asked).as_ref() == Some(code))
    };
    Ok(asked.iter().all(|asked| asked.trim().is_empty())
        || country_of(pack, record)?.as_ref().is_some_and(wanted)
        || pack
            .territories(record, &pack.enclosing_areas(record)?)
            .any(wanted))
}

pub(super) fn reaches(importance: u8, distance_m: f64) -> bool {
    reach_tier(importance, Some(distance_m), true) > Tier::Out
}

fn reach_tier(importance: u8, distance: Option<f64>, same_country: bool) -> Tier {
    let reach = reach_band(importance);
    let at = match distance {
        Some(distance) => distance_band(distance) + usize::from(!same_country),
        None => REACH_BANDS_M.len(),
    }
    .min(REACH_BANDS_M.len());
    if at + HOME_DEPTH - 1 <= reach {
        Tier::Home
    } else if at <= reach {
        Tier::Reach
    } else {
        Tier::Out
    }
}

fn legacy_tier(hit: &TextSearchHit, distance: Option<f64>, whole: bool) -> Tier {
    let Some(distance) = distance else {
        return Tier::Out;
    };
    let near = usize::from(super::focus_band(distance)) < BIAS_BANDS;
    let own = hit.named_place && whole && hit.record.layer != Layer::Neighbourhood.as_str();
    match (near, own) {
        (true, true) => Tier::Here,
        (true, false) => Tier::Reach,
        _ => Tier::Out,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_words_found_in_order_inside_a_name_begin_it() {
        let tokens = ["eaton".to_string(), "cen".to_string()];
        assert!(names_in_order("CF Toronto Eaton Centre", &tokens));
        assert!(!names_in_order("Centre Eaton", &tokens));
        assert!(!names_in_order("Eaton Centre", &tokens[..1]));
    }

    #[test]
    fn a_shop_or_cafe_is_a_branch_and_a_monument_is_not() {
        assert!(is_branch_category("shop:supermarket"));
        assert!(is_branch_category("amenity:cafe"));
        assert!(!is_branch_category("historic:monument"));
        assert!(!is_branch_category("shop:mall"));
        assert!(!is_branch_category("aeroway:aerodrome"));
    }

    #[test]
    fn a_place_better_known_reaches_farther() {
        assert_eq!(reach_band(77), 0);
        assert_eq!(reach_band(114), 3);
        assert_eq!(reach_band(144), 6);
        assert_eq!(reach_band(150), REACH_BANDS_M.len());
    }

    #[test]
    fn a_caller_deep_inside_a_places_reach_is_at_home() {
        assert_eq!(reach_tier(144, Some(168_000.0), false), Tier::Home);
        assert_eq!(reach_tier(144, Some(650_000.0), false), Tier::Reach);
        assert_eq!(reach_tier(143, Some(650_000.0), true), Tier::Home);
        assert_eq!(reach_tier(77, Some(600_000.0), true), Tier::Out);
        assert_eq!(reach_tier(150, Some(17_000_000.0), false), Tier::Reach);
        assert_eq!(reach_tier(169, Some(5_570_000.0), false), Tier::Reach);
        assert_eq!(reach_tier(169, None, false), Tier::Reach);
        assert_eq!(reach_tier(144, None, false), Tier::Out);
    }
}
