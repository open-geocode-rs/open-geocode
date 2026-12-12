use super::*;

impl TextSearcher {
    pub(super) fn search_japanese_address(
        &self,
        options: &TextSearchOptions,
        hits: Vec<TextSearchHit>,
        settled: bool,
        request: &Request,
    ) -> Result<Vec<TextSearchHit>> {
        let layer = options.layer.as_deref();
        let filters = Filters::new(layer, &options.countries, options.bbox);
        let allowed = |hit: &TextSearchHit| {
            filters.admit(hit)
                && (layer.is_none() || hit.record.layer == Layer::Address.as_str())
                && (options.countries.is_empty()
                    || hit.features.country == CountryCode::parse("JP"))
        };
        let placed = |hit: &TextSearchHit| {
            hit.record.layer == Layer::Address.as_str()
                && ![hit.matched.locality, hit.matched.region].contains(&Some(PartMatch::Unmatched))
        };
        let numbered = hits.first().is_some_and(|hit| {
            placed(hit)
                && hit.matched.housenumber == Some(PartMatch::Matched)
                && hit.matched.unit != Some(PartMatch::Unmatched)
        });
        let mut street = None;
        let mut listed_stand_in = None;
        let mut confirmed = None;
        let mut held = false;
        let mut readings = if settled {
            Vec::new()
        } else {
            self.listing().readings_as_stored(&options.query)
        };
        let mut listings = HashSet::<(Vec<String>, String)>::new();
        let mut searched_unlisted = false;
        for reading in readings.iter_mut().take(MAX_RETRIES) {
            if reading.partial && (numbered || held) {
                break;
            }
            let listing = (reading.streets.clone(), reading.number().to_owned());
            if listings.contains(&listing) {
                continue;
            }
            if let Some(listed) = self.listing().list_street(reading, false, &filters)? {
                listings.insert(listing);
                held |= reading.holds_written(&listed.exact);
                confirmed = reading.unique_confirmed(listed.exact);
                if confirmed.is_some() {
                    break;
                }
                if listed_stand_in.is_none() {
                    listed_stand_in = listed.stand_in;
                }
                continue;
            }
            if !reading.streets.is_empty() {
                if searched_unlisted {
                    continue;
                }
                searched_unlisted = true;
            }
            let retry = self.retry_number(options, reading, request)?;
            held |= reading.holds_written(&retry);
            if street.is_none() {
                street = reading.on_street(&retry);
            }
            confirmed = reading.unique_confirmed(retry);
            if confirmed.is_some() {
                break;
            }
        }
        let on_street = hits
            .first()
            .is_some_and(|hit| placed(hit) && hit.matched.street == Some(PartMatch::Matched));
        let stand_in = !on_street && !numbered && !held;
        if listed_stand_in.is_some() {
            street = listed_stand_in;
        }
        let variants = number_reading::address_variants(&options.query);
        let written =
            |hit: &TextSearchHit| number_reading::written_match(&options.query, &variants, hit);
        let first = hits.first().cloned();
        let gated = street.filter(|_| stand_in);
        let mut candidates = [confirmed, gated, first.clone()]
            .into_iter()
            .flatten()
            .chain(hits.iter().skip(1).cloned())
            .collect::<Vec<_>>();
        let whole = candidates
            .iter()
            .map(written)
            .any(|key| key.on_street() && key.number == NumberMatch::Whole);
        if !number_reading::written_as_house(&options.query) {
            candidates.extend(self.listing().parcel_answer(
                &options.query,
                held || whole,
                &filters,
            )?);
        }
        candidates.retain(&allowed);
        let mut best = written_best(&options.query, &variants, candidates);
        let settled_on_street = best
            .as_ref()
            .is_some_and(|(key, _)| key.on_street() && !key.below_area());
        let area_text = match variants.iter().find(|reading| !reading.partial) {
            Some(reading) => Some(reading.area_text().to_owned()),
            None => Some(options.query.trim().to_owned())
                .filter(|query| query.chars().any(lattice::is_unspaced))
                .filter(|_| {
                    first
                        .as_ref()
                        .is_none_or(|hit| coarse(hit) || fragment(hit))
                }),
        };
        if layer.is_none()
            && !settled_on_street
            && let Some(text) = area_text
        {
            let town = self.stated_town(options, &text, request)?;
            let answered = town
                .as_ref()
                .or_else(|| first.as_ref().filter(|hit| coarse(hit)));
            let area = match (answered, variants.is_empty()) {
                (None, _) => None,
                (Some(_), true) => self.area_named_last(options, &text, answered, request)?,
                (Some(_), false) => self.named_area(options, answered, request)?,
            };
            let outside = |hit: &TextSearchHit| {
                town.as_ref().is_some_and(|town| {
                    town.record_id != hit.record_id
                        && (!within(hit, town) || (coarse(hit) && within(town, hit)))
                })
            };
            let leave = best
                .as_ref()
                .is_none_or(|(_, hit)| outside(hit) || fragment(hit));
            let area = area.filter(|area| match &best {
                Some((key, hit)) if key.on_street() => !within(hit, area),
                _ => true,
            });
            if let Some(stated) = area.or_else(|| town.filter(|_| leave)) {
                best = Some((WrittenMatch::AREA, stated));
            }
        }
        let chosen = best.map(|(_, hit)| hit).filter(allowed);
        Ok(lead_with(hits, chosen, options.limit))
    }

