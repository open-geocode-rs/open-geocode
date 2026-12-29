use super::*;

pub const MAX_SEARCHES: usize = 16;
pub const MAX_WALKED: u64 = 350_000;
pub const MAX_READS: u64 = 65_536;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    pub searches: usize,
    pub walked: u64,
    pub reads: u64,
}

impl Budget {
    pub const DEFAULT: Self = Self {
        searches: MAX_SEARCHES,
        walked: MAX_WALKED,
        reads: MAX_READS,
    };

    pub const UNLIMITED: Self = Self {
        searches: usize::MAX,
        walked: u64::MAX,
        reads: u64::MAX,
    };
}

impl Default for Budget {
    fn default() -> Self {
        Self::DEFAULT
    }
}

#[derive(Clone)]
pub struct Request {
    #[cfg(test)]
    pub(super) judge_delay: Cell<Option<std::time::Duration>>,
    budget: Budget,
    searches: Rc<Cell<usize>>,
    walked: Rc<Cell<u64>>,
    reads_from: u64,
    pub(super) known: Rc<Known>,
}

#[derive(Default)]
pub(super) struct Known {
    pub(super) areas: RefCell<HashMap<RowIndex, Rc<RecordAreas>>>,
    pub(super) regions: RefCell<HashMap<RowIndex, Rc<[RowIndex]>>>,
    pub(super) chains: RefCell<HashMap<u32, Rc<Chain>>>,
    pub(super) homes: RefCell<HashMap<String, Rc<[RowIndex]>>>,
    pub(super) details: RefCell<HashMap<Vec<RowIndex>, bool>>,
    pub(super) readings: RefCell<HashMap<(bool, String), Rc<Readings>>>,
}

impl fmt::Debug for Request {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Request")
            .field("budget", &self.budget)
            .field("walked", &self.walked)
            .finish_non_exhaustive()
    }
}

impl Request {
    pub(super) fn new(budget: Budget) -> Self {
        Self {
            #[cfg(test)]
            judge_delay: Cell::default(),
            budget,
            searches: Rc::default(),
            walked: Rc::default(),
            reads_from: crate::pack::record_store::reads(),
            known: Rc::default(),
        }
    }

    pub(crate) fn for_a_lookup(&self) -> Self {
        Self {
            #[cfg(test)]
            judge_delay: self.judge_delay.clone(),
            known: Rc::clone(&self.known),
            ..Self::new(self.budget)
        }
    }

    pub(super) fn begin_pipeline(&self) {
        self.searches.set(0);
    }

    pub(super) fn allows_search(&self) -> bool {
        let searches = self.searches.get();
        if searches > 0 && (searches >= self.budget.searches || self.spent()) {
            return false;
        }
        self.searches.set(searches + 1);
        true
    }

    pub(super) fn walk(&self, documents: usize) {
        let documents = u64::try_from(documents).unwrap_or(u64::MAX);
        self.walked.set(self.walked.get().saturating_add(documents));
    }

    pub(super) fn spent(&self) -> bool {
        self.walked.get() >= self.budget.walked || self.read() >= self.budget.reads
    }

    pub(super) fn read_limit(&self) -> u64 {
        self.reads_from.saturating_add(self.budget.reads)
    }

    pub(crate) fn read(&self) -> u64 {
        crate::pack::record_store::reads().wrapping_sub(self.reads_from)
    }

    pub(super) fn room(&self) -> usize {
        usize::try_from(self.budget.walked.saturating_sub(self.walked.get())).unwrap_or(usize::MAX)
    }

