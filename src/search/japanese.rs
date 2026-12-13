use super::*;

pub(super) struct JapaneseListing<'s, 'q> {
    pub(super) query: &'q str,
    pub(super) readings: &'q [Reading],
    pub(super) stated: &'q [StatedPlaces],
    pub(super) filters: &'q Filters<'q>,
    pub(super) request: &'s Request,
}

impl JapaneseListing<'_, '_> {
    fn scope(&self) -> Option<&StatedPlaces> {
        let japan = CountryCode::parse("JP");
        let filters = self.filters;
        if filters
            .layer
            .is_some_and(|layer| layer != Layer::Address.as_str())
            || (!filters.countries.is_empty()
                && !filters
                    .countries
                    .iter()
                    .any(|country| CountryCode::parse(country) == japan))
        {
            return None;
        }
        self.stated.first()
    }

    fn numbered(&self) -> bool {
        self.readings
            .first()
            .is_some_and(|reading| reading.plan.house_number.is_some())
    }
}

#[derive(Default)]
pub(super) struct JapaneseListed {
    found: bool,
    guesses: Vec<(TextSearchHit, Pooled)>,
}

struct Offers<'p> {
    written: Vec<number_reading::AddressVariant>,
    pool: &'p mut Pool,
    guesses: Vec<(TextSearchHit, Pooled)>,
}

impl Offers<'_> {
    fn carries_written(&self, hit: &TextSearchHit) -> bool {
        hit.record
            .address
            .housenumber
            .as_deref()
            .is_some_and(|stored| {
                self.written
                    .iter()
                    .any(|reading| reading.matches_number(stored))
            })
    }

    fn offer(&mut self, hit: TextSearchHit, pooled: Pooled) -> bool {
        let written = self.carries_written(&hit);
        if written {
            self.pool.push(0, hit, pooled);
        } else {
            self.guesses.push((hit, pooled));
        }
        written
    }
}

fn inside_house(pool: &Pool, numbered: bool) -> bool {
    pool.candidates.iter().any(|candidate| {
        !candidate.hit.placement.is_outside()
            && Precision::of(&candidate.hit, numbered) == Precision::Exact
            && candidate.hit.matched.street == Some(PartMatch::Matched)
    })
}

impl TextSearcher {
    fn judge_japanese(
        &self,
        stated: &StatedPlaces,
        mut hit: TextSearchHit,
        request: &Request,
    ) -> Result<TextSearchHit> {
        let verdict = self.judging().placer().judge(stated, &hit, request)?;
        hit.placement = verdict.placement;
        hit.matched.region = verdict.region.map(|stand| Stand::part(Some(stand)));
        if let Some(town) = verdict.town {
            hit.matched.locality = Some(Stand::part(Some(town)));
        }
        Ok(hit)
    }

    pub(super) fn japanese_listing(
        &self,
        source: &JapaneseListing<'_, '_>,
        pool: &mut Pool,
    ) -> Result<JapaneseListed> {
        let JapaneseListing {
            query,
            filters,
            request,
            ..
        } = *source;
        let Some(stated) = source.scope() else {
            return Ok(JapaneseListed::default());
        };
        let japan = CountryCode::parse("JP");
        let judging = self.judging();
        let placer = judging.placer();
        let japanese = |hit: &TextSearchHit| {
            hit.features
                .country
                .is_none_or(|country| Some(country) == japan)
        };
        let judge = |hit: TextSearchHit| self.judge_japanese(stated, hit, request);
        let scope = self.reach(stated, request)?.inputs;
        let mut inside_house = inside_house(pool, source.numbered());
        let mut found = false;
        let mut held = false;
        let mut stand_in = None;
        let mut listings = HashSet::<(Vec<String>, String)>::new();
        let readings = self.listing().readings_as_stored(query);
        let mut offers = Offers {
            written: readings
                .iter()
                .filter(|reading| !reading.partial)
                .cloned()
                .collect(),
            pool,
            guesses: Vec::new(),
        };
        for reading in readings.iter().take(MAX_RETRIES) {
            if reading.partial && (inside_house || held) {
                break;
            }
            if !listings.insert((reading.streets.clone(), reading.number().to_owned())) {
                continue;
            }
            let Some(listed) = self
                .listing()
                .list_street(reading, false, filters, &scope, request)?
            else {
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
                    offers.offer(hit, Pooled::Outside);
                } else {
                    inside.push(hit);
                }
            }
            if let Some(hit) = reading.unique_confirmed(inside) {
                inside_house = true;
                found = offers.offer(hit, Pooled::Answer { confirmed: true });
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
            offers.offer(hit, pooled);
        }
        if !number_reading::written_as_house(query) {
            let inside = |hit: &TextSearchHit| -> Result<bool> {
                Ok(japanese(hit) && !placer.judge(stated, hit, request)?.placement.is_outside())
            };
            if let Some(hit) = self.listing().parcel_answer(
                query,
                held || inside_house,
                filters,
                &scope,
                request,
                inside,
            )? {
                found |= offers.offer(judge(hit)?, Pooled::Answer { confirmed: true });
            }
        }
        Ok(JapaneseListed {
            found,
            guesses: offers.guesses,
        })
    }

