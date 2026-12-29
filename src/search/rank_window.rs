use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet, hash_map::Entry},
    io,
    ops::Range,
};

use tantivy::{
    DocAddress, DocId, DocSet, Score, Searcher, SegmentReader,
    collector::{ScoreSegmentTweaker, ScoreTweaker},
    columnar::{Column, StrColumn},
    index::SegmentId,
    postings::SegmentPostings,
    query::{EnableScoring, Query, Weight},
    schema::IndexRecordOption,
};

use super::{
    BIAS_BANDS, ExtentColumns, FAME_TIER, NEAR_MARGIN_DEGREES, POSTCODE_NEARNESS_BANDS_M,
    QueryPostcode, Ranking, Request, SegmentColumns, TextSearchHit, bias_bounds,
    estimate::{Estimator, NEIGHBOUR_STREET_RADIUS_M},
    known_abroad, near, number_runs, quantized_bounds,
    queries::Queries,
    street_or_place, top, typo_distance, unit_of_number, unit_rank,
};
use crate::country::CountryCode;
use crate::{
    confidence::Features,
    error::{Error, Result},
    geo::{dequantize, quantize},
    pack::{Point, PointPrecision, RowIndex, Summary},
    parse::lattice,
    rank::Signals,
    record::{Layer, ObjectType, Prominence},
    text_index::{address_number_terms, flat_number_term, street_search_text},
    util::{
        fold::{exact_key, search_key},
        geo::haversine_m,
    },
};

const RANK_WINDOW_FACTOR: usize = 3;
pub(super) const MAX_RANK_WINDOW: usize = 256;
pub(super) const TIE_WINDOW: usize = 1_024;
const HELD_SCORES: usize = 1 << 16;
const AT_ADDRESS_RADIUS_M: f64 = NEIGHBOUR_STREET_RADIUS_M;

pub(super) struct RankWindow<'a> {
    searcher: &'a Searcher,
    ranking: &'a Ranking,
    estimator: Estimator<'a>,
}

impl<'a> super::documents::Documents<'a> {
    pub(super) fn rank_window<'s>(
        &self,
        searcher: &'s Searcher,
        ranking: &'s Ranking,
    ) -> RankWindow<'s>
    where
        'a: 's,
    {
        RankWindow {
            searcher,
            ranking,
            estimator: self.estimator(),
        }
    }

    pub(super) fn ranked_hits(
        &self,
        query: &dyn Query,
        ranking: &Ranking,
        limit: usize,
        request: &Request,
        accept: &mut impl FnMut(&TextSearchHit) -> Result<bool>,
    ) -> Result<Vec<TextSearchHit>> {
        let searcher = self.queries.reader.searcher();
        let rank = self.rank_window(&searcher, ranking);
        let window = limit
            .saturating_mul(RANK_WINDOW_FACTOR)
            .min(MAX_RANK_WINDOW)
            .max(limit);
        let statistics = self.queries.house_statistics(&searcher);
        let weight = query.weight(EnableScoring::enabled_from_statistics_provider(
            &statistics,
            &searcher,
        ))?;
        let keys = rank.keys();
        if !(ranking.near_first || ranking.fame_first) {
            let top_docs =
                rank.plain_documents(weight.as_ref(), &keys, window, HELD_SCORES, request)?;
            return rank.rank_documents(top_docs, limit, accept);
        }
        let mut collect = |ranges: Option<&near::Ranges>| -> Result<_> {
            let mut ranked = top::Ranked::new(&keys, &searcher, window);
            let outside = top::walk(
                &searcher,
                weight.as_ref(),
                ranges,
                request,
                |address, score| ranked.offer(address, score),
            )?;
            let hits = rank.rank_documents(ranked.into_sorted(), limit, accept)?;
            Ok((hits, outside))
        };
        if let Some(ranges) = self.near_ranges(ranking) {
            let (hits, outside) = collect(Some(&ranges))?;
            if !hits.is_empty() || !outside {
                return Ok(hits);
            }
        }
        collect(None).map(|(hits, _)| hits)
    }

    fn near_ranges(&self, ranking: &Ranking) -> Option<near::Ranges> {
        let focus = ranking
            .focus
            .filter(|_| ranking.regional && ranking.near_first)?;
        let [min_lon, min_lat, max_lon, max_lat] = quantized_bounds(bias_bounds(focus));
        let margin = i64::from(quantize(NEAR_MARGIN_DEGREES).unwrap_or(0));
        Some(self.queries.blocks.overlapping([
            min_lon - margin,
            min_lat - margin,
            max_lon + margin,
            max_lat + margin,
        ]))
    }
}