    #[cfg(test)]
    pub(super) fn walked(&self) -> u64 {
        self.walked.get()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::LazyLock;
    use std::time::Duration;

    use super::*;
    use tantivy::query::{EnableScoring, Query};

    use crate::record::PlaceLayer::Region;
    use crate::search::bounded::Scope;
    use crate::search::placement::{Area, Tier};
    use crate::search::test_corpus::{
        address_options, address_record, chain, corpus, located, place, street_at, write_located,
    };
    use crate::test_support::TempDir;

    const STREET_HOUSES: usize = 40_000;

    static WORK: LazyLock<TempDir> = LazyLock::new(|| {
        corpus("search-request-work", |writer| {
            for at in 0..STREET_HOUSES {
                let record = address_record(
                    &format!("osm:node:{}", 30_000 + at),
                    &(at + 1).to_string(),
                    "Main Street",
                    Some(["Springfield", "Ogdenville"][at % 2]),
                    None,
                );
                let lon = -79.0 + (at % 100) as f64 * 0.05;
                let lat = 30.0 + (at / 100) as f64 * 0.05;
                writer
                    .add(&located(record, [lon, lat]).into(), None)
                    .expect("house");
            }
            for (id, number, street) in [
                ("osm:node:12", "12", "Elm Street"),
                ("osm:node:14", "14", "Elm Street"),
            ] {
                let record = address_record(id, number, street, Some("Shelbyville"), None);
                writer
                    .add(&located(record, [-80.0, 44.0]).into(), None)
                    .expect("house");
            }
            let mut street = street_at("osm:way:31", "Elm Street", [-80.0, 44.0]);
            street.locality = Some("Shelbyville".to_string());
            writer.add(&street.into(), None).expect("street");
        })
    });

    fn searcher() -> TextSearcher {
        TextSearcher::open(&*WORK)
            .expect("searcher")
            .without_structured()
    }

    fn ids(hits: &[TextSearchHit]) -> Vec<&str> {
        hits.iter().map(|hit| hit.record.id.as_str()).collect()
    }

    #[test]
    fn a_search_stops_walking_at_the_request_document_budget() {
        let searcher = searcher();
        for query in [
            "Main Street, Springfield",
            "Main Street",
            "77777 Main Street, Springfield",
        ] {
            let request = Request::new(Budget {
                searches: MAX_SEARCHES,
                walked: 10_000,
                ..Budget::DEFAULT
            });
            searcher
                .search_within(&TextSearchOptions::new(query, 5), &request)
                .expect("search");
            assert!(
                request.walked() <= 10_000 + 4_096,
                "{query} walked {}",
                request.walked()
            );
            let row = Request::new(Budget {
                searches: MAX_SEARCHES,
                walked: 10_000,
                ..Budget::DEFAULT
            });
            searcher
                .geocode_address_within(&address_options(query, 5), None, None, &row)
                .expect("row");
            assert!(
                row.walked() <= 10_000 + 4_096,
                "row {query} walked {}",
                row.walked()
            );
        }
        let unbounded = Request::new(Budget::UNLIMITED);
        searcher
            .search_within(
                &TextSearchOptions::new("Main Street, Springfield", 5),
                &unbounded,
            )
            .expect("search");
        assert!(
            unbounded.walked() > 10_000 + 4_096,
            "{}",
            unbounded.walked()
        );
    }

    const OUTSIDE_HOUSES: usize = 20_000;

    static SCATTERED: LazyLock<TempDir> = LazyLock::new(|| {
        corpus("search-request-scattered", |writer| {
            let alda = place(
                writer,
                Region,
                "Alda",
                ObjectType::Relation,
                29501,
                [10.0, 50.0],
                None,
            );
            let brava = place(
                writer,
                Region,
                "Brava",
                ObjectType::Relation,
                29502,
                [10.3, 50.0],
                None,
            );
            for at in 0..OUTSIDE_HOUSES + 2 {
                let (lon, region) = if at % (OUTSIDE_HOUSES / 2 + 1) == 0 {
                    (10.0, alda)
                } else {
                    (10.3, brava)
                };
                write_located(
                    writer,
                    address_record(
                        &format!("osm:node:{}", 29_600 + at),
                        "7",
                        &format!("Oak Lane {at}"),
                        None,
                        None,
                    ),
                    [lon, 50.0],
                    chain(&[(Region, region)]),
                );
            }
            writer.set_context_names(
                [(alda, "Alda"), (brava, "Brava")]
                    .into_iter()
                    .map(|(id, name)| (id, vec![name.to_string()]))
                    .collect(),
            );
        })
    });

    #[test]
    fn a_filter_charges_the_documents_it_steps_over_and_stops_at_the_budget() {
        let searcher = TextSearcher::open(&*SCATTERED)
            .expect("searcher")
            .without_structured();
        let table = &searcher.place_table;
        let alda = (0..u32::try_from(table.len()).expect("table size"))
            .filter_map(|id| table.entry(id).expect("entry").row)
            .find(|&row| {
                searcher
                    .pack
                    .record_summary(row)
                    .is_ok_and(|record| record.name == "Alda")
            })
            .expect("Alda");
        let number = || exact_term(searcher.fields.street_text, "oak");
        let in_alda = Scope::new(
            Arc::clone(&searcher.pack),
            Arc::clone(&searcher.place_table),
            vec![vec![Area {
                id: alda,
                tier: Tier::Region,
                point: false,
            }]],
        )
        .wrap(number(), Arc::clone(&searcher.columns));
        let near_alda = Box::new(searcher.queries().bounded(
            number(),
            &[BoundingBox {
                min_lon: 9.99,
                min_lat: 49.99,
                max_lon: 10.01,
                max_lat: 50.01,
            }],
        ));
        let tantivy = searcher.reader.searcher();
        for (filter, query) in [("scope", in_alda), ("box", near_alda as Box<dyn Query>)] {
            let weight = query
                .weight(EnableScoring::disabled_from_searcher(&tantivy))
                .expect("weight");
            let request = Request::new(Budget {
                searches: MAX_SEARCHES,
                walked: 2_000,
                ..Budget::DEFAULT
            });
            let mut found = 0;
            top::walk(&tantivy, weight.as_ref(), None, &request, |_, _| {
                found += 1;
                Ok(())
            })
            .expect("walk");
            assert!(
                request.spent() && request.walked() <= 2_000 + 4_096,
                "{filter} found {found} and charged {}",
                request.walked()
            );
        }
    }

    #[test]
    fn a_lookup_finds_as_much_after_a_costly_one_as_it_finds_alone() {
        use crate::record::{AddressComponents, PlaceLayer, PoiRecord};
        use crate::search::test_corpus::{SCOPES, poi};

        let dir = corpus("search-request-lookups", |writer| {
            for (at, town) in ["Springfield", "Shelbyville"].into_iter().enumerate() {
                let lon = at as f64;
                let id = 100 * i64::try_from(at + 1).expect("id");
                let city = ObjectType::Relation;
                place(
                    writer,
                    PlaceLayer::Locality,
                    town,
                    city,
                    id,
                    [lon, 0.0],
                    None,
                );
                for (step, name) in ["Harbor Tower", "Tower Books", "Ox"]
                    .into_iter()
                    .enumerate()
                {
                    let step = i64::try_from(step + 1).expect("id");
                    let shop = PoiRecord {
                        address: Some(AddressComponents {
                            locality: Some(town.to_string()),
                            ..crate::http::test_records::address("10", "Elm Street")
                        }),
                        ..poi(id + step, name, "shop:books", [lon, 0.001 * step as f64])
                    };
                    writer.add(&shop.into(), None).expect("shop");
                }
                let house = address_record(
                    &format!("osm:node:{}", id + 9),
                    "10",
                    "Elm Street",
                    Some(town),
                    None,
                );
                writer
                    .add(&located(house, [lon, 0.0]).into(), None)
                    .expect("house");
            }
        });
        let mut found = std::collections::BTreeMap::<_, usize>::new();
        let (own, areas) = (&*dir, &**SCOPES);
        for (path, text) in [
            (own, "ox"),
            (own, "tow"),
            (own, "harbor tower"),
            (own, "tower books springfield"),
            (own, "tower books, shelbyville"),
            (own, "10 elm street spring"),
            (areas, "lindon"),
            (areas, "lindon belgium"),
            (areas, "belgium"),
        ] {
            let addresses = TextSearcher::open(path)
                .expect("searcher")
                .without_structured();
            let places = addresses.places();
            for (kind, searcher) in [("addresses", &addresses), ("places", &places)] {
                let options = TextSearchOptions {
                    focus: Some([0.0, 0.0]),
                    ..TextSearchOptions::new(text, 5)
                };
                let answers = |request: &Request| {
                    let typed = searcher
                        .typed_places(text, &[], request)
                        .expect("typed places");
                    let listed = searcher
                        .place_only(&options, true, request)
                        .expect("listed");
                    let own = searcher.search(&options).expect("search");
                    let named = own
                        .iter()
                        .filter(|hit| {
                            searcher
                                .matches_poi_name(hit, text, request)
                                .expect("a name")
                        })
                        .cloned()
                        .collect::<Vec<_>>();
                    let ranked = crate::search::rank_places(
                        searcher,
                        &options,
                        own,
                        &crate::search::Caller::default(),
                        true,
                        request,
                    );
                    [
                        ("completed", searcher.autocomplete(&options, &typed)),
                        (
                            "places alone",
                            Ok(listed.map_or_else(Vec::new, |found| found.0)),
                        ),
                        ("in the area", searcher.place_in_area(&options, request)),
                        ("short names", searcher.short_named(&options, request)),
                        (
                            "with a town",
                            searcher.qualified_pois(
                                &options,
                                crate::search::PoiNames::Whole,
                                request,
                            ),
                        ),
                        ("by name", Ok(named)),
                        ("ranked", ranked),
                    ]
                    .map(|(lookup, hits)| (lookup, ids(&hits.expect(lookup)).join(" ")))
                };
                let spent = Request::new(Budget::DEFAULT);
                spent.walk(usize::MAX);
                spent.begin_pipeline();
                assert!(spent.spent());
                for ((lookup, alone), (_, after)) in answers(&Request::new(Budget::DEFAULT))
                    .into_iter()
                    .zip(answers(&spent))
                {
                    assert_eq!(after, alone, "{lookup} of {text:?} among {kind}");
                    *found.entry(lookup).or_default() += usize::from(!alone.is_empty());
                }
            }
        }
        assert!(found.values().all(|&count| count > 0), "{found:?}");
    }

    #[test]
    fn the_same_query_answers_alike_idle_and_under_load() {
        let searcher = searcher();
        let options = TextSearchOptions::new("12B Elm Street", 3);
        let run = |delay| {
            let request = Request::new(Budget::DEFAULT);
            request.judge_delay.set(delay);
            let hits = searcher.search_at_with(&options, &request).expect("search");
            assert!(request.judge_delay.get().is_none());
            hits
        };
        let idle = run(None);
        let loaded = run(Some(Duration::from_millis(400)));
        assert_eq!(ids(&idle).first(), Some(&"osm:node:12"), "{:?}", ids(&idle));
        assert_eq!(ids(&loaded), ids(&idle));
    }
}
