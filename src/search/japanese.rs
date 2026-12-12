use super::*;

pub(super) struct JapaneseListing<'s, 'q> {
    pub(super) query: &'q str,
    pub(super) readings: &'q [Reading],
    pub(super) stated: &'q [StatedPlaces],
    pub(super) filters: &'q Filters<'q>,
    pub(super) session: &'s Session,
}

impl TextSearcher {
    pub(super) fn japanese_listing(
        &self,
        source: &JapaneseListing<'_, '_>,
        pool: &mut Pool,
    ) -> Result<()> {
        let JapaneseListing {
            query,
            readings,
            stated,
            filters,
            session,
        } = *source;
        let Some(stated) = stated.first() else {
            return Ok(());
        };
        let japan = CountryCode::parse("JP");
        if filters
            .layer
            .is_some_and(|layer| layer != Layer::Address.as_str())
            || (!filters.countries.is_empty()
                && !filters
                    .countries
                    .iter()
                    .any(|country| CountryCode::parse(country) == japan))
        {
            return Ok(());
        }
        let judging = self.judging();
        let placer = judging.placer();
        let numbered = readings
            .first()
            .is_some_and(|reading| reading.plan.house_number.is_some());
        let japanese = |hit: &TextSearchHit| {
            hit.features
                .country
                .is_none_or(|country| Some(country) == japan)
        };
        let judge = |mut hit: TextSearchHit| -> Result<TextSearchHit> {
            let verdict = placer.judge(stated, &hit, session)?;
            hit.placement = verdict.placement;
            hit.matched.region = verdict.region.map(|stand| Stand::part(Some(stand)));
            if let Some(town) = verdict.town {
                hit.matched.locality = Some(Stand::part(Some(town)));
            }
            Ok(hit)
        };
        let mut inside_house = pool.candidates.iter().any(|candidate| {
            !candidate.hit.placement.is_outside()
                && Precision::of(&candidate.hit, numbered) == Precision::Exact
                && candidate.hit.matched.street == Some(PartMatch::Matched)
        });
        let mut held = false;
        let mut stand_in = None;
        let mut listings = HashSet::<(Vec<String>, String)>::new();
        for reading in self
            .listing()
            .readings_as_stored(query)
            .iter()
            .take(MAX_RETRIES)
        {
            if reading.partial && (inside_house || held) {
                break;
            }
            if !listings.insert((reading.streets.clone(), reading.number().to_owned())) {
                continue;
            }
            let Some(listed) = self.listing().list_street(reading, false, filters)? else {
                continue;
            };
            held |= reading.holds_written(&listed.exact);
            let mut inside = Vec::new();
            for hit in listed.exact.into_iter().filter(japanese) {
                let hit = judge(hit)?;
                if hit.placement.is_outside() {
                    let mut hit = hit;
                    hit.matched.housenumber = Some(PartMatch::Matched);
                    hit.matched.street = Some(PartMatch::Matched);
                    pool.push(0, hit, Pooled::Outside);
                } else {
                    inside.push(hit);
                }
            }
            if let Some(hit) = reading.unique_confirmed(inside) {
                inside_house = true;
                pool.push(0, hit, Pooled::Answer { confirmed: true });
                break;
            }
            if stand_in.is_none() {
                stand_in = listed.stand_in.filter(japanese);
            }
        }
        if !held
            && !inside_house
            && let Some(hit) = stand_in
        {
            let hit = judge(hit)?;
            let pooled = if hit.placement.is_outside() {
                Pooled::Outside
            } else {
                Pooled::Answer { confirmed: false }
            };
            pool.push(0, hit, pooled);
        }
        if !number_reading::written_as_house(query) {
            let inside = |hit: &TextSearchHit| -> Result<bool> {
                Ok(japanese(hit) && !placer.judge(stated, hit, session)?.placement.is_outside())
            };
            if let Some(hit) =
                self.listing()
                    .parcel_answer(query, held || inside_house, filters, inside)?
            {
                pool.push(0, judge(hit)?, Pooled::Answer { confirmed: true });
            }
        }
        if !inside_house && filters.layer.is_none() {
            for hit in self.japanese_stand_ins(query)? {
                let hit = judge(hit)?;
                if !hit.placement.is_outside() && filters.admit(&hit) {
                    pool.push(0, hit, Pooled::Answer { confirmed: false });
                }
            }
        }
        Ok(())
    }

    fn japanese_stand_ins(&self, query: &str) -> Result<Vec<TextSearchHit>> {
        let japan = CountryCode::parse("JP");
        let variants = number_reading::address_variants(query);
        let Some(text) = variants
            .iter()
            .find(|variant| !variant.partial)
            .map(number_reading::AddressVariant::area_text)
            .or_else(|| {
                variants
                    .is_empty()
                    .then(|| query.trim())
                    .filter(|text| text.chars().any(lattice::is_unspaced))
            })
        else {
            return Ok(Vec::new());
        };
        let mut areas = Vec::new();
        let mut towns = Vec::new();
        for name in number_reading::place_texts(text)
            .into_iter()
            .take(MAX_TOWN_TEXTS)
        {
            for id in self.place_table.exact(name) {
                let entry = self.place_table.entry(id)?;
                let found = match entry.tier {
                    Some(PlaceLayer::Neighbourhood) => &mut areas,
                    Some(PlaceLayer::Locality) => &mut towns,
                    _ => continue,
                };
                if !found.contains(&entry.row) && reach::country_of(&self.pack, entry.row)? == japan
                {
                    found.push(entry.row);
                }
            }
        }
        areas
            .into_iter()
            .chain(towns)
            .map(|row| self.listing().listed_hit(row, japan))
            .collect()
    }