    pub(super) fn japanese_places(
        &self,
        source: &JapaneseListing<'_, '_>,
        listed: JapaneseListed,
        pool: &mut Pool,
    ) -> Result<()> {
        for (hit, pooled) in listed.guesses {
            pool.push(0, hit, pooled);
        }
        let Some(stated) = source.scope() else {
            return Ok(());
        };
        if listed.found || source.filters.layer.is_some() || inside_house(pool, source.numbered()) {
            return Ok(());
        }
        for hit in self.japanese_stand_ins(source.query)? {
            let hit = self.judge_japanese(stated, hit, source.request)?;
            if !hit.placement.is_outside() && source.filters.admit(&hit) {
                pool.push(0, hit, Pooled::Answer { confirmed: false });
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
            let spellings = numbered_area::respellings(name);
            for id in std::iter::once(name)
                .chain(spellings.iter().map(String::as_str))
                .flat_map(|form| self.place_table.exact(form))
            {
                let entry = self.place_table.entry(id)?;
                let found = match entry.tier {
                    Some(PlaceLayer::Neighbourhood) => &mut areas,
                    Some(PlaceLayer::Locality) => &mut towns,
                    _ => continue,
                };
                if let Some(row) = entry.row
                    && !found.contains(&row)
                    && reach::country_of(&self.pack, row)? == japan
                {
                    found.push(row);
                }
            }
        }
        areas
            .into_iter()
            .chain(towns)
            .map(|row| self.listing().listed_hit(row, japan))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{ObjectType, PlaceLayer};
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

    static BLOCKS: LazyLock<TempDir> = LazyLock::new(|| {
        corpus("search-japanese-blocks", |writer| {
            let [japan, _] = countries(
                writer,
                [
                    ("JP", "日本", 19821, [139.69, 35.68]),
                    ("BR", "Brasil", 19822, [-47.9, -15.8]),
                ],
            );
            let kagoshima = boundary(
                writer,
                PlaceLayer::Region,
                "鹿児島県",
                19823,
                [130.55, 31.56],
                chain(&[(PlaceLayer::Country, japan)]),
            );
            let izumi = boundary(
                writer,
                PlaceLayer::Locality,
                "出水市",
                19824,
                IZUMI,
                chain(&[
                    (PlaceLayer::Country, japan),
                    (PlaceLayer::Region, kagoshima),
                ]),
            );
            let mut house = address_record(
                "osm:node:19825",
                "13-16",
                "昭和町５丁目",
                Some("出水市"),
                None,
            );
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
            for at in 0..64 {
                let house = address_record(
                    &format!("osm:node:{}", 19_900 + at),
                    "13",
                    &format!("Rua {at} 16"),
                    Some("Lagoa"),
                    None,
                );
                write_located(
                    writer,
                    house,
                    [-47.9 + f64::from(at) * 0.01, -15.8],
                    chain(&[]),
                );
            }
        })
    });

    #[test]
    fn a_fielded_address_lists_the_written_block_before_open_search() {
        let searcher = TextSearcher::open(&*BLOCKS).expect("searcher");
        let request = Request::new(Budget {
            searches: 1,
            ..Budget::DEFAULT
        });
        let row = address_options("出水市昭和町5-13-16", 1);
        let found = searcher
            .geocode_address_within(&row, None, None, &request)
            .expect("fielded");
        assert_eq!(
            found.as_ref().map(|found| found.hit.record.id.as_str()),
            Some("osm:node:19825")
        );
    }

    #[test]
    fn a_written_street_and_number_is_listed_before_the_open_search_spends_the_request() {
        let searcher = TextSearcher::open(&*BLOCKS).expect("searcher");
        for searches in [1, 2, 3, MAX_SEARCHES] {
            for query in [
                "鹿児島県出水市昭和町5-13-16",
                "出水市昭和町5-13-16",
                "昭和町5-13-16",
            ] {
                let budget = Budget {
                    searches,
                    walked: MAX_WALKED,
                    ..Budget::DEFAULT
                };
                let request = Request::new(budget);
                let hits = searcher
                    .search_within(&TextSearchOptions::new(query, 5), &request)
                    .expect("search");
                assert_eq!(
                    hits.first().map(|hit| hit.record.id.as_str()),
                    Some("osm:node:19825"),
                    "{query} {searches}: {:?}",
                    hit_ids(&hits)
                );
            }
        }
    }

    fn block_town(name: &str, guessed: bool) -> TempDir {
        corpus(name, |writer| {
            let [japan, _] = countries(
                writer,
                [
                    ("JP", "日本", 19841, [139.69, 35.68]),
                    ("KR", "한국", 19842, [127.0, 37.5]),
                ],
            );
            let region = boundary(
                writer,
                PlaceLayer::Region,
                "鹿児島県",
                19843,
                [130.55, 31.56],
                chain(&[(PlaceLayer::Country, japan)]),
            );
            let at = [130.40, 32.10];
            let town = place(
                writer,
                PlaceLayer::Locality,
                "雲水市",
                ObjectType::Node,
                19844,
                at,
                chain(&[(PlaceLayer::Country, japan), (PlaceLayer::Region, region)]),
            );
            let inside = chain(&[
                (PlaceLayer::Country, japan),
                (PlaceLayer::Region, region),
                (PlaceLayer::Locality, town),
            ]);
            if guessed {
                for (id, street, number) in [(19860, "西野", "85"), (19861, "西野字田井", "82")]
                {
                    let mut record = address_record(
                        &format!("osm:node:{id}"),
                        number,
                        street,
                        Some("雲水市"),
                        None,
                    );
                    record.address.region = Some("鹿児島県".to_owned());
                    write_located(writer, record, at, inside.clone());
                }
                let mut guess =
                    address_record("osm:node:19845", "10", "笹原三丁目", Some("雲水市"), None);
                guess.address.region = Some("鹿児島県".to_owned());
                write_located(writer, guess, [at[0] + 0.003, at[1]], inside.clone());
            }
            let mut exact = address_record("osm:node:19846", "10-1", "", Some("雲水市"), None);
            exact.address.street = None;
            exact.address.areas = vec!["笹原三丁目".to_owned()];
            write_located(writer, exact, [at[0] + 0.001, at[1]], inside);
        })
    }

    static GUESSED: LazyLock<TempDir> =
        LazyLock::new(|| block_town("search-japanese-guessed", true));
    static UNGUESSED: LazyLock<TempDir> =
        LazyLock::new(|| block_town("search-japanese-unguessed", false));

    #[test]
    fn a_numbered_neighbourhood_keeps_its_name_across_numeral_forms() {
        let dir = corpus("numbered-neighbourhood", |writer| {
            let at = [130.40, 32.10];
            let [japan] = countries(writer, [("JP", "日本", 19850, at)]);
            let town = place(
                writer,
                PlaceLayer::Locality,
                "雲水市",
                ObjectType::Node,
                19851,
                at,
                chain(&[(PlaceLayer::Country, japan)]),
            );
            let inside = chain(&[(PlaceLayer::Country, japan), (PlaceLayer::Locality, town)]);
            place(
                writer,
                PlaceLayer::Neighbourhood,
                "花町一丁目",
                ObjectType::Node,
                19852,
                at,
                inside.clone(),
            );
            write_located(
                writer,
                address_record("osm:node:19853", "10", "新川", Some("雲水市"), None),
                at,
                inside,
            );
        });
        let searcher = TextSearcher::open(&dir).expect("searcher");
        let hits = searcher
            .japanese_stand_ins("雲水市花町1丁目1234番1")
            .expect("places");
        assert_eq!(
            hits.first().map(|h| h.record.id.as_str()),
            Some("osm:node:19852")
        );
    }

    #[test]
    fn a_neighbour_on_the_named_small_area_precedes_one_on_the_parent() {
        let searcher = TextSearcher::open(&*GUESSED).expect("searcher");
        for prefix in ["雲水市", "鹿児島県雲水市"] {
            for number in [80, 81, 83, 84] {
                let query = format!("{prefix}西野字田井{number}");
                let hits = top_ids_limited(&searcher, &query, 1);
                assert_eq!(hits, ["osm:node:19861"], "{query}");
            }
        }
    }

    #[test]
    fn written_block_and_house_survive_numeral_and_prefecture_variants() {
        let searcher = TextSearcher::open(&*GUESSED).expect("searcher");
        for prefecture in ["", "鹿児島県"] {
            for block in ["三丁目", "3丁目"] {
                for suffix in ["10番", "10番地"] {
                    let query = format!("{prefecture}雲水市笹原{block}{suffix}");
                    let hits = top_ids_limited(&searcher, &query, 5);
                    assert_eq!(
                        hits.first().map(String::as_str),
                        Some("osm:node:19845"),
                        "{query} {hits:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_listed_guess_never_stops_the_search_for_the_written_number() {
        let searches = |dir: &TempDir, query: &str| {
            let searcher = TextSearcher::open(dir).expect("searcher");
            TEXT_SEARCHES.with(|searches| searches.set(0));
            let hits = searcher
                .search(&TextSearchOptions::new(query, 5))
                .expect("search");
            let ids = hits
                .iter()
                .map(|hit| hit.record.id.clone())
                .collect::<Vec<_>>();
            (TEXT_SEARCHES.with(Cell::get), ids)
        };
        for query in ["雲水市笹原3-10-1", "鹿児島県雲水市笹原3-10-1"] {
            let (guessed, hits) = searches(&GUESSED, query);
            let (unguessed, _) = searches(&UNGUESSED, query);
            assert_eq!(guessed, unguessed, "{query}: {hits:?}");
            assert_eq!(
                hits.first().map(String::as_str),
                Some("osm:node:19846"),
                "{query}"
            );
        }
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