impl RankWindow<'_> {
    pub(super) fn plain_documents(
        &self,
        weight: &dyn Weight,
        keys: &RankKeys<'_>,
        window: usize,
        held_scores: usize,
        request: &Request,
    ) -> Result<Vec<(RankKey, DocAddress)>> {
        let tie = |scored: &[(Score, DocAddress)], window: usize| {
            scored.len() >= window && window > 1 && scored[window - 1].0 == scored[window - 2].0
        };
        let mut scored = top::Top::new(TIE_WINDOW.max(window));
        let mut ranked = top::Ranked::new(keys, self.searcher, window);
        let mut held = Vec::new();
        let mut streaming = false;
        top::walk(self.searcher, weight, None, request, |address, score| {
            scored.offer(score, address);
            if streaming {
                return ranked.offer(address, score);
            }
            held.push((score, address));
            if held.len() >= held_scores {
                for (score, address) in std::mem::take(&mut held) {
                    ranked.offer(address, score)?;
                }
                streaming = true;
            }
            Ok(())
        })?;
        let mut scored = scored.into_sorted();
        if !tie(&scored, window) {
            scored.truncate(window);
        }
        if !tie(&scored, TIE_WINDOW) {
            let mut top_docs = self.keyed_documents(scored)?;
            top_docs.truncate(window);
            return Ok(top_docs);
        }
        let scored = held.len().min(request.room());
        request.walk(scored);
        for (score, address) in held.into_iter().take(scored) {
            ranked.offer(address, score)?;
        }
        Ok(ranked.into_sorted())
    }

    pub(super) fn keys(&self) -> RankKeys<'_> {
        RankKeys {
            ranking: self.ranking,
            columns: self.estimator.columns,
        }
    }

    fn keyed_documents(
        &self,
        scored: Vec<(Score, DocAddress)>,
    ) -> Result<Vec<(RankKey, DocAddress)>> {
        let keys = self.keys();
        let mut tweakers = HashMap::<u32, SegmentRankKeys>::new();
        let mut top_docs = Vec::with_capacity(scored.len());
        for (text_score, doc) in scored {
            let tweaker = match tweakers.entry(doc.segment_ord) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    entry.insert(keys.segment(self.searcher.segment_reader(doc.segment_ord))?)
                }
            };
            top_docs.push((tweaker.score(doc.doc_id, text_score), doc));
        }
        top_docs.sort_by(|(left, left_doc), (right, right_doc)| {
            right
                .partial_cmp(left)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| left_doc.cmp(right_doc))
        });
        Ok(top_docs)
    }

    pub(super) fn rank_documents(
        &self,
        top_docs: Vec<(RankKey, DocAddress)>,
        limit: usize,
        accept: &mut impl FnMut(&TextSearchHit) -> Result<bool>,
    ) -> Result<Vec<TextSearchHit>> {
        let query_words = self
            .ranking
            .query_words
            .search
            .iter()
            .map(String::as_str)
            .collect::<HashSet<_>>();
        let mut cutoff = None;
        let mut hits = Vec::new();
        let mut abbreviations = Vec::new();
        let mut placed = 0;
        let mut secured = 0;
        for (key, doc) in top_docs {
            crate::stop::check()?;
            if let Some(enough) = self.ranking.enough {
                while hits
                    .get(secured)
                    .is_some_and(|(held, _, _): &(RankKey, _, _)| held.cmp_evidence(&key).is_gt())
                {
                    secured += 1;
                }
                if secured >= enough {
                    break;
                }
            }
            if cutoff
                .as_ref()
                .is_some_and(|cutoff| key.cmp_evidence(cutoff).is_lt())
            {
                break;
            }
            let (first, count) = document_records(self.estimator.columns, self.searcher, doc)?;
            let country = document_country(self.estimator.columns, self.searcher, doc)?;
            for (record_id, abbreviated, under) in self.hit_records(first, count)? {
                let held = self.estimator.pack.hydrated(record_id)?;
                let mut record = held.summary.clone();
                if let Some(number) = self.ranking.house_number
                    && record.layer == Layer::Interpolation.as_str()
                    && !self
                        .estimator
                        .estimate_house(record_id, number, &mut record)?
                {
                    continue;
                }
                if self.ranking.numbered && record.layer == Layer::Street.as_str() {
                    self.estimator
                        .place_on_street_line(record_id, &mut record)?;
                }
                let disputed = held.disputed;
                let hit = TextSearchHit {
                    score: key.text_score,
                    features: Features {
                        country,
                        disputed,
                        ..Features::default()
                    },
                    ..TextSearchHit::of_record(record_id, record)
                };
                if !accept(&hit)? {
                    continue;
                }
                if hit.record.layer != Layer::Poi.as_str() || self.ranking.sought.is_empty() {
                    placed += 1;
                }
                hits.push((
                    RankKey {
                        stated: key.stated && !under,
                        ..key.clone()
                    },
                    TieBreak::new(
                        &hit.record,
                        Prior {
                            place_rank: held.place_rank,
                            prominence: held.prominence,
                            disputed,
                        },
                        &query_words,
                        self.ranking,
                    ),
                    hit,
                ));
                abbreviations.push(abbreviated);
            }
            if !self.ranking.numbered && cutoff.is_none() && placed >= limit {
                cutoff = Some(key);
            }
        }
        retain_sure_abbreviations(&mut hits, &abbreviations, self.ranking);
        let demoted = self.demoted(hits.iter().map(|(_, _, hit)| hit))?;
        let mut hits = hits.into_iter().zip(demoted).collect::<Vec<_>>();
        hits.sort_by(
            |((left_key, left_tie, _), left_demoted),
             ((right_key, right_tie, _), right_demoted)| {
                left_demoted
                    .cmp(right_demoted)
                    .then_with(|| right_key.cmp_evidence(left_key))
                    .then_with(|| left_tie.cmp(right_tie))
            },
        );
        hits.truncate(limit);
        let small = |value: usize| value.min(usize::from(u8::MAX)) as u8;
        Ok(hits
            .into_iter()
            .enumerate()
            .map(|(rank, ((key, tie, mut hit), demoted))| {
                hit.signals = Signals {
                    house_level: key.house_level,
                    stated: key.stated,
                    postcode_agreement: key.postcode_agreement,
                    name_words: key.name_words,
                    place_rank: key.place_rank,
                    extra_street_words: small(tie.extra_street_words),
                    unit: tie.unit,
                    extra_name_words: small(tie.extra_name_words),
                    missing_query_words: small(tie.missing_query_words),
                    inexact_query_words: small(tie.inexact_query_words),
                    focus_band: tie.focus_band,
                    precision: tie.precision,
                    poi: hit.record.layer == Layer::Poi.as_str(),
                    demoted,
                    window_rank: rank.min(usize::from(u16::MAX)) as u16,
                    ..Signals::default()
                };
                hit.named_place = key.named_place;
                hit
            })
            .collect())
    }

    fn demoted<'a>(
        &self,
        hits: impl Iterator<Item = &'a TextSearchHit> + Clone,
    ) -> Result<Vec<bool>> {
        if !hits
            .clone()
            .any(|hit| hit.record.layer == Layer::Poi.as_str())
        {
            return Ok(vec![false; hits.count()]);
        }
        let anchors = hits
            .clone()
            .filter(|hit| {
                [Layer::Address, Layer::Interpolation, Layer::Street]
                    .iter()
                    .any(|layer| hit.record.layer == layer.as_str())
            })
            .map(|hit| (hit, unaccounted(hit, self.ranking)))
            .filter(|(_, unaccounted)| self.ranking.numbered || unaccounted.is_empty())
            .collect::<Vec<_>>();
        let mut demoted = Vec::new();
        for hit in hits {
            if anchors.is_empty() || hit.record.layer != Layer::Poi.as_str() {
                demoted.push(false);
                continue;
            }
            let names = self
                .estimator
                .pack
                .records()
                .names(hit.record_id)?
                .iter()
                .filter_map(|name| search_key(name))
                .flat_map(|name| {
                    name.split_whitespace()
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                })
                .collect::<HashSet<_>>();
            let mut confirms = false;
            for (anchor, unaccounted) in &anchors {
                if !unaccounted.is_empty()
                    && unaccounted.iter().all(|word| names.contains(*word))
                    && self.stands_at(hit, anchor)?
                {
                    confirms = true;
                    break;
                }
            }
            demoted.push(!confirms);
        }
        Ok(demoted)
    }

    fn stands_at(&self, poi: &TextSearchHit, anchor: &TextSearchHit) -> Result<bool> {
        let street =
            |hit: &TextSearchHit| street_or_place(&hit.record).and_then(street_search_text);
        let number = |hit: &TextSearchHit| {
            hit.record
                .address
                .housenumber
                .as_deref()
                .and_then(search_key)
        };
        let anchor_street = street(anchor);
        if anchor_street.is_some()
            && street(poi) == anchor_street
            && (number(anchor).is_none() || number(poi) == number(anchor))
        {
            return Ok(true);
        }
        let (Some(at), Some(from)) = (poi.record.point, anchor.record.point) else {
            return Ok(false);
        };
        match anchor_street {
            Some(name) if anchor.record.layer == Layer::Street.as_str() => {
                self.estimator.on_named_street([at.lon, at.lat], &name)
            }
            _ => Ok(haversine_m(at.lon, at.lat, from.lon, from.lat) <= AT_ADDRESS_RADIUS_M),
        }
    }

    pub(super) fn hit_records(
        &self,
        first: RowIndex,
        count: u64,
    ) -> Result<Vec<(RowIndex, Option<String>, bool)>> {
        if self.ranking.number_texts.is_empty()
            || self.estimator.pack.records().header(first)?.layer != Layer::Address
        {
            return Ok(vec![(first, None, false)]);
        }
        let mut matched = Vec::new();
        let mut units = Vec::new();
        let sought = |term: &String| {
            self.ranking.number_texts.contains(term)
                || self
                    .ranking
                    .flat_text
                    .as_ref()
                    .is_some_and(|flat| term == flat)
        };
        self.estimator.pack.records().address_numbers(
            first,
            count,
            |record_id, stated, unit| {
                let mut abbreviated = None;
                let mut under = false;
                for term in address_number_terms(stated) {
                    if sought(&term) {
                        matched.push((record_id, None, false));
                        return Ok(());
                    }
                    if abbreviated.is_none() && self.ranking.abbreviated_numbers.contains(&term) {
                        abbreviated = Some(term);
                    } else if matched.is_empty() && !under {
                        under = self
                            .ranking
                            .number_texts
                            .iter()
                            .any(|text| unit_of_number(&term, text));
                    }
                }
                if flat_number_term(stated, unit).is_some_and(|term| sought(&term)) {
                    matched.push((record_id, None, false));
                } else if abbreviated.is_some() {
                    matched.push((record_id, abbreviated, false));
                } else if under {
                    units.push((record_id, None, true));
                }
                Ok(())
            },
        )?;
        if matched.is_empty() {
            return Ok(units);
        }
        Ok(matched)
    }
}