    fn named_area(
        &self,
        options: &TextSearchOptions,
        answered: Option<&TextSearchHit>,
        request: &Request,
    ) -> Result<Option<TextSearchHit>> {
        let mut tried = Vec::<String>::new();
        for reading in number_reading::address_variants(&options.query) {
            let text = reading.area_text();
            if reading.partial || tried.iter().any(|seen| seen == text) || tried.len() >= MAX_AREAS
            {
                continue;
            }
            tried.push(text.to_owned());
            let area = options.retry_as(text.to_owned(), Layer::Neighbourhood);
            let found = self
                .search_at(&area, Depth::Retry, request)?
                .into_iter()
                .find(|hit| {
                    !hit.fallback
                        && hit.record.layer == Layer::Neighbourhood.as_str()
                        && reading.names_last(hit)
                        && answered.is_none_or(|answered| within(hit, answered))
                });
            if let Some(mut hit) = found {
                hit.confidence = None;
                hit.matched.housenumber = Some(PartMatch::Unmatched);
                return Ok(Some(hit));
            }
        }
        Ok(None)
    }

    fn stated_town(
        &self,
        options: &TextSearchOptions,
        text: &str,
        request: &Request,
    ) -> Result<Option<TextSearchHit>> {
        for prefix in number_reading::place_texts(text)
            .into_iter()
            .take(MAX_TOWN_TEXTS)
        {
            let towns = options.retry_as(prefix.to_owned(), Layer::Locality);
            let found = self
                .search_at(&towns, Depth::Retry, request)?
                .into_iter()
                .find(|hit| {
                    !hit.fallback
                        && hit.record.layer == Layer::Locality.as_str()
                        && number_reading::ends_in_town(prefix, &hit.record.name)
                });
            if let Some(mut hit) = found {
                hit.matched.locality.get_or_insert(PartMatch::Matched);
                return Ok(Some(hit));
            }
        }
        Ok(None)
    }

    fn area_named_last(
        &self,
        options: &TextSearchOptions,
        text: &str,
        answered: Option<&TextSearchHit>,
        request: &Request,
    ) -> Result<Option<TextSearchHit>> {
        let area = options.retry_as(text.to_owned(), Layer::Neighbourhood);
        Ok(self
            .search_at(&area, Depth::Retry, request)?
            .into_iter()
            .find(|hit| {
                !hit.fallback
                    && hit.record.layer == Layer::Neighbourhood.as_str()
                    && !fragment(hit)
                    && number_reading::written_street(text, &hit.record.name)
                    && answered.is_none_or(|answered| within(hit, answered))
            }))
    }

    pub(super) fn retry_number(
        &self,
        options: &TextSearchOptions,
        reading: &mut number_reading::AddressVariant,
        request: &Request,
    ) -> Result<Vec<TextSearchHit>> {
        let alternative = options.retry_as(reading.query.clone(), Layer::Address);
        self.search_at_with(&alternative, Depth::Retry, request, |offered| {
            self.witness_number_reading(reading, offered)?;
            Ok(true)
        })
    }
}

pub(super) fn japanese_address(options: &TextSearchOptions, hits: &[TextSearchHit]) -> bool {
    if !options
        .query
        .chars()
        .any(|c| matches!(c, '\u{3041}'..='\u{30ff}' | '\u{3400}'..='\u{9fff}'))
    {
        return false;
    }
    let japan = |country: &str| {
        country.eq_ignore_ascii_case("JP")
            || country.eq_ignore_ascii_case("JPN")
            || country.eq_ignore_ascii_case("Japan")
    };
    if !options.countries.is_empty() {
        return options.countries.iter().any(|country| japan(country));
    }
    let code = CountryCode::parse("JP");
    hits.iter().any(|hit| hit.features.country == code)
        || options
            .query
            .chars()
            .any(|c| matches!(c, '\u{3041}'..='\u{30ff}'))
        || ["丁目", "番地", "大字", "地番", "東京都", "県", "ヶ"]
            .iter()
            .any(|marker| options.query.contains(marker))
}

fn written_best(
    query: &str,
    variants: &[number_reading::AddressVariant],
    candidates: Vec<TextSearchHit>,
) -> Option<(WrittenMatch, TextSearchHit)> {
    let mut best = None::<(WrittenMatch, TextSearchHit)>;
    for hit in candidates {
        let key = number_reading::written_match(query, variants, &hit);
        if best.as_ref().is_none_or(|(held, _)| key > *held) {
            best = Some((key, hit));
        }
    }
    best
}

pub(super) fn lead_with(
    mut hits: Vec<TextSearchHit>,
    chosen: Option<TextSearchHit>,
    limit: usize,
) -> Vec<TextSearchHit> {
    let Some(hit) = chosen else {
        return hits;
    };
    hits.retain(|existing| existing.record_id != hit.record_id);
    hits.insert(0, hit);
    hits.truncate(effective_limit(limit));
    answer::never_rising(&mut hits);
    hits
}
