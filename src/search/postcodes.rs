use super::*;

pub(super) struct Postcodes<'a> {
    pub(super) queries: queries::Queries<'a>,
    pub(super) spatial: &'a spatial_index::Reader,
    pub(super) columns: &'a HashMap<SegmentId, SegmentColumns>,
}

impl Postcodes<'_> {
    pub(super) fn postcode_reading(
        &self,
        options: &TextAutocompleteOptions,
    ) -> Result<Vec<TextSearchHit>> {
        if options
            .layer
            .as_deref()
            .is_some_and(|layer| layer != Layer::Postcode.as_str())
        {
            return Ok(Vec::new());
        }
        let words = options
            .query
            .split(|character: char| character.is_whitespace() || character == ',')
            .filter(|word| !word.is_empty())
            .collect::<Vec<_>>();
        let count = words.len();
        let splits = [
            (0, 2),
            (0, 1),
            (count.saturating_sub(2), count),
            (count.saturating_sub(1), count),
        ];
        let searcher = self.queries.reader.searcher();
        for (start, end) in splits {
            if end > count || start >= end || end - start > count {
                continue;
            }
            let code_words = &words[start..end];
            if !code_words
                .iter()
                .any(|word| word.bytes().any(|byte| byte.is_ascii_digit()))
                || code_words.len() == 2
                    && !code_words[1]
                        .bytes()
                        .any(|byte| byte.is_ascii_alphanumeric())
            {
                continue;
            }
            let Some(code) = compact_postcode(&code_words.join(" ")) else {
                continue;
            };
            if code.chars().count() < 3 {
                continue;
            }
            let rest = words[..start]
                .iter()
                .chain(&words[end..])
                .copied()
                .collect::<Vec<_>>()
                .join(" ");
            let rest = search_key(&rest);
            let spaced = search_key(&code_words.join(" ")).unwrap_or_else(|| code.clone());
            let splits = if code_words.len() == 1 && spaced == code && code.is_ascii() {
                (1..code.len())
                    .map(|at| format!("{} {}", &code[..at], &code[at..]))
                    .collect::<Vec<_>>()
            } else {
                vec![spaced]
            };
            let prefixed = |prefix: &str| -> Result<Vec<String>> {
                let mut terms =
                    Self::terms_with_prefix(&searcher, self.queries.fields.postcode_exact, prefix)?;
                if prefix == code {
                    for split in splits.iter().filter(|split| **split != code) {
                        terms.extend(Self::terms_with_prefix(
                            &searcher,
                            self.queries.fields.postcode_exact,
                            split,
                        )?);
                    }
                }
                Ok(terms)
            };
            let mut terms = prefixed(&code)?;
            let digits = |word: &str| word.bytes().any(|byte| byte.is_ascii_digit());
            let written_apart = match code_words {
                [first, second] => digits(first) && digits(second),
                [word] => word
                    .split_once('-')
                    .is_some_and(|(left, right)| digits(left) && digits(right)),
                _ => false,
            };
            let base = compact_postcode(code_words[0].split('-').next().unwrap_or_default())
                .map_or(0, |base| base.len());
            let mut start = code.len();
            while terms.is_empty() && written_apart && start > base.max(3) {
                start = code[..start].char_indices().last().map_or(0, |(at, _)| at);
                terms = prefixed(&code[..start])?;
            }
            if terms.is_empty() {
                continue;
            }
            let dictionaries = self.queries.tagger.dictionaries();
            let mut found = Vec::new();
            let mut seen = Vec::<(String, [f64; 2])>::new();
            let whole = terms
                .iter()
                .filter(|term| compact_postcode(term).as_deref() == Some(code.as_str()))
                .cloned()
                .collect::<Vec<_>>();
            let exact = self.postcode_records_in(Some(options), &whole, POSTCODE_AREA_RECORDS)?;
            let prefixed =
                self.postcode_records_in(Some(options), &terms, POSTCODE_AREA_RECORDS)?;
            for record_id in exact.into_iter().chain(prefixed) {
                let Record::Postcode(record) = self.queries.pack.records().record(record_id)?
                else {
                    continue;
                };
                let Some(term) = compact_postcode(&record.postcode) else {
                    continue;
                };
                if let Some(rest) = &rest
                    && !self.names_rest(record_id, &record.postcode, rest)?
                {
                    continue;
                }
                let summary = self.queries.pack.record_summary(record_id)?;
                let (_, lon, lat) = self.queries.pack.records().point(record_id)?;
                let at = [lon, lat];
                if options.bbox.is_some_and(|bbox| !bbox.contains(lon, lat)) {
                    continue;
                }
                if seen.iter().any(|(held, point)| {
                    *held == term && haversine_m(point[0], point[1], at[0], at[1]) <= BIAS_RADIUS_M
                }) {
                    continue;
                }
                seen.push((term.clone(), at));
                let distance = options
                    .focus
                    .map(|[lon, lat]| haversine_m(lon, lat, at[0], at[1]));
                let near = distance.is_some_and(|distance| distance <= BIAS_RADIUS_M);
                let weight = record
                    .country
                    .map_or(0.0, |country| dictionaries.country_weight(country));
                let key = (
                    !near,
                    term != code,
                    std::cmp::Reverse((weight * 1e6) as u64),
                    distance.map_or(0, |distance| distance as u64),
                    term,
                );
                let mut hit = TextSearchHit::of_record(record_id, summary);
                hit.highlights = typed_highlights(&options.query, &hit.record.label);
                found.push((key, hit));
            }
            if found.is_empty() {
                continue;
            }
            found.sort_by(|left, right| left.0.cmp(&right.0));
            return Ok(found.into_iter().map(|(_, hit)| hit).collect());
        }
        Ok(Vec::new())
    }

    fn names_rest(&self, record_id: RowIndex, postcode: &str, rest: &str) -> Result<bool> {
        let own = search_key(postcode).unwrap_or_default();
        let context = self.queries.pack.boundary_context(record_id)?;
        let entries = context
            .iter()
            .flat_map(|context| context.admin_context.entries())
            .map(|entry| entry.record_id)
            .collect::<Vec<_>>();
        for word in rest.split_whitespace() {
            if own.split_whitespace().any(|own| own == word) {
                continue;
            }
            let mut named = false;
            for &area in &entries {
                if self
                    .queries
                    .area_words(area)?
                    .iter()
                    .any(|area| area == word)
                    || self
                        .queries
                        .pack
                        .subdivision_code(area)
                        .and_then(|iso| iso.split_once('-'))
                        .is_some_and(|(_, code)| code.to_lowercase() == word)
                {
                    named = true;
                    break;
                }
            }
            if !named {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(super) fn postcode_standing(
        &self,
        hit: &TextSearchHit,
        postcode: &QueryPostcode,
    ) -> Result<Option<Standing>> {
        if postcode.forms.is_empty() {
            return Ok(None);
        }
        if postcode.explicit
            && hit.record.layer == Layer::Interpolation.as_str()
            && hit.record.source.dataset == crate::tiger::DATASET
            && let Some(own) = hit
                .record
                .address
                .postcode
                .as_deref()
                .and_then(compact_postcode)
        {
            return Ok(Some(if postcode.forms.contains(&own) {
                Standing::Own
            } else if postcode.holds(&own) {
                Standing::Taken
            } else {
                Standing::Contradicts
            }));
        }
        let records = self.queries.pack.records();
        let own = records
            .postcodes(hit.record_id)?
            .iter()
            .filter_map(|own| compact_postcode(own))
            .filter(|own| postcode.holds(own))
            .map(|own| {
                if postcode.forms.contains(&own) {
                    Standing::Own
                } else {
                    Standing::Taken
                }
            })
            .min();
        if own.is_some() {
            return Ok(own);
        }
        let placed = |placement: bool| {
            if placement {
                Standing::Taken
            } else {
                Standing::Contradicts
            }
        };
        if let Some(point) = hit.record.point {
            if !self.areas(postcode)?.is_empty() {
                if let Some(placement) = self.placement(postcode, point.lon, point.lat)? {
                    return Ok(Some(placed(placement)));
                }
            } else if self.unlike_postcode_near(point.lon, point.lat, postcode)? {
                return Ok(Some(Standing::Contradicts));
            }
        }
        Ok(records
            .postcode(hit.record_id)?
            .map(|_| Standing::Contradicts))
    }

    pub(super) fn unlike_postcode_near(
        &self,
        lon: f64,
        lat: f64,
        postcode: &QueryPostcode,
    ) -> Result<bool> {
        let Some(candidate) = self
            .spatial
            .context_candidates(lon, lat, POSTCODE_AREA_RADIUS_M, POSTCODE_NEIGHBOURS)?
            .into_iter()
            .find(|candidate| candidate.layer == Layer::Postcode)
        else {
            return Ok(false);
        };
        Ok(self
            .queries
            .pack
            .records()
            .postcode(candidate.record_id)?
            .and_then(|near| compact_postcode(&near))
            .is_some_and(|near| postcode.agreement(&near) == 0))
    }

    pub(super) fn query_postcode(&self, plan: &QueryPlan) -> Result<QueryPostcode> {
        Ok(self.query_postcode_unplaced(plan)?.placed())
    }

    pub(super) fn areas<'p>(&self, postcode: &'p QueryPostcode) -> Result<&'p [PostcodeArea]> {
        let Some(areas) = &postcode.areas else {
            return Ok(&[]);
        };
        if let Some(areas) = areas.get() {
            return Ok(areas);
        }
        let found = self.postcode_areas(&postcode.exact)?;
        Ok(areas.get_or_init(|| found))
    }

    fn placement(&self, postcode: &QueryPostcode, lon: f64, lat: f64) -> Result<Option<bool>> {
        let areas = self.areas(postcode)?;
        let distances = areas
            .iter()
            .map(|area| area.distance_m(lon, lat))
            .collect::<Vec<_>>();
        if areas
            .iter()
            .zip(&distances)
            .any(|(area, distance)| *distance <= area.spread_m)
        {
            return Ok(Some(true));
        }
        if areas.iter().zip(&distances).all(|(area, distance)| {
            let farthest = area.spread_m.max(POSTCODE_AREA_REACH_LIMIT_M);
            distance / farthest > POSTCODE_CONTRADICTING_REACHES
        }) {
            return Ok(Some(false));
        }
        let mut nearest = f64::INFINITY;
        for (area, distance) in areas.iter().zip(distances) {
            nearest = nearest.min(distance / self.reach_m(area)?);
        }
        Ok(if nearest <= 1.0 {
            Some(true)
        } else if nearest > POSTCODE_CONTRADICTING_REACHES {
            Some(false)
        } else {
            None
        })
    }

    fn reach_m(&self, area: &PostcodeArea) -> Result<f64> {
        if let Some(reach) = area.reach_m.get() {
            return Ok(*reach);
        }
        let reach = area.spread_m.max(self.nearest_other_postcode_m(area)?);
        Ok(*area.reach_m.get_or_init(|| reach))
    }

    pub(super) fn query_postcode_unplaced(&self, plan: &QueryPlan) -> Result<QueryPostcode> {
        let mut postcode = plan.postcode();
        if postcode.forms.is_empty() {
            return Ok(postcode);
        }
        if let Some((first, _)) = postcode.exact.split_once(' ')
            && self
                .postcode_records(std::slice::from_ref(&postcode.exact), 1)?
                .is_empty()
            && !self.postcode_records(&[first.to_string()], 1)?.is_empty()
        {
            postcode = QueryPostcode {
                explicit: postcode.explicit,
                ..QueryPostcode::of(&[first.to_string()])
            };
        }
        Ok(postcode)
    }

    pub(super) fn postcode_areas(&self, exact: &str) -> Result<Vec<PostcodeArea>> {
        let searcher = self.queries.reader.searcher();
        let ends = exact
            .char_indices()
            .rev()
            .map(|(at, character)| at + character.len_utf8());
        let mut sparse = None;
        for end in ends {
            let prefix = &exact[..end];
            if prefix.ends_with(char::is_whitespace) {
                continue;
            }
            let terms =
                Self::terms_with_prefix(&searcher, self.queries.fields.postcode_exact, prefix)?;
            if terms.is_empty() {
                continue;
            }
            let mut by_country = HashMap::<Option<CountryCode>, Vec<(RowIndex, [f64; 2])>>::new();
            for record_id in self.postcode_records(&terms, POSTCODE_AREA_RECORDS)? {
                if let Record::Postcode(record) = self.queries.pack.records().record(record_id)? {
                    let (_, lon, lat) = self.queries.pack.records().point(record_id)?;
                    by_country
                        .entry(record.country)
                        .or_default()
                        .push((record_id, [lon, lat]));
                }
            }
            if by_country.is_empty() {
                continue;
            }
            let own = end == exact.len();
            if !own
                && by_country
                    .values()
                    .all(|members| members.len() < POSTCODE_AREA_MIN_NEIGHBOURS)
            {
                sparse.get_or_insert(by_country);
                continue;
            }
            by_country.retain(|_, members| own || members.len() >= POSTCODE_AREA_MIN_NEIGHBOURS);
            return Ok(Self::postcode_areas_of(by_country));
        }
        Ok(sparse.map_or_else(Vec::new, Self::postcode_areas_of))
    }

    fn postcode_areas_of(
        by_country: HashMap<Option<CountryCode>, Vec<(RowIndex, [f64; 2])>>,
    ) -> Vec<PostcodeArea> {
        let mut areas = by_country.into_values().collect::<Vec<_>>();
        areas.sort_by_key(|members| members.iter().map(|(record, _)| *record).min());
        areas
            .into_iter()
            .map(|members| {
                let (members, points) = members.into_iter().unzip();
                PostcodeArea::new(points, members)
            })
            .collect()
    }

    fn nearest_other_postcode_m(&self, area: &PostcodeArea) -> Result<f64> {
        let mut nearest = POSTCODE_AREA_REACH_LIMIT_M;
        for [lon, lat] in &area.points {
            let other = self
                .spatial
                .context_candidates(*lon, *lat, nearest, POSTCODE_NEIGHBOURS)?
                .into_iter()
                .find(|candidate| {
                    candidate.layer == Layer::Postcode
                        && !area.members.contains(&candidate.record_id)
                });
            if let Some(other) = other {
                nearest = nearest.min(other.distance_m);
            }
        }
        Ok(nearest)
    }

    pub(super) fn terms_with_prefix(
        searcher: &Searcher,
        field: Field,
        prefix: &str,
    ) -> Result<Vec<String>> {
        let upper = utf8_prefix_end(prefix);
        let mut found = std::collections::BTreeSet::new();
        for segment in searcher.segment_readers() {
            let index = segment.inverted_index(field)?;
            let mut terms = index.terms().range().ge(prefix).lt(&upper).into_stream()?;
            while found.len() < POSTCODE_AREA_TERMS && terms.advance() {
                if let Ok(term) = std::str::from_utf8(terms.key()) {
                    found.insert(term.to_string());
                }
            }
        }
        Ok(found.into_iter().collect())
    }

    pub(super) fn postcode_weights(&self, terms: &[String]) -> Result<PostcodeWeights> {
        let mut weights = PostcodeWeights::default();
        for term in terms {
            if weights.terms.contains_key(term) {
                continue;
            }
            let by_country = self
                .queries
                .postcode_weights
                .get_or(term.clone(), || self.country_weights(term))?;
            weights.terms.insert(term.clone(), by_country);
        }
        Ok(weights)
    }

    fn country_weights(&self, term: &String) -> Result<Arc<CountryWeights>> {
        let mut covered = HashMap::<Option<CountryCode>, u64>::new();
        for record_id in self.postcode_records(std::slice::from_ref(term), POSTCODE_RECORD_LIMIT)? {
            if let Record::Postcode(record) = self.queries.pack.records().record(record_id)? {
                *covered.entry(record.country).or_default() += record.source.record_count;
            }
        }
        let addresses = self.queries.pack.postcode_addresses();
        Ok(covered
            .into_iter()
            .map(|(country, covered)| {
                (
                    country,
                    PostcodeWeights::agreement(covered, addresses.of(country)),
                )
            })
            .collect())
    }

    pub(super) fn postcode_records(&self, terms: &[String], limit: usize) -> Result<Vec<RowIndex>> {
        self.postcode_records_in(None, terms, limit)
    }

    pub(super) fn postcode_records_in(
        &self,
        options: Option<&TextAutocompleteOptions>,
        terms: &[String],
        limit: usize,
    ) -> Result<Vec<RowIndex>> {
        let mut clauses = vec![
            (
                Occur::Must,
                self.queries.layer_query(Layer::Postcode.as_str()),
            ),
            (
                Occur::Must,
                Box::new(BooleanQuery::new(
                    terms
                        .iter()
                        .map(|term| {
                            (
                                Occur::Should,
                                exact_term(self.queries.fields.postcode_exact, term),
                            )
                        })
                        .collect(),
                )),
            ),
        ];
        clauses.extend(options.into_iter().flat_map(|options| {
            self.queries
                .scope_clauses(&Filters::new(None, &options.countries, options.bbox))
        }));
        let query = BooleanQuery::new(clauses);
        let searcher = self.queries.reader.searcher();
        self.queries
            .house_search(&searcher, &query, &TopDocs::with_limit(limit))?
            .into_iter()
            .map(|(_, doc)| Ok(document_records(self.columns, &searcher, doc)?.0))
            .collect()
    }

    pub(super) fn postcode_record_id(
        &self,
        postcode: &str,
        country: Option<&str>,
    ) -> Result<Option<String>> {
        let Some(term) = search_key(postcode) else {
            return Ok(None);
        };
        let wanted = labels::derived_postcode_id(country.and_then(CountryCode::parse), postcode);
        for id in self.postcode_records(&[term], POSTCODE_RECORDS_READ)? {
            let summary = self.queries.pack.record_summary(id)?;
            if summary.id == wanted {
                return Ok(Some(summary.id));
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pack::fixture::PackFixture;
    use crate::search::test_corpus::*;
    use crate::test_support::TempDir;

    #[test]
    fn geocode_rejects_hits_in_a_different_postcode() {
        let searcher = TextSearcher::open(&*POSTCODES).expect("searcher");

        assert_eq!(
            geocode(&searcher, "10 Gerrard Street", None, Some("K7L 1A1")),
            None
        );
        assert_eq!(
            geocode(&searcher, "10 Gerrard Street", None, Some("m5v1a1")).as_deref(),
            Some("osm:node:1")
        );
        let forward_sortation_area = Some("M5V");
        assert_eq!(
            geocode(&searcher, "10 Gerrard Street", None, forward_sortation_area).as_deref(),
            Some("osm:node:1")
        );
    }

    #[test]
    fn geocode_infers_the_postcode_area_of_hits_without_one() {
        let searcher = TextSearcher::open(&*POSTCODES).expect("searcher");

        assert_eq!(
            geocode(&searcher, "44 Gould Street", None, Some("T5T 1A1")),
            None
        );
        assert_eq!(
            geocode(&searcher, "44 Gould Street", None, Some("J0J 1K0")).as_deref(),
            Some("osm:node:301")
        );
        assert_eq!(
            geocode(&searcher, "7 Far Road", None, Some("T5T 1A1")).as_deref(),
            Some("osm:node:302")
        );
    }

    #[test]
    fn geocode_reads_a_postcode_two_countries_share_in_each_one() {
        let searcher = TextSearcher::open(&*POSTCODES).expect("searcher");

        for (country, street, id, foreign, other) in [
            ("NZ", "10 Elliot Street", "osm:node:401", "2111", "au"),
            ("AU", "10 Ferry Street", "osm:node:402", "2113", "nz"),
        ] {
            assert_eq!(
                geocode(&searcher, street, None, Some("2110")).as_deref(),
                Some(id),
                "the {country} 2110 is not measured against the other country's"
            );
            assert_eq!(
                geocode(&searcher, street, None, Some(foreign)),
                Some(format!("derived:osm:postcode:{other}:{foreign}")),
                "{foreign} contradicts the {country} address"
            );
        }
    }

    #[test]
    fn a_postcode_two_countries_share_is_read_in_the_country_and_box_asked() {
        use crate::record::PlaceLayer::Country;

        let dir = TempDir::new("search-postcode-scope");
        let mut writer = PackFixture::create(&dir).expect("writer");
        let ids = countries(
            &mut writer,
            [
                ("AU", "Australia", 9001, [134.0, -25.0]),
                ("NZ", "New Zealand", 9002, [172.0, -41.0]),
            ],
        );
        for (country, code, point) in [
            (ids[0], "AU", [151.150, -33.830]),
            (ids[1], "NZ", [174.944, -37.065]),
        ] {
            writer
                .add(
                    &postcode_record("2110", Some(code), point),
                    chain(&[(Country, country)]),
                )
                .expect("postcode");
        }
        writer.finish().expect("finish");
        let searcher = TextSearcher::open(&dir).expect("searcher");
        let ids = |countries: &[&str], bbox| {
            searcher
                .postcodes()
                .postcode_reading(&TextAutocompleteOptions {
                    countries: countries.iter().map(ToString::to_string).collect(),
                    bbox,
                    ..TextAutocompleteOptions::new("2110", 10)
                })
                .expect("reading")
                .into_iter()
                .map(|hit| hit.record.id)
                .collect::<Vec<_>>()
        };
        let auckland = BoundingBox {
            min_lon: 174.0,
            min_lat: -38.0,
            max_lon: 175.5,
            max_lat: -36.0,
        };
        assert_eq!(ids(&["NZ"], None), ["derived:osm:postcode:nz:2110"]);
        assert_eq!(ids(&["AU"], None), ["derived:osm:postcode:au:2110"]);
        assert_eq!(ids(&[], Some(auckland)), ["derived:osm:postcode:nz:2110"]);
        assert_eq!(ids(&["AU"], Some(auckland)), Vec::<String>::new());
    }

    #[test]
    fn a_house_between_its_streets_postcodes_lies_in_the_one_asked_for() {
        let searcher = TextSearcher::open(&*POSTCODES).expect("searcher");

        for limit in [1, 10] {
            assert_eq!(
                top_ids_limited(&searcher, "1161 Dundas Street, M4M 1L3", limit)[0],
                "osm:node:501",
                "limit {limit}"
            );
        }
    }

    #[test]
    fn geocode_accepts_hits_near_a_busier_neighbouring_postcode_area() {
        let searcher = TextSearcher::open(&*POSTCODES).expect("searcher");

        assert_eq!(
            geocode(&searcher, "5 Line Road", None, Some("E4E 2B2")).as_deref(),
            Some("osm:node:601")
        );
        assert_eq!(
            geocode(&searcher, "5 Line Road", None, Some("H6H 3C3")),
            None
        );
    }

    #[test]
    fn searches_postcode_text() {
        let searcher = TextSearcher::open(&*BASICS).expect("searcher");
        let hits = searcher
            .search(&TextSearchOptions {
                layer: Some("postcode".to_string()),
                ..TextSearchOptions::new("V6B", 5)
            })
            .expect("search");

        assert_eq!(hit_ids(&hits), ["derived:osm:postcode:V6B"]);
        assert_eq!(hits[0].record.layer, "postcode");
    }

    #[test]
    fn a_postcode_cannot_turn_another_street_into_the_written_house() {
        let dir = corpus("street-postcode", |writer| {
            writer.set_postcode_areas(crate::text_index::PostcodeAreas::new([
                ("41001".to_string(), [-81.0, 40.0]),
                ("41002".to_string(), [-80.0, 40.0]),
            ]));
            for (id, street, postcode, lon) in [
                ("osm:node:901", "Rose Lane", "41002", -80.0),
                ("osm:node:902", "Rose Road", "41001", -81.0),
            ] {
                write_located(
                    writer,
                    address_record(id, "5", street, None, Some(postcode)),
                    [lon, 40.0],
                    None,
                );
                writer
                    .add(&postcode_record(postcode, None, [lon, 40.0]), None)
                    .expect("postcode");
            }
        });
        let searcher = TextSearcher::open(&dir).expect("searcher");
        let hits = top_ids(&searcher.without_structured(), "5 Rose Lane 41001");
        assert_eq!(
            hits.first().map(String::as_str),
            Some("osm:node:901"),
            "{hits:?}"
        );
    }

    #[test]
    fn a_hit_contradicting_the_stated_postcode_does_not_end_the_search() {
        let searcher = TextSearcher::open(&*POSTCODES).expect("searcher");

        assert_eq!(
            top_ids(&searcher, "8 High Street, 7304"),
            vec!["osm:way:802", "osm:node:801"]
        );
        assert!(top_ids(&searcher, "8 High Street").contains(&"osm:node:801".to_string()));
    }
}