fn unaccounted<'a>(hit: &TextSearchHit, ranking: &'a Ranking) -> Vec<&'a String> {
    let street = street_or_place(&hit.record);
    let words = street
        .and_then(search_key)
        .iter()
        .flat_map(|street| street.split_whitespace())
        .map(str::to_string)
        .collect::<Vec<_>>();
    ranking
        .sought
        .iter()
        .filter(|word| {
            !words.iter().any(|street| {
                *street == word.text
                    || word.corrected.as_ref() == Some(street)
                    || lattice::other_forms(&word.text).contains(street)
                    || typo_distance(&word.text, street).is_some()
            })
        })
        .map(|word| &word.text)
        .collect()
}

pub(super) fn document_country(
    columns: &HashMap<SegmentId, SegmentColumns>,
    searcher: &Searcher,
    doc: DocAddress,
) -> Result<Option<CountryCode>> {
    let columns = segment_columns(columns, searcher, doc.segment_ord)?;
    let Some(column) = &columns.country_code else {
        return Ok(None);
    };
    let mut code = String::new();
    for ord in column.term_ords(doc.doc_id) {
        if column.ord_to_str(ord, &mut code)? {
            return Ok(CountryCode::parse(&code));
        }
    }
    Ok(None)
}

pub(super) fn segment_columns<'a>(
    columns: &'a HashMap<SegmentId, SegmentColumns>,
    searcher: &Searcher,
    segment_ord: u32,
) -> Result<&'a SegmentColumns> {
    columns
        .get(&searcher.segment_reader(segment_ord).segment_id())
        .ok_or_else(|| Error::Inconsistent("text index segment has no fast fields".into()))
}

pub(super) fn document_records(
    columns: &HashMap<SegmentId, SegmentColumns>,
    searcher: &Searcher,
    doc: DocAddress,
) -> Result<(RowIndex, u64)> {
    let columns = segment_columns(columns, searcher, doc.segment_ord)?;
    let record_id = columns
        .record_id
        .values_for_doc(doc.doc_id)
        .next()
        .ok_or_else(|| {
            Error::Inconsistent("text index hit is missing structured record_id".into())
        })?;
    let count = columns.record_count.first(doc.doc_id).unwrap_or(1);
    Ok((record_id, count))
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct RankKey {
    fame: u64,
    pub(super) house_level: bool,
    pub(super) postcode_agreement: u8,
    pub(super) stated: bool,
    named_place: bool,
    near: u8,
    pub(super) text_score: Score,
    pub(super) name_words: u8,
    pub(super) prominence: u64,
    pub(super) place_rank: u8,
    pub(super) nearness: u8,
    pub(super) poi_prominence: u64,
}

impl RankKey {
    pub(super) fn text(text_score: Score) -> Self {
        Self {
            fame: 0,
            house_level: true,
            postcode_agreement: 0,
            stated: true,
            named_place: false,
            near: 0,
            text_score,
            name_words: u8::MAX,
            prominence: 0,
            place_rank: u8::MAX,
            nearness: 0,
            poi_prominence: 0,
        }
    }

    fn cmp_evidence(&self, other: &Self) -> std::cmp::Ordering {
        (
            self.fame,
            self.house_level,
            self.postcode_agreement,
            self.stated,
            self.named_place,
            self.near,
            self.text_score,
        )
            .partial_cmp(&(
                other.fame,
                other.house_level,
                other.postcode_agreement,
                other.stated,
                other.named_place,
                other.near,
                other.text_score,
            ))
            .unwrap_or(std::cmp::Ordering::Equal)
    }
}

impl PartialOrd for RankKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp_evidence(other).then_with(|| {
            (
                other.name_words,
                self.prominence,
                other.place_rank,
                self.nearness,
                self.poi_prominence,
            )
                .cmp(&(
                    self.name_words,
                    other.prominence,
                    self.place_rank,
                    other.nearness,
                    other.poi_prominence,
                ))
        }))
    }
}

pub(super) const FOCUS_BANDS_M: [f64; 11] = [
    1_000.0,
    2_000.0,
    5_000.0,
    10_000.0,
    20_000.0,
    50_000.0,
    100_000.0,
    200_000.0,
    500_000.0,
    1_000_000.0,
    2_000_000.0,
];

pub(super) fn focus_band(distance_m: f64) -> u8 {
    FOCUS_BANDS_M
        .iter()
        .position(|band| distance_m <= *band)
        .unwrap_or(FOCUS_BANDS_M.len()) as u8
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Renown {
    band: u8,
    fame_tier: Reverse<u8>,
    own_name: Reverse<bool>,
    fame: Reverse<Prominence>,
}

impl Queries<'_> {
    pub(super) fn renown(
        &self,
        hit: &TextSearchHit,
        key: &str,
        focus: Option<[f64; 2]>,
    ) -> Result<Renown> {
        let names = self.own_names(hit.record_id)?;
        let own = names.first().is_some_and(|name| name == key)
            && search_key(&hit.record.name).as_deref() == Some(key);
        let fame = self
            .pack
            .hydrated(hit.record_id)?
            .prominence
            .unwrap_or_default();
        Ok(Renown {
            band: focus_band_of(focus, hit.record.point),
            fame_tier: Reverse(fame.importance / FAME_TIER),
            own_name: Reverse(own),
            fame: Reverse(fame),
        })
    }
}