    pub(super) fn retry_number(
        &self,
        options: &TextSearchOptions,
        reading: &mut number_reading::AddressVariant,
    ) -> Result<Vec<TextSearchHit>> {
        let alternative = options.retry_as(reading.query.clone(), Layer::Address);
        self.search_at_with(&alternative, Depth::Retry, |offered| {
            self.witness_number_reading(reading, offered)?;
            Ok(true)
        })
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::PlaceLayer;
    use crate::search::test_corpus::*;
    use crate::test_support::TempDir;
    use std::sync::LazyLock;

    const IZUMI: [f64; 2] = [130.3527, 32.0888];

    static PREFECTURES: LazyLock<TempDir> = LazyLock::new(|| {
        corpus("search-japanese-prefectures", |writer| {
            let [japan, _] = countries(
                writer,
                [
                    ("JP", "日本", 19801, [139.69, 35.68]),
                    ("KR", "한국", 19802, [127.0, 37.5]),
                ],
            );
            let kagoshima = boundary(
                writer,
                PlaceLayer::Region,
                "鹿児島県",
                19810,
                [130.55, 31.56],
                chain(&[(PlaceLayer::Country, japan)]),
            );
            let saitama = boundary(
                writer,
                PlaceLayer::Region,
                "埼玉県",
                19811,
                [139.64, 35.86],
                chain(&[(PlaceLayer::Country, japan)]),
            );
            let izumi = boundary(
                writer,
                PlaceLayer::Locality,
                "出水市",
                19812,
                IZUMI,
                chain(&[
                    (PlaceLayer::Country, japan),
                    (PlaceLayer::Region, kagoshima),
                ]),
            );
            let kawagoe = boundary(
                writer,
                PlaceLayer::Locality,
                "川越市",
                19813,
                [139.48, 35.92],
                chain(&[(PlaceLayer::Country, japan), (PlaceLayer::Region, saitama)]),
            );
            let mut house =
                address_record("osm:node:19803", "13-16", "昭和町", Some("出水市"), None);
            house.address.region = Some("鹿児島県".to_owned());
            write_located(
                writer,
                house,
                IZUMI,
                chain(&[
                    (PlaceLayer::Country, japan),
                    (PlaceLayer::Region, kagoshima),
                    (PlaceLayer::Locality, izumi),
                ]),
            );
            let mut other = address_record("osm:node:19804", "2-5", "昭和町", Some("川越市"), None);
            other.address.region = Some("埼玉県".to_owned());
            write_located(
                writer,
                other,
                [139.48, 35.92],
                chain(&[
                    (PlaceLayer::Country, japan),
                    (PlaceLayer::Region, saitama),
                    (PlaceLayer::Locality, kawagoe),
                ]),
            );
        })
    });

    fn first(
        searcher: &TextSearcher,
        options: &TextSearchOptions,
    ) -> Option<(String, bool, Option<PartMatch>)> {
        searcher
            .search(options)
            .expect("search")
            .first()
            .map(|hit| (hit.record.id.clone(), hit.fallback, hit.matched.region))
    }

    #[test]
    fn a_stated_prefecture_is_honoured_on_the_japanese_path() {
        let searcher = TextSearcher::open(&*PREFECTURES).expect("searcher");
        for query in ["埼玉県出水市昭和町13-16", "13-16 昭和町, 出水市, 埼玉県"] {
            assert_eq!(
                first(&searcher, &TextSearchOptions::new(query, 5)),
                Some((
                    "osm:node:19803".to_owned(),
                    true,
                    Some(PartMatch::Unmatched)
                )),
                "{query}"
            );
        }
        assert_eq!(
            first(
                &searcher,
                &TextSearchOptions::new("鹿児島県出水市昭和町13-16", 5)
            ),
            Some(("osm:node:19803".to_owned(), false, Some(PartMatch::Matched)))
        );
    }

    #[test]
    fn japanese_listings_answer_inside_the_request_scope() {
        let searcher = TextSearcher::open(&*PREFECTURES).expect("searcher");
        let [west, south] = IZUMI;
        for query in ["鹿児島県出水市昭和町13-16", "埼玉県出水市昭和町13-16"] {
            for (countries, bbox) in [
                (vec!["KR".to_owned()], None),
                (
                    Vec::new(),
                    Some(BoundingBox {
                        min_lon: west + 1.0,
                        min_lat: south + 1.0,
                        max_lon: west + 2.0,
                        max_lat: south + 2.0,
                    }),
                ),
            ] {
                let scoped = TextSearchOptions {
                    countries: countries.clone(),
                    bbox,
                    ..TextSearchOptions::new(query, 10)
                };
                let hits = searcher.search(&scoped).expect("search");
                assert!(
                    hits.iter().all(|hit| {
                        hit.record.id != "osm:node:19803"
                            && bbox.is_none_or(|bbox| {
                                hit.record
                                    .point
                                    .is_some_and(|point| bbox.contains(point.lon, point.lat))
                            })
                            && (countries.is_empty()
                                || hit.features.country == CountryCode::parse("KR"))
                    }),
                    "{query} {countries:?} {bbox:?}: {:?}",
                    hit_ids(&hits)
                );
            }
        }
    }
}
