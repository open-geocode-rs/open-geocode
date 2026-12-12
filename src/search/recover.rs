use super::*;

impl TextSearcher {
    pub(super) fn address_with_numeric_street(
        &self,
        options: &TextSearchOptions,
        hits: &[TextSearchHit],
        request: &Request,
    ) -> Result<Option<TextSearchHit>> {
        if hits.first().is_some_and(|hit| {
            hit.matched.housenumber == Some(PartMatch::Matched)
                && hit.matched.street == Some(PartMatch::Matched)
                && !places_contradicted(hit.matched)
        }) {
            return Ok(None);
        }
        let Some(key) = search_key(&options.query) else {
            return Ok(None);
        };
        let expanded = expand_address_abbreviations(&key);
        let mut words = expanded.split_whitespace().collect::<Vec<_>>();
        let Some((index, number)) =
            words
                .windows(2)
                .enumerate()
                .skip(1)
                .find_map(|(index, pair)| {
                    if !is_street_type(pair[1]) {
                        return None;
                    }
                    street_ordinal_number(pair[0]).map(|number| (index, number))
                })
        else {
            return Ok(None);
        };
        words[index] = number;
        let focus = if let Some(focus) = options.focus {
            Some(focus)
        } else if hits
            .iter()
            .any(|hit| hit.matched.postcode == Some(PartMatch::Unmatched))
        {
            self.fallback(
                &options.query,
                &[],
                &Filters::new(None, &options.countries, options.bbox),
                None,
                1,
                request,
            )?
            .into_iter()
            .find_map(|hit| {
                (hit.record.layer == Layer::Postcode.as_str()
                    && hit.matched.postcode == Some(PartMatch::Matched))
                .then_some(hit.record.point)
                .flatten()
                .map(|point| [point.lon, point.lat])
            })
        } else {
            None
        };
        let street_type = words[index + 1];
        let abbreviated = STREET_TYPE_ABBREVIATIONS
            .iter()
            .find_map(|(short, full)| (*full == street_type).then_some(*short));
        for road_type in std::iter::once(street_type).chain(abbreviated) {
            words[index + 1] = road_type;
            let retry = TextSearchOptions {
                query: words.join(" "),
                focus,
                ..options.clone()
            };
            if let Some(hit) = self
                .search_at(&retry, Depth::Retry, request)?
                .into_iter()
                .find(|hit| {
                    hit.matched.housenumber == Some(PartMatch::Matched)
                        && hit.matched.street == Some(PartMatch::Matched)
                        && [hit.matched.locality, hit.matched.postcode]
                            .contains(&Some(PartMatch::Matched))
                        && !places_contradicted(hit.matched)
                })
            {
                return Ok(Some(hit));
            }
        }
        Ok(None)
    }

    pub(super) fn address_with_abbreviated_street(
        &self,
        options: &TextSearchOptions,
        hits: &[TextSearchHit],
        request: &Request,
    ) -> Result<Option<TextSearchHit>> {
        let Some(anchor) = hits.first().filter(|hit| {
            hit.matched.housenumber != Some(PartMatch::Matched)
                && hit.matched.locality == Some(PartMatch::Matched)
                && hit.matched.street == Some(PartMatch::Partial)
        }) else {
            return Ok(None);
        };
        let Some(point) = anchor.record.point else {
            return Ok(None);
        };
        let Some(query) = search_key(&options.query) else {
            return Ok(None);
        };
        let expanded = expand_address_abbreviations(&query);
        let words = expanded.split_whitespace().collect::<Vec<_>>();
        let Some((number, _)) = words
            .split_first()
            .filter(|(number, _)| is_numeric_token(number))
        else {
            return Ok(None);
        };
        let Some(kind) = words
            .iter()
            .enumerate()
            .skip(2)
            .find_map(|(index, word)| is_street_type(word).then_some(index))
        else {
            return Ok(None);
        };
        let end = kind
            + 1
            + usize::from(words.get(kind + 1).is_some_and(|word| {
                matches!(
                    *word,
                    "north"
                        | "south"
                        | "west"
                        | "east"
                        | "northwest"
                        | "northeast"
                        | "southwest"
                        | "southeast"
                )
            }));
        let Some(town) = words.get(end..).filter(|town| !town.is_empty()) else {
            return Ok(None);
        };
        let focus = [point.lon, point.lat];
        let complete = TextAutocompleteOptions {
            layer: Some("address".into()),
            countries: options.countries.clone(),
            focus: Some(focus),
            bbox: options.bbox.or_else(|| Some(bias_bounds(focus))),
            ..TextAutocompleteOptions::new(words[..end].join(" "), 3)
        };
        for candidate in self
            .completion(request)
            .autocomplete_as(&complete, Completion::AddressPrefix)?
        {
            let Some(street) = candidate.record.address.street.as_deref() else {
                continue;
            };
            let retry = TextSearchOptions {
                query: format!("{number} {street}, {}", town.join(" ")),
                ..options.clone()
            };
            if let Some(hit) = self
                .search_at(&retry, Depth::Retry, request)?
                .into_iter()
                .find(|hit| {
                    hit.record_id == candidate.record_id
                        && hit.matched.housenumber == Some(PartMatch::Matched)
                        && hit.matched.street == Some(PartMatch::Matched)
                        && hit.matched.locality == Some(PartMatch::Matched)
                        && !places_contradicted(hit.matched)
                })
            {
                return Ok(Some(hit));
            }
        }
        Ok(None)
    }