pub(super) fn focus_band_of(focus: Option<[f64; 2]>, point: Option<Point>) -> u8 {
    match (focus, point) {
        (None, _) => 0,
        (Some(_), None) => FOCUS_BANDS_M.len() as u8,
        (Some([lon, lat]), Some(point)) => focus_band(haversine_m(lon, lat, point.lon, point.lat)),
    }
}

impl TextSearchHit {
    pub(super) fn ties_on_place(&self, other: &Self) -> bool {
        self.record.layer == other.record.layer
            && self.record.name == other.record.name
            && self.placement == other.placement
            && self.matched == other.matched
            && self.fallback == other.fallback
            && self.features.pass == other.features.pass
            && self.features.dropped_words == other.features.dropped_words
            && self.features.edits == other.features.edits
    }
}

pub(super) fn nearer_first<T, E: PartialEq>(
    answers: &mut Vec<T>,
    focus: Option<[f64; 2]>,
    hit: impl Fn(&T) -> &TextSearchHit,
    evidence: impl Fn(&T) -> E,
) {
    if focus.is_none() {
        return;
    }
    let bands = answers
        .iter()
        .map(|answer| focus_band_of(focus, hit(answer).record.point).min(BIAS_BANDS as u8))
        .collect::<Vec<_>>();
    if bands.windows(2).all(|pair| pair[0] == pair[1]) {
        return;
    }
    let stated = answers.iter().map(&evidence).collect::<Vec<_>>();
    let mut from = (0..answers.len()).collect::<Vec<_>>();
    let mut seated = vec![false; answers.len()];
    for first in 0..answers.len() {
        if seated[first] {
            continue;
        }
        let seats = (first..answers.len())
            .filter(|&at| {
                at == first
                    || !seated[at]
                        && stated[at] == stated[first]
                        && hit(&answers[at]).ties_on_place(hit(&answers[first]))
            })
            .collect::<Vec<_>>();
        let mut nearest = seats.clone();
        nearest.sort_by_key(|&at| bands[at]);
        for (&seat, member) in seats.iter().zip(nearest) {
            seated[seat] = true;
            from[seat] = member;
        }
    }
    let mut taken = answers.drain(..).map(Some).collect::<Vec<_>>();
    answers.extend(from.into_iter().filter_map(|at| taken[at].take()));
}

pub(super) struct SegmentFocus {
    focus: [f64; 2],
    extent: ExtentColumns,
}

impl SegmentFocus {
    fn of(focus: Option<[f64; 2]>, columns: &SegmentColumns) -> Option<Self> {
        focus.map(|focus| Self {
            focus,
            extent: columns.extent.clone(),
        })
    }

    pub(super) fn nearness(&self, doc: DocId) -> u8 {
        let Some([min_lon, min_lat, max_lon, max_lat]) = self.extent.extent(doc) else {
            return 0;
        };
        let [lon, lat] = self.focus;
        let lon = lon.clamp(dequantize(min_lon), dequantize(max_lon));
        let lat = lat.clamp(dequantize(min_lat), dequantize(max_lat));
        FOCUS_BANDS_M.len() as u8 - focus_band(haversine_m(self.focus[0], self.focus[1], lon, lat))
    }
}

pub(super) struct RankKeys<'a> {
    pub(super) ranking: &'a Ranking,
    columns: &'a HashMap<SegmentId, SegmentColumns>,
}

pub(super) struct SegmentRankKeys {
    numbered: bool,
    near_first: bool,
    fame_first: bool,
    typed_words: u8,
    whole_last: Option<SegmentPostings>,
    house_number: Column<u64>,
    interpolation_start: Column<u64>,
    name_words: Column<u64>,
    prominence: Column<u64>,
    place_rank: Column<u64>,
    postcode: Option<SegmentPostcodes>,
    pub(super) focus: Option<SegmentFocus>,
}

struct SegmentPostcodes {
    own: Option<PostcodeColumn>,
    area: Option<PostcodeColumn>,
    nearness: Option<PostcodeNearness>,
}

impl SegmentPostcodes {
    fn rank(&self, doc: DocId) -> u8 {
        let own = self
            .own
            .as_ref()
            .and_then(|own| own.read(own.column.term_ords(doc)));
        let area = self
            .area
            .as_ref()
            .and_then(|area| area.read(area.column.term_ords(doc).take(1)));
        QueryPostcode::rank(own, area, || {
            self.nearness
                .as_ref()
                .and_then(|nearness| nearness.band(doc))
        })
    }
}

struct PostcodeColumn {
    column: StrColumn,
    prefixes: Vec<Vec<Range<u64>>>,
    held: Vec<Range<u64>>,
}

impl PostcodeColumn {
    fn new(column: &StrColumn, postcode: &QueryPostcode) -> io::Result<Self> {
        let prefixes = postcode.ord_ranges(column)?;
        let mut held = prefixes
            .iter()
            .filter_map(|form| form.last().cloned())
            .collect::<Vec<_>>();
        let dictionary = column.dictionary();
        for form in &postcode.forms {
            for (index, character) in form.char_indices() {
                let end = index + character.len_utf8();
                if end < form.len()
                    && let Some(ord) = dictionary.term_ord(&form.as_bytes()[..end])?
                {
                    held.push(ord..ord + 1);
                }
            }
        }
        Ok(Self {
            column: column.clone(),
            prefixes,
            held,
        })
    }

    fn read(&self, ords: impl Iterator<Item = u64>) -> Option<(bool, u8)> {
        ords.map(|ord| {
            (
                self.held.iter().any(|held| held.contains(&ord)),
                QueryPostcode::agreement_of_ord(&self.prefixes, ord),
            )
        })
        .reduce(|(left_held, left), (right_held, right)| (left_held || right_held, left.max(right)))
    }
}

struct PostcodeNearness {
    extent: ExtentColumns,
    postcode: QueryPostcode,
}

impl PostcodeNearness {
    fn band(&self, doc: DocId) -> Option<u8> {
        let [lon, lat] = super::extent_middle(self.extent.extent(doc)?).map(dequantize);
        let distance = self.postcode.distance_m(lon, lat)?;
        POSTCODE_NEARNESS_BANDS_M
            .iter()
            .position(|band| distance <= *band)
            .map(|band| band as u8)
    }
}

