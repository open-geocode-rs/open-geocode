use super::*;

pub const MAX_SEARCHES: usize = 16;
pub const MAX_WALKED: u64 = 350_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    pub searches: usize,
    pub walked: u64,
}

impl Budget {
    pub const DEFAULT: Self = Self {
        searches: MAX_SEARCHES,
        walked: MAX_WALKED,
    };

    pub const UNLIMITED: Self = Self {
        searches: usize::MAX,
        walked: u64::MAX,
    };
}

impl Default for Budget {
    fn default() -> Self {
        Self::DEFAULT
    }
}

pub(super) struct Request {
    budget: Budget,
    searches: Cell<usize>,
    walked: Cell<u64>,
    pub(super) areas: RefCell<HashMap<RowIndex, Rc<RecordAreas>>>,
    pub(super) settlements: RefCell<HashMap<RowIndex, Rc<[Settlement]>>>,
    pub(super) regions: RefCell<HashMap<RowIndex, Rc<[RowIndex]>>>,
    pub(super) chains: RefCell<HashMap<u32, Rc<Chain>>>,
    pub(super) homes: RefCell<HashMap<String, Rc<[RowIndex]>>>,
}

impl Request {
    pub(super) fn new(budget: Budget) -> Self {
        Self {
            budget,
            searches: Cell::new(0),
            walked: Cell::new(0),
            areas: RefCell::default(),
            settlements: RefCell::default(),
            regions: RefCell::default(),
            chains: RefCell::default(),
            homes: RefCell::default(),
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
        self.walked.get() >= self.budget.walked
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
    use crate::search::test_corpus::{address_options, address_record, corpus, located, street_at};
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

    #[test]
    fn the_same_query_answers_alike_idle_and_under_load() {
        let searcher = searcher();
        let options = TextSearchOptions::new("12B Elm Street", 3);
        let idle = searcher
            .search_at_with(
                &options,
                Depth::Query,
                &Request::new(Budget::DEFAULT),
                |_| Ok(true),
            )
            .expect("idle");
        let loaded = searcher
            .search_at_with(
                &options,
                Depth::Query,
                &Request::new(Budget::DEFAULT),
                |_| {
                    std::thread::sleep(Duration::from_millis(400));
                    Ok(true)
                },
            )
            .expect("loaded");
        assert_eq!(ids(&idle).first(), Some(&"osm:node:12"), "{:?}", ids(&idle));
        assert_eq!(ids(&loaded), ids(&idle));
    }
}
