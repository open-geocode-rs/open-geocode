use super::*;
use tantivy::query::EnableScoring;

pub(super) fn listing_attempts(
    readings: &[number_reading::AddressVariant],
) -> impl Iterator<Item = &number_reading::AddressVariant> {
    let mut seen = HashSet::new();
    readings
        .iter()
        .filter(move |reading| seen.insert((&reading.streets, reading.number())))
        .take(MAX_RETRIES)
}

pub(super) struct Listing<'a> {
    pub(super) queries: queries::Queries<'a>,
    pub(super) columns: &'a Arc<HashMap<SegmentId, SegmentColumns>>,
}

impl Listing<'_> {
    pub(super) fn list_street(
        &self,
        reading: &number_reading::AddressVariant,
        parcels: bool,
        filters: &Filters<'_>,
        scope: &bounded::Scope,
        request: &Request,
    ) -> Result<Option<Listed>> {
        if reading.streets.is_empty() || request.spent() || !request.allows_search() {
            return Ok(None);
        }
        let (street_field, number_field) = if parcels {
            match (
                self.queries.fields.parcel_street,
                self.queries.fields.parcel_number,
            ) {
                (Some(street), Some(number)) => (street, number),
                _ => return Ok(None),
            }
        } else {
            (
                self.queries.fields.street_text,
                self.queries.fields.address_number,
            )
        };
        let streets = reading
            .streets
            .iter()
            .map(|street| (Occur::Should, exact_term(street_field, street)))
            .collect::<Vec<_>>();
        let searcher = self.queries.reader.searcher();
        let japan_only = !filters.countries.is_empty();
        let in_bounds = |record_id| -> Result<bool> {
            let Some(bbox) = filters.bbox else {
                return Ok(true);
            };
            let (_, lon, lat) = self.queries.pack.records().point(record_id)?;
            Ok(bbox.contains(lon, lat))
        };
        let on_street = || -> Vec<(Occur, Box<dyn Query>)> {
            let mut clauses = vec![
                (
                    Occur::Must,
                    Box::new(BooleanQuery::new(
                        streets
                            .iter()
                            .map(|(occur, query)| (*occur, query.box_clone()))
                            .collect(),
                    )) as Box<dyn Query>,
                ),
                (
                    Occur::Must,
                    self.queries.layer_query(Layer::Address.as_str()),
                ),
                if parcels {
                    (Occur::Must, self.queries.layer_query(PARCEL_LAYER))
                } else {
                    self.queries.parcel_clause()
                },
            ];
            let japan: &[String] = if japan_only { &["JP".to_owned()] } else { &[] };
            clauses.extend(
                self.queries
                    .scope_clauses(&Filters::new(None, japan, filters.bbox)),
            );
            clauses
        };
        let statistics = self.queries.house_statistics(&searcher);
        let list = |query: BooleanQuery| -> Result<Vec<(Score, DocAddress)>> {
            let query = scope.wrap(Box::new(query), Arc::clone(self.columns));
            let scoring = if parcels {
                EnableScoring::enabled_from_searcher(&searcher)
            } else {
                EnableScoring::enabled_from_statistics_provider(&statistics, &searcher)
            };
            let weight = query.weight(scoring)?;
            let mut found = top::Top::new(STREET_DOCUMENTS);
            top::walk(&searcher, weight.as_ref(), None, request, |doc, score| {
                found.offer(score, doc);
                Ok(())
            })?;
            Ok(found.into_sorted())
        };
        let mut numbered = on_street();
        numbered.push((Occur::Must, exact_term(number_field, reading.number())));
        let mut exact = Vec::new();
        for (_, doc) in list(BooleanQuery::new(numbered))? {
            let (first, count) = document_records(self.columns, &searcher, doc)?;
            let country = document_country(self.columns, &searcher, doc)?;
            if !reading.on_written_street(&self.listed_hit(first, country)?) {
                continue;
            }
            self.queries.pack.records().address_numbers(
                first,
                count,
                |record_id, stated, unit| {
                    if exact.len() < STREET_EXACT
                        && reading.matches_number(stated)
                        && reading.unit_match(unit) != Some(PartMatch::Unmatched)
                        && in_bounds(record_id)?
                    {
                        exact.push((record_id, country));
                    }
                    Ok(())
                },
            )?;
        }
        let mut nearest = None::<((u64, u64), RowIndex, Option<CountryCode>)>;
        let mut points = Vec::new();
        let mut range = None::<(u64, u64)>;
        let mut found = !exact.is_empty();
        for (_, doc) in list(BooleanQuery::new(on_street()))? {
            let (first, count) = document_records(self.columns, &searcher, doc)?;
            let country = document_country(self.columns, &searcher, doc)?;
            let probe = self.listed_hit(first, country)?;
            if !reading.on_written_street(&probe) {
                continue;
            }
            self.queries
                .pack
                .records()
                .address_numbers(first, count, |record_id, stated, _| {
                    if !in_bounds(record_id)? {
                        return Ok(());
                    }
                    found = true;
                    let far = reading.number_distance(stated);
                    if let Some(lead) = number_reading::lead(stated) {
                        range =
                            Some(range.map_or((lead, lead), |(low, high)| {
                                (low.min(lead), high.max(lead))
                            }));
                    }
                    if nearest.as_ref().is_none_or(|(best, _, _)| far < *best) {
                        nearest = Some((far, record_id, country));
                    }
                    if points.len() < STREET_HOUSES {
                        points.push((record_id, country));
                    }
                    Ok(())
                })?;
        }
        let numbered_alike = reading
            .written_lead()
            .zip(range)
            .is_some_and(|(written, (low, high))| (low..=high).contains(&written));
        let near = nearest
            .as_ref()
            .is_some_and(|((blocks, _), _, _)| numbered_alike || *blocks <= NEAR_NUMBERS);
        let chosen = if near {
            nearest.map(|(_, record_id, country)| (record_id, country))
        } else {
            let mut located = Vec::with_capacity(points.len());
            for (record_id, country) in points {
                let (_, lon, lat) = self.queries.pack.records().point(record_id)?;
                located.push((lon, lat, record_id, country));
            }
            let count = located.len().max(1) as f64;
            let (lon, lat) = located.iter().fold((0.0, 0.0), |(lon, lat), at| {
                (lon + at.0 / count, lat + at.1 / count)
            });
            located
                .into_iter()
                .min_by(|left, right| {
                    let far = |at: &(f64, f64, RowIndex, Option<CountryCode>)| {
                        (at.0 - lon).powi(2) + (at.1 - lat).powi(2)
                    };
                    far(left).total_cmp(&far(right))
                })
                .map(|at| (at.2, at.3))
        };
        if !found {
            return Ok(None);
        }
        let exact = exact
            .into_iter()
            .map(|(record_id, country)| self.listed_hit(record_id, country))
            .collect::<Result<Vec<_>>>()?;
        let chosen = chosen
            .map(|(record_id, country)| self.listed_hit(record_id, country))
            .transpose()?;
        let stand_in = chosen
            .filter(|hit| {
                hit.record.point.is_some_and(|point| {
                    matches!(
                        point.precision,
                        PointPrecision::Point | PointPrecision::Centroid
                    )
                })
            })
            .map(|mut hit| {
                let stored = hit.record.address.housenumber.as_deref();
                let block = stored.is_some_and(|stored| reading.number_distance(stored).0 == 0);
                let exact =
                    stored.is_some_and(|stored| !reading.partial && reading.matches_number(stored));
                hit.matched.housenumber = Some(match (exact, block) {
                    (true, _) => PartMatch::Matched,
                    (false, true) => PartMatch::Partial,
                    (false, false) => PartMatch::Unmatched,
                });
                hit.matched.street = Some(PartMatch::Matched);
                hit.matched.locality = Some(PartMatch::Matched);
                if let Some(unit) = reading.unit_match(hit.record.address.unit.as_deref()) {
                    hit.matched.unit = Some(unit);
                }
                hit
            });
        Ok(Some(Listed { exact, stand_in }))
    }

    pub(super) fn parcel_answer(
        &self,
        query: &str,
        numbered: bool,
        filters: &Filters<'_>,
        scope: &bounded::Scope,
        request: &Request,
        inside: impl Fn(&TextSearchHit) -> Result<bool>,
    ) -> Result<Option<TextSearchHit>> {
        let Some(field) = self.queries.fields.parcel_street else {
            return Ok(None);
        };
        if !self.queries.pack.records().holds_parcels() {
            return Ok(None);
        }
        let readings = self.readings_stored_in(query, field);
        let mut stand_in = None;
        for reading in listing_attempts(&readings) {
            if reading.partial && stand_in.is_some() {
                break;
            }
            let Some(listed) = self.list_street(reading, true, filters, scope, request)? else {
                continue;
            };
            let mut scoped = Vec::new();
            for mut hit in listed.exact {
                if reading.on_written_street(&hit) && inside(&hit)? {
                    hit.matched.housenumber = Some(PartMatch::Matched);
                    hit.matched.street = Some(PartMatch::Matched);
                    hit.matched.locality = Some(PartMatch::Matched);
                    scoped.push(hit);
                }
            }
            let named = number_reading::named_small_area(query, scoped);
            if !named.is_empty() {
                return Ok(reading.unique_confirmed(named));
            }
            if stand_in.is_none()
                && let Some(hit) = listed.stand_in
                && hit.matched.housenumber != Some(PartMatch::Matched)
                && inside(&hit)?
            {
                stand_in = Some(hit);
            }
        }
        Ok(stand_in.filter(|_| !numbered))
    }

    pub(super) fn listed_hit(
        &self,
        record_id: RowIndex,
        country: Option<CountryCode>,
    ) -> Result<TextSearchHit> {
        let record = self.queries.pack.record_summary(record_id)?;
        Ok(TextSearchHit {
            features: Features {
                country,
                disputed: self.queries.pack.records().header(record_id)?.disputed,
                ..Features::default()
            },
            ..TextSearchHit::of_record(record_id, record)
        })
    }

    pub(super) fn readings_as_stored(&self, query: &str) -> Vec<number_reading::AddressVariant> {
        self.readings_stored_in(query, self.queries.fields.street_text)
    }

    pub(super) fn readings_stored_in(
        &self,
        query: &str,
        field: Field,
    ) -> Vec<number_reading::AddressVariant> {
        let searcher = self.queries.reader.searcher();
        number_reading::address_variants(query)
            .into_iter()
            .flat_map(|reading| {
                reading.into_stored(|street| {
                    searcher
                        .doc_freq(&Term::from_field_text(field, street))
                        .unwrap_or(0)
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pack::fixture::PackFixture;
    use crate::record::SourceProvenance;
    use crate::search::test_corpus::*;
    use crate::test_support::TempDir;
    use std::sync::LazyLock;

    #[test]
    fn equivalent_small_area_spellings_do_not_spend_the_parent_lot_attempt() {
        for prefix in ["雲水市", "鹿児島県雲水市"] {
            for (parent, area) in [("下原", "東市場"), ("西野", "田井")] {
                for lot in ["123", "456"] {
                    let query = format!("{prefix}{parent}字{area}{lot}番1");
                    let readings = number_reading::address_variants(&query)
                        .into_iter()
                        .flat_map(|r| r.into_stored(|s| u64::from(s == parent || s == area)))
                        .collect::<Vec<_>>();
                    let attempts = listing_attempts(&readings)
                        .map(|r| (r.streets[0].as_str(), r.number()))
                        .collect::<Vec<_>>();
                    let number = format!("{lot} 1");
                    assert_eq!(
                        attempts,
                        [
                            (area, number.as_str()),
                            (parent, number.as_str()),
                            (area, lot),
                            (parent, lot)
                        ],
                        "{query}"
                    );
                }
            }
        }
    }

    #[test]
    fn number_reading_needs_a_single_corroborated_address() {
        let searcher = TextSearcher::open(&*NUMBERS).expect("searcher");
        let query = TextSearchOptions {
            layer: Some("address".into()),
            ..TextSearchOptions::new("Portside, Quay Street 1番12号", 1)
        };
        assert_eq!(
            searcher.search(&query).unwrap()[0].record.id,
            "osm:node:101"
        );
        assert_eq!(
            geocode(&searcher, "Quay Street 1番12号", Some("Portside"), None).as_deref(),
            Some("osm:node:101")
        );
        let ambiguous = TextSearchOptions {
            query: "Queensport, Quay Street 1番12号".into(),
            ..query
        };
        assert_eq!(
            searcher.search(&ambiguous).unwrap(),
            searcher
                .search_at(&ambiguous, Depth::Query, &Request::new(Budget::DEFAULT))
                .unwrap()
        );
        assert_eq!(
            geocode(&searcher, "Quay Street 1番12号", Some("Queensport"), None),
            None,
        );
    }

    fn parcel_dataset(writer: &mut PackFixture, dataset: &str) {
        writer.set_dataset_meta(
            [(
                dataset.to_owned(),
                crate::record::DatasetMeta {
                    licence: None,
                    parcels: true,
                },
            )]
            .into(),
        );
    }

    static PARCEL_ONLY: LazyLock<TempDir> = LazyLock::new(|| {
        corpus("search-parcel-only", |writer| {
            parcel_dataset(writer, "registry:lot");
            let mut parcel = address_record("", "1-12-8", "篠路五条4丁目", Some("札幌市"), None);
            parcel.source = SourceProvenance::imported("registry:lot", 1);
            write_located(writer, parcel, [141.365, 43.136], None);
        })
    });

    #[test]
    fn a_parcel_only_pack_recovers_the_stored_spelling_and_checks_every_number_group() {
        let searcher = TextSearcher::open(&*PARCEL_ONLY).expect("searcher");
        for (number, matched) in [
            ("1-12-8", PartMatch::Matched),
            ("1-12-7", PartMatch::Partial),
        ] {
            let hits = searcher
                .search(&TextSearchOptions {
                    layer: Some("address".to_owned()),
                    ..TextSearchOptions::new(format!("札幌市篠路五条四丁目{number}"), 1)
                })
                .expect("lookup");
            assert_eq!(
                hits.iter()
                    .map(|hit| (hit.record.id.as_str(), hit.matched.housenumber))
                    .collect::<Vec<_>>(),
                [("registry:lot:row:1", Some(matched))]
            );
        }
    }

    #[test]
    fn a_number_reading_requires_every_confirmed_record_to_be_near_the_others() {
        let searcher = TextSearcher::open(&*PARCEL_ONLY).expect("searcher");
        let query = "札幌市篠路五条四丁目1-12-8";
        let [middle]: [_; 1] = searcher
            .search(&TextSearchOptions {
                layer: Some("address".to_owned()),
                ..TextSearchOptions::new(query, 1)
            })
            .expect("search")
            .try_into()
            .unwrap_or_else(|hits: Vec<_>| panic!("expected one hit, got {}", hits.len()));
        let reading = number_reading::address_variants(query).remove(0);
        let mut north = middle.clone();
        north.record.point.as_mut().expect("north point").lat += 0.0007;
        let mut south = middle.clone();
        south.record.point.as_mut().expect("south point").lat -= 0.0007;
        assert_eq!(
            reading
                .unique_confirmed(vec![middle.clone(), north.clone()])
                .expect("records within 100 m")
                .record
                .point,
            middle.record.point,
        );
        assert!(
            reading
                .unique_confirmed(vec![middle, north, south])
                .is_none()
        );
    }

    static PARCELS: LazyLock<TempDir> = LazyLock::new(|| {
        corpus("search-parcels", |writer| {
            parcel_dataset(writer, "registry:parcels");
            let house = address_record("osm:node:1", "1-12", "大蔵司二丁目", Some("高槻市"), None);
            write_located(writer, house, [135.5980, 34.8600], None);
            for (row, number, street, point) in [
                (1, "1-12", "大蔵司二丁目", [135.6100, 34.8700]),
                (2, "169-132", "大蔵司二丁目", [135.5959, 34.8618]),
                (3, "1142", "大字原", [135.5907, 34.8853]),
                (4, "31-57", "真上町二丁目", [135.61, 34.86]),
                (5, "31-57", "真上町二丁目", [135.63, 34.86]),
            ] {
                let mut parcel = address_record("", number, street, Some("高槻市"), None);
                parcel.source = SourceProvenance::imported("registry:parcels", row);
                write_located(writer, parcel, point, None);
            }
            let japan_and_korea = [
                ("JP", "日本", 201, [135.63, 34.87]),
                ("KR", "한국", 202, [129.02, 35.10]),
            ];
            let ids = countries(writer, japan_and_korea);
            for (country, (_, _, row, at)) in ids.into_iter().zip(japan_and_korea) {
                let mut parcel = address_record("", "14-23", "富田町三丁目", Some("高槻市"), None);
                parcel.source = SourceProvenance::imported("registry:parcels", row);
                write_located(writer, parcel, at, chain(&[(PlaceLayer::Country, country)]));
            }
        })
    });

    #[test]
    fn a_parcel_answers_a_whole_number_no_house_holds_and_never_a_house_number() {
        let searcher = TextSearcher::open(&*PARCELS).expect("searcher");
        let first = |query: &str| top_ids_limited(&searcher, query, 1).pop();
        assert_eq!(
            first("高槻市大蔵司二丁目1-12").as_deref(),
            Some("osm:node:1")
        );
        assert_eq!(
            first("高槻市大蔵司二丁目1番12号").as_deref(),
            Some("osm:node:1")
        );
        assert_eq!(
            first("高槻市大蔵司二丁目169番132").as_deref(),
            Some("registry:parcels:row:2")
        );
        assert_eq!(
            first("高槻市大字原1142").as_deref(),
            Some("registry:parcels:row:3")
        );
        let (raw, _) = searcher
            .search_pool(&TextSearchOptions::new("高槻市大蔵司二丁目169-132", 5))
            .expect("raw");
        assert!(
            raw.iter()
                .all(|hit| hit.record.id != "registry:parcels:row:2")
        );
        assert_eq!(
            first("高槻市大蔵司二丁目169-132").as_deref(),
            Some("registry:parcels:row:2")
        );
        let outside = searcher
            .search(&TextSearchOptions {
                layer: Some("address".into()),
                bbox: Some(BoundingBox {
                    min_lon: -1.0,
                    min_lat: -1.0,
                    max_lon: 1.0,
                    max_lat: 1.0,
                }),
                ..TextSearchOptions::new("高槻市大蔵司二丁目169-132", 1)
            })
            .expect("search outside the parcel's bounds");
        assert!(outside.is_empty());
    }

    #[test]
    fn a_box_disambiguates_parcels_with_the_same_written_address() {
        let searcher = TextSearcher::open(&*PARCELS).expect("searcher");
        for (longitude, expected) in [
            (135.61, "registry:parcels:row:4"),
            (135.63, "registry:parcels:row:5"),
        ] {
            let hits = searcher
                .search(&TextSearchOptions {
                    layer: Some("address".into()),
                    bbox: Some(BoundingBox {
                        min_lon: longitude - 0.001,
                        max_lon: longitude + 0.001,
                        min_lat: 34.859,
                        max_lat: 34.861,
                    }),
                    ..TextSearchOptions::new("高槻市真上町二丁目31-57", 1)
                })
                .expect("search in box");
            assert_eq!(
                hits.first().map(|hit| hit.record.id.as_str()),
                Some(expected)
            );
            assert_eq!(hits[0].matched.housenumber, Some(PartMatch::Matched));
        }
    }

    #[test]
    fn a_parcel_uses_its_record_country_when_search_is_scoped() {
        let searcher = TextSearcher::open(&*PARCELS).expect("searcher");
        let query = TextSearchOptions {
            layer: Some("address".into()),
            countries: vec!["JP".to_owned()],
            ..TextSearchOptions::new("高槻市富田町三丁目14-23", 1)
        };
        let hits = searcher.search(&query).expect("search in Japan");
        assert_eq!(
            hits.first().map(|hit| hit.record.id.as_str()),
            Some("registry:parcels:row:201")
        );
        let hits = searcher
            .search(&TextSearchOptions {
                bbox: Some(BoundingBox {
                    min_lon: 129.01,
                    max_lon: 129.03,
                    min_lat: 35.09,
                    max_lat: 35.11,
                }),
                ..query
            })
            .expect("search outside Japan");
        assert_eq!(hits.len(), 0);
    }

    static PARCEL_COUNTRIES: LazyLock<TempDir> = LazyLock::new(|| {
        corpus("search-parcel-countries", |writer| {
            parcel_dataset(writer, "registry");
            let japan_and_korea = [
                ("JP", "Japan", 1, [135.63, 34.87]),
                ("KR", "Korea", 2, [129.02, 35.10]),
            ];
            let ids = countries(writer, japan_and_korea);
            for (country, (_, _, id, point)) in ids.into_iter().zip(japan_and_korea) {
                let house = address_record(&format!("osm:node:{id}"), "8", "Pine Road", None, None);
                write_located(
                    writer,
                    house,
                    point,
                    chain(&[(PlaceLayer::Country, country)]),
                );
                for (row, street) in ["Oak Road", "Pear Road", "Elm Road", "Holly Road"]
                    .into_iter()
                    .enumerate()
                {
                    let mut parcel = address_record("", "8", street, None, None);
                    parcel.source = SourceProvenance::imported("registry", id * 10 + row as i64);
                    write_located(
                        writer,
                        parcel,
                        point,
                        chain(&[(PlaceLayer::Country, country)]),
                    );
                }
            }
        })
    });

    #[test]
    fn houses_use_only_nonparcel_country_postings_when_scored() {
        use tantivy::query::Bm25StatisticsProvider;

        let searcher = TextSearcher::open(&*PARCEL_COUNTRIES)
            .expect("searcher")
            .without_structured();
        let index = searcher.reader.searcher();
        let statistics = searcher.queries().house_statistics(&index);
        for (country, expected) in [("JP", "osm:node:1"), ("KR", "osm:node:2")] {
            let term = Term::from_field_text(searcher.fields.country_code, country);
            assert_eq!(statistics.doc_freq(&term).expect("country frequency"), 1);
            let hits = searcher
                .search(&TextSearchOptions {
                    layer: Some("address".to_owned()),
                    countries: vec![country.to_owned()],
                    ..TextSearchOptions::new("8 Pine Road", 1)
                })
                .expect("house search in the requested country");
            assert_eq!(hit_ids(&hits), [expected]);
        }
    }
}