fn tweaker_columns<'a>(
    columns: &'a HashMap<SegmentId, SegmentColumns>,
    segment: &SegmentReader,
) -> tantivy::Result<&'a SegmentColumns> {
    columns.get(&segment.segment_id()).ok_or_else(|| {
        tantivy::TantivyError::InternalError("text index segment has no fast fields".into())
    })
}

pub(super) struct FameKeys<'a> {
    pub(super) columns: &'a HashMap<SegmentId, SegmentColumns>,
    pub(super) focus: Option<[f64; 2]>,
}

pub(super) struct SegmentFameKeys {
    prominence: Column<u64>,
    focus: Option<SegmentFocus>,
}

impl ScoreTweaker<(u8, u64, Score)> for FameKeys<'_> {
    type Child = SegmentFameKeys;

    fn segment_tweaker(&self, segment: &SegmentReader) -> tantivy::Result<SegmentFameKeys> {
        let columns = tweaker_columns(self.columns, segment)?;
        Ok(SegmentFameKeys {
            prominence: columns.prominence.clone(),
            focus: SegmentFocus::of(self.focus, columns),
        })
    }
}

impl ScoreSegmentTweaker<(u8, u64, Score)> for SegmentFameKeys {
    fn score(&mut self, doc: DocId, text_score: Score) -> (u8, u64, Score) {
        (
            self.focus.as_ref().map_or(0, |focus| focus.nearness(doc)),
            self.prominence.first(doc).unwrap_or_default(),
            text_score,
        )
    }
}

impl RankKeys<'_> {
    pub(super) fn segment(&self, segment: &SegmentReader) -> tantivy::Result<SegmentRankKeys> {
        let columns = tweaker_columns(self.columns, segment)?;
        let named = &self.ranking.postcode;
        let column = |column: &Option<StrColumn>| {
            column
                .as_ref()
                .map(|column| PostcodeColumn::new(column, named))
                .transpose()
        };
        let postcode = if named.forms.is_empty() {
            None
        } else {
            Some(SegmentPostcodes {
                own: column(&columns.rank_postcode)?,
                area: column(&columns.area_postcode)?,
                nearness: (!named.known_areas().is_empty()).then(|| PostcodeNearness {
                    extent: columns.extent.clone(),
                    postcode: named.clone(),
                }),
            })
        };
        Ok(SegmentRankKeys {
            numbered: self.ranking.numbered,
            near_first: self.ranking.near_first,
            fame_first: self.ranking.fame_first,
            typed_words: self.ranking.typed_words,
            whole_last: match &self.ranking.whole_last {
                Some(term) if self.ranking.near_first => segment
                    .inverted_index(term.field())?
                    .read_postings(term, IndexRecordOption::Basic)?,
                _ => None,
            },
            house_number: columns.house_number.clone(),
            interpolation_start: columns.interpolation_start.clone(),
            name_words: columns.name_words.clone(),
            prominence: columns.prominence.clone(),
            place_rank: columns.place_rank.clone(),
            postcode,
            focus: SegmentFocus::of(self.ranking.focus, columns),
        })
    }
}