    pub(super) fn prefer_exact_street(
        &self,
        options: &TextSearchOptions,
        hits: &mut Vec<TextSearchHit>,
        request: &Request,
    ) -> Result<()> {
        let Some(first) = hits.first().filter(|hit| {
            hit.matched.housenumber == Some(PartMatch::Matched)
                && hit.matched.street == Some(PartMatch::Partial)
                && hit.matched.locality == Some(PartMatch::Matched)
        }) else {
            return Ok(());
        };
        let Some(street) = first
            .record
            .address
            .street
            .as_deref()
            .and_then(street_search_text)
        else {
            return Ok(());
        };
        let numbered = self.judging().descriptors(street.split_whitespace());
        if numbered.directions.is_empty() {
            return Ok(());
        }
        let answers_named_street = |hit: &TextSearchHit| {
            if hit.matched.street != Some(PartMatch::Matched)
                || hit.matched.locality != Some(PartMatch::Matched)
                || places_contradicted(hit.matched)
            {
                return false;
            }
            if hit.matched.housenumber == Some(PartMatch::Matched) {
                return true;
            }
            if hit.record.layer != Layer::Street.as_str() {
                return false;
            }
            street_search_text(&hit.record.name).is_some_and(|name| {
                let exact = self.judging().descriptors(name.split_whitespace());
                exact.names == numbered.names
                    && exact.types == numbered.types
                    && exact.directions.is_empty()
            })
        };
        if let Some(index) = hits.iter().position(answers_named_street) {
            hits[..=index].rotate_right(1);
            return Ok(());
        }
        let retry = TextSearchOptions {
            limit: CHOOSER_HITS,
            ..options.clone()
        };
        if let Some(chosen) = self
            .search_at(&retry, Depth::Retry, request)?
            .into_iter()
            .find(answers_named_street)
        {
            hits.retain(|hit| hit.record_id != chosen.record_id);
            hits.insert(0, chosen);
        }
        Ok(())
    }

    pub(super) fn address_with_unconfirmed_neighbourhood(
        &self,
        options: &TextSearchOptions,
        hits: &[TextSearchHit],
        request: &Request,
    ) -> Result<Option<TextSearchHit>> {
        let exact = |hit: &TextSearchHit| {
            hit.record.layer == Layer::Address.as_str()
                && [
                    hit.matched.housenumber,
                    hit.matched.street,
                    hit.matched.locality,
                ]
                .iter()
                .all(|part| *part == Some(PartMatch::Matched))
                && [
                    hit.matched.unit,
                    hit.matched.region,
                    hit.matched.country,
                    hit.matched.postcode,
                ]
                .iter()
                .all(|part| part.is_none_or(|part| part == PartMatch::Matched))
        };
        if hits.iter().any(exact)
            || options
                .layer
                .as_deref()
                .is_some_and(|layer| layer != "address")
        {
            return Ok(None);
        }
        let fields = options.query.split(',').map(str::trim).collect::<Vec<_>>();
        let dictionaries = self.tagger.dictionaries();
        let locality = |field: &str| {
            dictionary_key(field).is_some_and(|key| {
                dictionaries.contains(NameField::Locality, &key)
                    && !dictionaries.contains(NameField::Country, &key)
            })
        };
        let mut area_pairs = fields
            .windows(2)
            .enumerate()
            .skip(1)
            .filter(|(index, pair)| {
                locality(pair[0])
                    && locality(pair[1])
                    && fields[..*index]
                        .iter()
                        .any(|field| field.split_whitespace().any(is_numeric_token))
            });
        let Some((index, pair)) = area_pairs.next() else {
            return Ok(None);
        };
        if area_pairs.next().is_some() {
            return Ok(None);
        }
        let Some(neighbourhood) = search_key(pair[0]) else {
            return Ok(None);
        };
        let Some(municipality) = search_key(pair[1]) else {
            return Ok(None);
        };
        let retry = TextSearchOptions {
            query: fields[..index]
                .iter()
                .chain(&fields[index + 1..])
                .copied()
                .collect::<Vec<_>>()
                .join(", "),
            limit: CHOOSER_HITS,
            layer: Some(Layer::Address.as_str().to_string()),
            ..options.clone()
        };
        let hits = self.search_at(&retry, Depth::Retry, request)?;
        let mut exact = hits.into_iter().filter(exact);
        let Some(mut hit) = exact.next() else {
            return Ok(None);
        };
        if exact.any(|other| other.record.point != hit.record.point)
            || hit
                .record
                .address
                .locality
                .as_deref()
                .and_then(search_key)
                .as_deref()
                != Some(municipality.as_str())
        {
            return Ok(None);
        }
        let named = |name: &str| search_key(name).as_deref() == Some(neighbourhood.as_str());
        if !hit.record.address.areas.is_empty()
            && !hit.record.address.areas.iter().any(|name| named(name))
        {
            return Ok(None);
        }
        if let Some(area) = self
            .pack
            .boundary_context(hit.record_id)?
            .and_then(|context| context.admin_context.get(PlaceLayer::Neighbourhood))
            && !self
                .pack
                .records()
                .names(area)?
                .iter()
                .any(|name| named(name))
        {
            return Ok(None);
        }
        hit.matched.locality = Some(PartMatch::Partial);
        hit.features.area = Agreement::Unknown;
        Ok(Some(hit))
    }
}

pub(super) fn promote_neighbourhood(
    hits: &mut Vec<TextSearchHit>,
    recovered: TextSearchHit,
    countries: &[CountryCode],
) {
    if let Some(index) = hits.iter().position(|held| {
        held.record_id == recovered.record_id
            && held.record.id == recovered.record.id
            && held.record.layer == recovered.record.layer
    }) {
        hits[..=index].rotate_right(1);
        if !respects_stated_places(&hits[0], countries) {
            hits[0] = recovered;
        }
    } else {
        hits.insert(0, recovered);
    }
}