impl SegmentRankKeys {
    pub(super) fn score(&mut self, doc: DocId, text_score: Score) -> RankKey {
        let mut key = RankKey::text(text_score);
        let small =
            |value: Option<u64>| value.map_or(u8::MAX, |value| value.min(u64::from(u8::MAX)) as u8);
        key.name_words = small(self.name_words.first(doc));
        let prominence = self.prominence.first(doc).unwrap_or_default();
        if let Some(rank) = self.place_rank.first(doc) {
            key.prominence = prominence;
            key.place_rank = small(Some(rank));
        } else {
            key.poi_prominence = prominence;
        }
        if self.fame_first {
            key.fame = prominence >> 8;
        }
        if self.numbered && self.house_number.first(doc).is_none() {
            key.house_level = self.interpolation_start.first(doc).is_some();
            key.stated = false;
        }
        if let Some(postcode) = &self.postcode {
            key.postcode_agreement = postcode.rank(doc);
        }
        if let Some(focus) = &self.focus {
            key.nearness = focus.nearness(doc);
            if self.near_first && usize::from(key.nearness) > FOCUS_BANDS_M.len() - BIAS_BANDS {
                key.near = key.nearness;
            }
        }
        if self.near_first {
            let mut whole = || {
                self.whole_last
                    .as_mut()
                    .is_some_and(|postings| postings.doc() <= doc && postings.seek(doc) == doc)
            };
            key.named_place = key.place_rank != u8::MAX
                && key.name_words <= self.typed_words
                && (key.near > 0 || (known_abroad(key.prominence) && whole()));
        }
        key
    }
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct TieBreak {
    extra_street_words: usize,
    unit: u8,
    extra_name_words: usize,
    missing_query_words: usize,
    inexact_query_words: usize,
    fame: std::cmp::Reverse<Prominence>,
    place_rank: u8,
    focus_band: u8,
    disputed: bool,
    poi: Option<std::cmp::Reverse<Prominence>>,
    precision: u8,
    source: (u8, i64),
    id: String,
}

impl TieBreak {
    pub(super) fn new(
        record: &Summary,
        prior: Prior,
        query_words: &HashSet<&str>,
        ranking: &Ranking,
    ) -> Self {
        let label = search_key(&record.label).unwrap_or_default();
        let label_words = label.split_whitespace().collect::<HashSet<_>>();
        let extra_name_words = search_key(&record.name)
            .unwrap_or_default()
            .split_whitespace()
            .filter(|word| !query_words.contains(word))
            .count();
        let missing_query_words = query_words
            .iter()
            .filter(|word| !label_words.contains(*word))
            .count();
        let exact_label = exact_key(&record.label).unwrap_or_default();
        let exact_label_words = exact_label.split_whitespace().collect::<HashSet<_>>();
        let inexact_query_words = ranking
            .query_words
            .exact
            .iter()
            .filter(|word| !exact_label_words.contains(word.as_str()))
            .count();
        let precision = match record.point.map(|point| point.precision) {
            Some(PointPrecision::Point) => 0,
            Some(PointPrecision::Centroid) => 1,
            Some(PointPrecision::Estimated) => 2,
            Some(PointPrecision::RepresentativePoint) => 3,
            None => 4,
        };
        let source = match record.source.object_type {
            Some(ObjectType::Node) => 0,
            Some(ObjectType::Way) => 1,
            Some(ObjectType::Relation) => 2,
            Some(ObjectType::Row) => 3,
            None => 4,
        };
        let focus_band = focus_band_of(ranking.focus, record.point);
        let street = if ranking.numbered {
            street_or_place(record)
        } else {
            None
        };
        let extra_street_words = street
            .and_then(search_key)
            .unwrap_or_default()
            .split_whitespace()
            .filter(|word| {
                !query_words.contains(word)
                    && !query_words.iter().any(|query_word| {
                        typo_distance(query_word, word).is_some()
                            || lattice::other_forms(query_word)
                                .iter()
                                .any(|form| form == word)
                    })
                    && !ranking
                        .sought
                        .iter()
                        .any(|sought| sought.corrected.as_deref() == Some(*word))
            })
            .count();
        Self {
            extra_street_words,
            unit: unit_rank(record, ranking),
            extra_name_words,
            missing_query_words,
            inexact_query_words,
            fame: std::cmp::Reverse(
                prior
                    .prominence
                    .filter(|_| record.layer != Layer::Poi.as_str())
                    .unwrap_or_default(),
            ),
            place_rank: prior.place_rank.unwrap_or(u8::MAX),
            focus_band,
            disputed: prior.disputed,
            poi: prior
                .prominence
                .filter(|_| record.layer == Layer::Poi.as_str())
                .map(std::cmp::Reverse),
            precision,
            source: (source, record.source.object_id.unwrap_or_default()),
            id: record.id.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Prior {
    place_rank: Option<u8>,
    prominence: Option<Prominence>,
    disputed: bool,
}

fn retain_sure_abbreviations(
    hits: &mut Vec<(RankKey, TieBreak, TextSearchHit)>,
    abbreviations: &[Option<String>],
    ranking: &Ranking,
) {
    if !abbreviations.iter().any(Option::is_some) {
        return;
    }
    let street = |hit: &TextSearchHit| {
        let key = |value: &Option<String>| value.as_deref().and_then(search_key);
        (
            key(&hit.record.address.street),
            key(&hit.record.address.locality),
        )
    };
    let mut full = HashSet::new();
    let mut named = HashMap::<_, Vec<Vec<&str>>>::new();
    for ((_, _, hit), abbreviated) in hits.iter().zip(abbreviations) {
        match abbreviated {
            Some(term) => {
                let runs = number_runs(term);
                let numbers = named.entry(street(hit)).or_default();
                if !numbers.contains(&runs) {
                    numbers.push(runs);
                }
            }
            None if hit
                .record
                .address
                .housenumber
                .as_deref()
                .and_then(search_key)
                .is_some_and(|stated| ranking.number_texts.contains(&stated)) =>
            {
                full.insert(street(hit));
            }
            None => {}
        }
    }
    let mut abbreviated = abbreviations.iter();
    hits.retain(|(_, _, hit)| {
        abbreviated.next().is_none_or(Option::is_none) || {
            let street = street(hit);
            !full.contains(&street) && named.get(&street).is_some_and(|numbers| numbers.len() == 1)
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::{AddressGeocodeOptions, Budget, TextSearcher, test_corpus::*};
    use crate::test_support::TempDir;
    use std::sync::{Arc, LazyLock};
    use tantivy::collector::TopDocs;

    fn ranked_before(
        searcher: &TextSearcher,
        query: &dyn Query,
        ranking: &Ranking,
        window: usize,
    ) -> Vec<(RankKey, DocAddress)> {
        let held = searcher.reader.searcher();
        let documents = searcher.documents();
        let rank = documents.rank_window(&held, ranking);
        let tie = |scored: &[(Score, DocAddress)], window: usize| {
            scored.len() >= window && window > 1 && scored[window - 1].0 == scored[window - 2].0
        };
        let every = |limit| {
            searcher
                .queries()
                .house_search(&held, query, &TopDocs::with_limit(limit))
                .expect("search")
        };
        let mut scored = if ranking.near_first || ranking.fame_first {
            Vec::new()
        } else {
            every(TIE_WINDOW)
        };
        if !tie(&scored, window) {
            scored.truncate(window);
        }
        if !(ranking.near_first || ranking.fame_first || tie(&scored, TIE_WINDOW)) {
            let mut top_docs = rank.keyed_documents(scored).expect("keys");
            top_docs.truncate(window);
            return top_docs;
        }
        let mut top_docs = rank.keyed_documents(every(1_000_000)).expect("keys");
        top_docs.truncate(window);
        top_docs
    }

    fn ranked_now(
        searcher: &TextSearcher,
        query: &dyn Query,
        ranking: &Ranking,
        window: usize,
        held_scores: usize,
    ) -> Result<Vec<(RankKey, DocAddress)>> {
        let held = searcher.reader.searcher();
        let queries = searcher.queries();
        let statistics = queries.house_statistics(&held);
        let weight = query.weight(EnableScoring::enabled_from_statistics_provider(
            &statistics,
            &held,
        ))?;
        let documents = searcher.documents();
        let rank = documents.rank_window(&held, ranking);
        let keys = rank.keys();
        if !(ranking.near_first || ranking.fame_first) {
            return rank.plain_documents(
                weight.as_ref(),
                &keys,
                window,
                held_scores,
                &Request::new(Budget::UNLIMITED),
            );
        }
        let mut ranked = top::Ranked::new(&keys, &held, window);
        top::walk(
            &held,
            weight.as_ref(),
            None,
            &Request::new(Budget::UNLIMITED),
            |address, score| ranked.offer(address, score),
        )?;
        Ok(ranked.into_sorted())
    }

    #[test]
    fn one_ranked_walk_keeps_what_the_collector_passes_kept() {
        let searcher = TextSearcher::open(&*PLACES).expect("searcher");
        let term = |word: &str| -> Box<dyn Query> {
            Box::new(tantivy::query::TermQuery::new(
                tantivy::Term::from_field_text(searcher.fields.content_text, word),
                IndexRecordOption::WithFreqs,
            ))
        };
        let held = searcher.reader.searcher();
        let paris = term("paris");
        let matches = searcher
            .queries()
            .house_search(&held, paris.as_ref(), &tantivy::collector::Count)
            .expect("count");
        assert!(matches > TIE_WINDOW, "{matches} matches");
        let queries: [(&str, Box<dyn Query>); 3] = [
            ("tied", paris),
            ("every", Box::new(tantivy::query::AllQuery)),
            ("untied", term("rome")),
        ];
        let rankings = [
            Ranking::default(),
            Ranking {
                focus: Some([-75.0, 40.0]),
                ..Ranking::default()
            },
            Ranking {
                focus: Some([2.0, 48.0]),
                near_first: true,
                ..Ranking::default()
            },
            Ranking {
                focus: Some([2.0, 48.0]),
                fame_first: true,
                ..Ranking::default()
            },
        ];
        for (name, query) in &queries {
            for (at, ranking) in rankings.iter().enumerate() {
                for window in [1, 3, 30, MAX_RANK_WINDOW] {
                    let expected = ranked_before(&searcher, query.as_ref(), ranking, window);
                    for held_scores in [7, HELD_SCORES] {
                        let found =
                            ranked_now(&searcher, query.as_ref(), ranking, window, held_scores)
                                .expect("ranked");
                        assert_eq!(
                            found, expected,
                            "{name} ranking {at} window {window} held {held_scores}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_ranked_walk_stops_at_the_deadline() {
        let searcher = TextSearcher::open(&*PLACES).expect("searcher");
        let expired = crate::stop::Stop::new(
            std::time::Duration::ZERO,
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let found = crate::stop::within(expired, || {
            ranked_now(
                &searcher,
                &tantivy::query::AllQuery,
                &Ranking::default(),
                3,
                HELD_SCORES,
            )
        });
        assert!(matches!(found, Err(Error::TimedOut { .. })), "{found:?}");
    }

    static NEAR_RUNS: LazyLock<TempDir> = LazyLock::new(|| {
        corpus("search-near-runs", |writer| {
            let mut write = |id: i64, number: usize, street: &str, at: [f64; 2]| {
                let record = address_record(
                    &format!("osm:node:{id}"),
                    &number.to_string(),
                    street,
                    None,
                    None,
                );
                write_located(writer, record, at, None);
            };
            write(1, 1, "Oak Street", [-79.0, 43.0]);
            write(2, 1, "Maple Street", [-79.0, 43.0]);
            write(3, 2, "Maple Avenue", [-79.001, 43.0]);
            for number in 1..=1_100 {
                write(10 + number as i64, number, "Elm Road", [-79.0, 43.0]);
            }
            for number in 1..=1_100 {
                write(2_000 + number as i64, number, "Elm Road", [-120.0, 35.0]);
            }
            write(9_999, 3, "Oak Avenue", [-120.0, 35.0]);
        })
    });

    #[test]
    fn the_continent_pass_runs_only_when_a_match_lay_outside_the_near_runs() {
        let searcher = TextSearcher::open(&*NEAR_RUNS).expect("searcher");
        let query = |word: &str| {
            tantivy::query::TermQuery::new(
                tantivy::Term::from_field_text(searcher.fields.content_text, word),
                IndexRecordOption::WithFreqs,
            )
        };
        let near = |focus| Ranking {
            focus: Some(focus),
            near_first: true,
            regional: true,
            ..Ranking::default()
        };
        let ranked = |word: &str, focus, wanted: Option<&str>| {
            let mut offered = Vec::new();
            let hits = searcher
                .documents()
                .ranked_hits(
                    &query(word),
                    &near(focus),
                    5,
                    &Request::new(Budget::UNLIMITED),
                    &mut |hit| {
                        offered.push(hit.record.id.clone());
                        Ok(wanted.is_none_or(|wanted| hit.record.id == wanted))
                    },
                )
                .expect("ranked");
            let ids = hits
                .into_iter()
                .map(|hit| hit.record.id)
                .collect::<Vec<_>>();
            (offered, ids)
        };

        let (offered, ids) = ranked("maple", [-79.0, 43.0], Some("none"));
        assert_eq!((offered.len(), ids.len()), (2, 0), "{offered:?}");
        let (offered, ids) = ranked("oak", [-79.0, 43.0], Some("osm:node:9999"));
        assert_eq!(offered.first().map(String::as_str), Some("osm:node:1"));
        assert!(offered.len() > 1, "{offered:?}");
        assert_eq!(ids, ["osm:node:9999"]);
        let (offered, ids) = ranked("maple", [10.0, 50.0], None);
        assert_eq!((offered.len(), ids.len()), (2, 2), "{offered:?}");
    }

    #[test]
    fn equal_scores_prefer_the_closest_label_then_points_then_lower_ids() {
        let searcher = TextSearcher::open(&*RANKING).expect("searcher");
        let hits = searcher
            .search(&crate::search::TextSearchOptions::new(
                "342 Albert Street",
                3,
            ))
            .expect("search");
        assert_eq!(hit_ids(&hits), ["osm:node:5", "osm:node:1"]);
        assert_labels_once(&hits);
    }

    #[test]
    fn equal_hits_prefer_an_address_no_source_disputes() {
        let searcher = TextSearcher::open(&*RANKING).expect("searcher");
        let hits = searcher
            .search(&crate::search::TextSearchOptions::new(
                "77 Dunmore Avenue",
                5,
            ))
            .expect("search");
        assert_eq!(hit_ids(&hits), ["osm:node:17"]);
        assert_labels_once(&hits);
    }

    #[test]
    fn focus_gives_no_proximity_credit_to_a_missing_point() {
        assert_eq!(focus_band_of(None, None), 0);
        assert_eq!(
            focus_band_of(Some([0.0, 0.0]), None),
            FOCUS_BANDS_M.len() as u8
        );
    }

    #[test]
    fn a_focus_breaks_ties_toward_the_caller_and_nothing_else() {
        let searcher = TextSearcher::open(&*RANKING).expect("searcher");

        assert_eq!(
            search_near(&searcher, "Tamarack Road", 1, Some([-60.001, 45.0]), None),
            ["osm:way:140"],
            "the nearest of the tied makes the window and ranks first"
        );
        assert_eq!(
            search_near(&searcher, "Tamarack Road", 2, Some([-98.999, 45.0]), None),
            ["osm:way:101", "osm:way:102"]
        );
        assert_eq!(
            search_near(&searcher, "342 Regent Street", 2, Some([-60.0, 45.0]), None)[0],
            "osm:node:22",
            "a focus never outranks a better match"
        );
    }

    #[test]
    fn of_equal_scores_the_window_keeps_the_closest_name_then_the_larger_place() {
        let searcher = TextSearcher::open(&*RANKING).expect("searcher");

        assert_eq!(
            top_ids(&searcher, "Richmond")[..2],
            ["osm:node:102", "osm:node:101"],
            "the town, then the hamlet, before any road"
        );
        assert_eq!(top_ids(&searcher, "Kent Street")[0], "osm:way:202");
    }

    #[test]
    fn a_place_behind_more_same_named_streets_than_the_tie_window_answers() {
        let searcher = TextSearcher::open(&*PLACES).expect("searcher");
        assert_eq!(
            top_ids(&searcher, "Paris")[..2],
            ["osm:node:19999", "osm:node:10001"]
        );
    }

    #[test]
    fn equal_pois_prefer_the_better_known() {
        let searcher = TextSearcher::open(&*PLACES).expect("searcher").places();
        assert_eq!(
            top_ids(&searcher, "Blue Door"),
            ["osm:node:603", "osm:node:602", "osm:node:601"]
        );

        let first = TieBreak::new(
            &street_summary(),
            Prior {
                place_rank: None,
                prominence: None,
                disputed: false,
            },
            &HashSet::new(),
            &Ranking::default(),
        );
        let known = TieBreak::new(
            &Summary {
                layer: Layer::Poi.as_str().to_string(),
                ..street_summary()
            },
            Prior {
                place_rank: None,
                prominence: Some(Prominence {
                    linked: true,
                    languages: 40,
                    importance: 0,
                }),
                disputed: false,
            },
            &HashSet::new(),
            &Ranking::default(),
        );
        assert!(first < known);
    }

    #[test]
    fn an_address_group_is_read_once_whether_the_requested_number_matches_or_not() {
        let dir = corpus("grouped-number-reads", |writer| {
            for (n, number) in ["12 A", "12 B", "16", "12", "14;18"].iter().enumerate() {
                let record = address_record(
                    &format!("osm:node:{}", n + 1),
                    number,
                    "Birch Road",
                    None,
                    None,
                );
                writer.add(&record.into(), None).expect("address");
            }
        });
        let searcher = TextSearcher::open(&dir).expect("searcher");
        let reader = searcher.reader.searcher();
        let documents = searcher.documents();
        let find = |count, number: &str, abbreviation: Option<&str>| {
            let ranking = Ranking {
                number_texts: vec![number.to_owned()],
                abbreviated_numbers: abbreviation.into_iter().map(str::to_owned).collect(),
                ..Ranking::default()
            };
            let before = crate::pack::record_store::reads();
            let rows = documents
                .rank_window(&reader, &ranking)
                .hit_records(0, count)
                .expect("grouped addresses");
            (rows, crate::pack::record_store::reads() - before)
        };
        let (units, reads) = find(2, "12", None);
        assert_eq!(units, [(0, None, true), (1, None, true)]);
        assert_eq!(
            find(3, "12", Some("16")).0,
            [(2, Some("16".to_string()), false)]
        );
        assert_eq!(find(4, "12", None).0, [(3, None, false)]);
        let (direct, direct_reads) = find(5, "18", None);
        assert_eq!(direct, [(4, None, false)]);
        assert!(reads <= direct_reads);
        for size in 1..=5 {
            let (none, misses) = find(size, "17", None);
            assert!(none.is_empty());
            assert!(misses <= direct_reads);
        }
    }

    #[test]
    fn ranking_by_postcode_distance_leaves_record_reads_for_the_winning_window() {
        let searcher = TextSearcher::open(&*POSTCODES).expect("searcher");
        let ranking = Ranking {
            postcode: crate::search::QueryPostcode {
                forms: vec!["3902".to_owned()],
                exact: "3902".to_owned(),
                areas: Some(Arc::new(
                    vec![crate::search::PostcodeArea::new(
                        vec![[145.0, -38.0]],
                        Vec::new(),
                    )]
                    .into(),
                )),
                explicit: true,
            },
            ..Ranking::default()
        };
        let before = crate::pack::record_store::reads();
        let hits = ranked_now(&searcher, &tantivy::query::AllQuery, &ranking, 2, 1).expect("rank");
        assert_eq!(hits.len(), 2);
        assert_eq!(crate::pack::record_store::reads(), before);
    }

    #[test]
    fn geocode_ranks_hits_by_distance_from_the_named_postcode() {
        let searcher = TextSearcher::open(&*POSTCODES).expect("searcher");

        let hit = searcher
            .geocode_address(&AddressGeocodeOptions {
                postcode: Some("3902".to_string()),
                ..address_options("10 Church Street", 1)
            })
            .expect("geocode")
            .map(|hit| hit.hit.record.id);
        assert_eq!(hit.as_deref(), Some("osm:node:299"));
    }

    #[test]
    fn a_postcode_ranks_records_by_how_much_of_it_they_share() {
        let searcher = TextSearcher::open(&*POSTCODES).expect("searcher");

        let hits = searcher
            .search(&crate::search::TextSearchOptions::new(
                "5 Main Street, A1A 9Z9",
                5,
            ))
            .expect("search");
        assert_eq!(hit_ids(&hits), ["osm:node:702", "osm:node:701"]);
        assert_labels_once(&hits);
        assert_eq!(
            top_ids(&searcher, "5 Main Street, Toronto ON B2B 2B2")[0],
            "osm:node:701",
            "the postcode starts at its first word with a digit"
        );
        let hits = searcher
            .search(&crate::search::TextSearchOptions::new(
                "5 Main Street, Z9Z 9Z9",
                5,
            ))
            .expect("search");
        assert_eq!(hit_ids(&hits), ["osm:node:702", "osm:node:701"]);
        assert_labels_once(&hits);
    }

    #[test]
    fn ranking_asks_level_then_postcode_then_source_then_text() {
        let searcher = TextSearcher::open(&*POSTCODES).expect("searcher");

        assert_eq!(
            top_ids(&searcher, "23 Victoria St, S5C 2A1"),
            vec!["osm:node:901", "osm:way:920:interp:1-99"],
            "the stated number before an estimate whose postcode only shares a prefix"
        );
        assert_eq!(
            top_ids(&searcher, "23 Victoria St, S8V 2A1"),
            vec!["osm:node:901", "osm:way:920:interp:1-99"]
        );
        assert_eq!(
            top_ids(&searcher, "23 Victoria St"),
            vec!["osm:node:901", "osm:way:920:interp:1-99"],
            "without a postcode the stated number first"
        );
        assert_eq!(
            top_ids(&searcher, "7 Elm St, Atlantis, S5C 1A1"),
            vec!["osm:node:904", "osm:way:930"]
        );
    }

    #[test]
    fn the_street_the_query_names_beats_one_with_more_words() {
        let searcher = TextSearcher::open(&*NUMBERS).expect("searcher");

        assert_eq!(top_ids(&searcher, "45 Lomond Crescent")[0], "osm:node:501");
        assert_eq!(top_ids(&searcher, "47 Mill Road")[0], "osm:node:503");
    }

    #[test]
    fn an_abbreviated_number_is_sure_only_across_its_whole_street() {
        let searcher = TextSearcher::open(&*NUMBERS).expect("searcher");
        let houses = |reading: &str| {
            let mut ids = answer_plan(&searcher, &reading_plan(&searcher, reading))
                .into_iter()
                .filter(|hit| hit.signals.house_level)
                .map(|hit| hit.record.id)
                .collect::<Vec<_>>();
            ids.sort_unstable();
            ids
        };

        assert_eq!(
            houses(
                "85/house_number сооружение/house_number 1/house_number улица/street пушкина/street казань/locality"
            ),
            Vec::<String>::new()
        );
        assert_eq!(
            houses(
                "87/house_number корпус/house_number 1/house_number улица/street пушкина/street казань/locality"
            ),
            ["osm:node:1204"]
        );
        assert_eq!(
            houses(
                "88/house_number корпус/house_number 1/house_number улица/street пушкина/street казань/locality"
            ),
            ["osm:node:1205", "osm:node:1206"]
        );
    }

    #[test]
    fn a_flat_the_query_does_not_name_ranks_after_its_building() {
        let searcher = TextSearcher::open(&*NUMBERS).expect("searcher");

        assert_eq!(
            top_ids(&searcher, "Unit 3 5 Albion Street")[0],
            "osm:node:1402"
        );
        assert_eq!(
            top_ids(&searcher, "Unit 2 5 Albion Street")[0],
            "osm:node:1401"
        );
    }
}
