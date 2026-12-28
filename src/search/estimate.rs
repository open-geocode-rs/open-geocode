use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    sync::Arc,
};

use tantivy::{
    DocAddress, Searcher,
    columnar::StrColumn,
    index::SegmentId,
    query::{BooleanQuery, EnableScoring, Query},
};

use super::{
    AreaWords, Filters, NEIGHBOUR_DOCUMENTS, Pass, QueryPlan, Ranking, Request, SegmentColumns,
    TextSearchHit, TextSearcher,
    rank_window::{document_records, segment_columns},
    road,
    text_search::Reach,
    top,
};
use crate::{
    error::Result,
    feature_properties::Address,
    pack::{self, Point, PointPrecision, RowIndex, Source, Summary},
    record::labels,
    record::{
        AddressComponents, DERIVED_FROM_ADDRESS_RECORDS, InterpolationAddressComponents, Layer,
        PlaceLayer, PoiRecord, Record,
    },
    spatial_index,
    text_index::{base_house_number, street_search_text},
};

pub(super) struct Estimator<'a> {
    pub(super) pack: &'a Arc<pack::Reader>,
    spatial: &'a spatial_index::Reader,
    pub(super) columns: &'a HashMap<SegmentId, SegmentColumns>,
}

impl<'a> super::documents::Documents<'a> {
    pub(super) fn estimator(&self) -> Estimator<'a> {
        Estimator {
            pack: self.pack,
            spatial: self.spatial,
            columns: self.columns,
        }
    }
}

impl TextSearcher {
    #[expect(
        clippy::too_many_arguments,
        reason = "the arguments are separate parts of one query"
    )]
    pub(super) fn place_between_neighbours(
        &self,
        plan: &QueryPlan,
        pass: Pass,
        ranking: &Ranking,
        areas: &AreaWords,
        filters: &Filters<'_>,
        reach: &Reach,
        request: &Request,
    ) -> Result<Option<TextSearchHit>> {
        let Some(number) = plan.house_number.as_ref().map(|number| number.base) else {
            return Ok(None);
        };
        let (lower, higher) =
            self.neighbours(plan, pass, ranking, areas, filters, reach, number, request)?;
        self.documents().estimator().place_between(
            number,
            &lower,
            &higher,
            NEIGHBOUR_STREET_RADIUS_M,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the arguments are separate parts of one query"
    )]
    fn neighbours(
        &self,
        plan: &QueryPlan,
        pass: Pass,
        ranking: &Ranking,
        areas: &AreaWords,
        filters: &Filters<'_>,
        reach: &Reach,
        number: u32,
        request: &Request,
    ) -> Result<(Vec<Neighbour>, Vec<Neighbour>)> {
        let searcher = self.reader.searcher();
        let mut clauses = self.queries().subject_clauses(plan, pass, areas);
        clauses.extend(self.queries().scope_clauses(&Filters::new(
            Some(Layer::Address.as_str()),
            filters.countries,
            None,
        )));
        let mut query: Box<dyn Query> = Box::new(BooleanQuery::new(clauses));
        if !reach.bounds.is_empty() {
            query = Box::new(self.queries().bounded(query, &reach.bounds));
        }
        let query = reach.inputs.wrap(query, Arc::clone(&self.columns));
        let statistics = self.queries().house_statistics(&searcher);
        let weight = query.weight(EnableScoring::enabled_from_statistics_provider(
            &statistics,
            &searcher,
        ))?;
        let mut docs = top::Top::new(NEIGHBOUR_DOCUMENTS);
        top::walk(
            &searcher,
            weight.as_ref(),
            None,
            request,
            |address, score| {
                docs.offer(score, address);
                Ok(())
            },
        )?;
        self.documents().estimator().neighbours_of(
            &searcher,
            docs.into_sorted().into_iter().map(|(_, doc)| doc).collect(),
            ranking,
            number,
            |record_id| reach.inputs.holds_record(record_id),
        )
    }
}

impl Estimator<'_> {
    pub(super) fn place_on_street_line(
        &self,
        record_id: RowIndex,
        record: &mut Summary,
    ) -> Result<()> {
        let Some(point) = record.point else {
            return Ok(());
        };
        let Some([lon, lat]) = self.spatial.point_along_line(record_id, 0.5)? else {
            return Ok(());
        };
        record.point = Some(Point {
            lon,
            lat,
            precision: point.precision,
        });
        Ok(())
    }

    pub(super) fn estimate_house(
        &self,
        record_id: RowIndex,
        number: u32,
        record: &mut Summary,
    ) -> Result<bool> {
        let Some(interpolation) = self.pack.interpolation(record_id)? else {
            return Ok(false);
        };
        let Some(fraction) = interpolation.interpolation.fraction_of(number) else {
            return Ok(false);
        };
        let Some([lon, lat]) = self.spatial.point_along_line(record_id, fraction)? else {
            return Ok(false);
        };
        record.point = Some(Point {
            lon,
            lat,
            precision: PointPrecision::Estimated,
        });
        if let Some(label) = labels::estimated_address_label(number, &interpolation.address) {
            record.label = label;
        }
        if let Some(name) = labels::estimated_address_name(number, &interpolation.address) {
            record.name = name;
        }
        record.address = Address {
            housenumber: Some(number.to_string()),
            ..Address::from(&interpolation.address)
        };
        Ok(true)
    }

    pub(super) fn tiger_estimate(
        &self,
        street: &TextSearchHit,
        ranking: &Ranking,
    ) -> Result<Option<TextSearchHit>> {
        let Some(number) = ranking.house_number else {
            return Ok(None);
        };
        if street.record.layer != Layer::Street.as_str() {
            return Ok(None);
        }
        let written = &ranking.query_words.written;
        let same_street = if ranking.postcode.explicit {
            let number = number.to_string();
            written
                .split_once(' ')
                .filter(|(first, _)| *first == number)
                .map(|(_, street)| street)
                .or_else(|| {
                    written
                        .rsplit_once(' ')
                        .filter(|(_, last)| *last == number)
                        .map(|(street, _)| street)
                })
                .and_then(street_search_text)
                .zip(street_search_text(&street.record.name))
                .is_some_and(|(asked, name)| asked == name)
        } else {
            tiger_street_written(written, number, &street.record.name)
        };
        if !same_street {
            return Ok(None);
        }
        let mut found = None;
        for range in self.pack.tiger_ranges.for_street(street.record_id)? {
            let Some(fraction) = range.fraction(number) else {
                continue;
            };
            let postcode = match range.postcode() {
                Some(postcode) => Some(postcode),
                None => self
                    .pack
                    .tiger_side_zips
                    .postcode(range.side_key(range.side))?,
            };
            let elsewhere = !ranking.postcode.exact.is_empty()
                && postcode
                    .as_ref()
                    .is_some_and(|zip| zip != &ranking.postcode.exact);
            if elsewhere {
                continue;
            }
            if found.replace((range, fraction, postcode)).is_some() {
                return Ok(None);
            }
        }
        let Some((range, fraction, postcode)) = found else {
            return Ok(None);
        };
        let Some([lon, lat]) = self.spatial.point_along_line(street.record_id, fraction)? else {
            return Ok(None);
        };
        let mut hit = street.clone();
        let address = &hit.record.address;
        let locality = self
            .pack
            .street(street.record_id)?
            .and_then(|record| record.locality);
        let region = self
            .pack
            .covering_point([lon, lat], street.record_id)?
            .tier(PlaceLayer::Region)
            .and_then(|id| self.pack.subdivision_code(id))
            .and_then(|iso| iso.strip_prefix("US-"))
            .map(str::to_string);
        let components = InterpolationAddressComponents {
            street: Some(hit.record.name.clone()),
            locality: address.locality.clone().or(locality),
            region: address.region.clone().or(region),
            country: address.country.clone(),
            postcode,
            place: None,
        };
        let record = &mut hit.record;
        record.id = range.id(number);
        record.layer = Layer::Interpolation.as_str().into();
        record.name = labels::estimated_address_name(number, &components)
            .unwrap_or_else(|| format!("{number} {}", street.record.name));
        record.label = labels::estimated_address_label(number, &components)
            .unwrap_or_else(|| record.name.clone());
        record.address = Address {
            housenumber: Some(number.to_string()),
            ..Address::from(&components)
        };
        record.point = Some(Point {
            lon,
            lat,
            precision: PointPrecision::Estimated,
        });
        record.source = Source {
            dataset: crate::tiger::DATASET.into(),
            object_type: None,
            object_id: None,
            derived_from: None,
            record_count: None,
        };
        hit.signals.house_level = true;
        Ok(Some(hit))
    }

    pub(super) fn place_between(
        &self,
        number: u32,
        lower: &[Neighbour],
        higher: &[Neighbour],
        setback_m: f64,
    ) -> Result<Option<TextSearchHit>> {
        if lower.is_empty() {
            return Ok(None);
        }
        let parity = |neighbour: &Neighbour| neighbour.number % 2 == number % 2;
        let mut pairs = lower
            .iter()
            .flat_map(|low| higher.iter().map(move |high| (low, high)))
            .filter(|(low, high)| {
                low.street == high.street
                    || road::same_road_near(
                        &low.street,
                        low.point,
                        &high.street,
                        high.point,
                        road::ROAD_LINK_M,
                    )
            })
            .collect::<Vec<_>>();
        pairs.sort_by_key(|(low, high)| {
            (
                !(parity(low) && parity(high)),
                std::cmp::Reverse(low.postcode_agreement.min(high.postcode_agreement)),
                high.number - low.number,
            )
        });
        let mut on_street = HashMap::new();
        for (low, high) in pairs {
            let mut neighbours_on_street = true;
            for neighbour in [low, high] {
                let on = match on_street.entry(neighbour.record_id) {
                    Entry::Occupied(entry) => *entry.get(),
                    Entry::Vacant(entry) => *entry.insert(self.on_road(
                        neighbour.point,
                        &neighbour.street,
                        setback_m,
                    )?),
                };
                neighbours_on_street &= on;
            }
            if !neighbours_on_street {
                continue;
            }
            let fraction = f64::from(number - low.number) / f64::from(high.number - low.number);
            let point = [
                low.point[0] + fraction * (high.point[0] - low.point[0]),
                low.point[1] + fraction * (high.point[1] - low.point[1]),
            ];
            if self.on_road(point, &low.street, setback_m)? {
                return Ok(Some(self.neighbour_estimate(number, low, high, point)?));
            }
        }
        Ok(None)
    }

    pub(super) fn neighbours_of(
        &self,
        searcher: &Searcher,
        docs: Vec<DocAddress>,
        ranking: &Ranking,
        number: u32,
        inside: impl Fn(RowIndex) -> bool,
    ) -> Result<(Vec<Neighbour>, Vec<Neighbour>)> {
        let mut lower = Vec::new();
        let mut higher = Vec::new();
        for doc in docs {
            let columns = segment_columns(self.columns, searcher, doc.segment_ord)?;
            let postcodes = |column: &Option<StrColumn>| -> Result<Vec<String>> {
                let Some(column) = column else {
                    return Ok(Vec::new());
                };
                let mut postcodes = Vec::new();
                for ord in column.term_ords(doc.doc_id) {
                    let mut postcode = String::new();
                    if column.ord_to_str(ord, &mut postcode)? {
                        postcodes.push(postcode);
                    }
                }
                Ok(postcodes)
            };
            let postcode_agreement = ranking.postcode.rank_of(
                &postcodes(&columns.rank_postcode)?,
                postcodes(&columns.area_postcode)?
                    .first()
                    .map(String::as_str),
            );
            let mut consider = |record_id: RowIndex, stated: &str| {
                if !inside(record_id) {
                    return;
                }
                if let Some(base) = base_house_number(stated) {
                    let side = if base <= number {
                        &mut lower
                    } else {
                        &mut higher
                    };
                    side.push((base, record_id, postcode_agreement));
                }
            };
            let (first, count) = document_records(self.columns, searcher, doc)?;
            match self.pack.records().record(first)? {
                Record::Address(_) => {
                    self.pack
                        .records()
                        .address_numbers(first, count, |record_id, stated, _| {
                            consider(record_id, stated);
                            Ok(())
                        })?;
                }
                Record::Poi(PoiRecord {
                    address: Some(address),
                    ..
                }) => consider(first, &address.number),
                _ => {}
            }
        }
        lower.sort_by_key(|&(base, record_id, _)| (std::cmp::Reverse(base), record_id));
        higher.sort_by_key(|&(base, record_id, _)| (base, record_id));
        let found = |candidates: Vec<(u32, RowIndex, u8)>| -> Result<Vec<Neighbour>> {
            let mut neighbours = Vec::new();
            for (number, record_id, postcode_agreement) in
                candidates.into_iter().take(NEIGHBOUR_CANDIDATES)
            {
                neighbours.extend(self.neighbour(record_id, number, postcode_agreement)?);
            }
            Ok(neighbours)
        };
        Ok((found(lower)?, found(higher)?))
    }

    fn neighbour(
        &self,
        record_id: RowIndex,
        number: u32,
        postcode_agreement: u8,
    ) -> Result<Option<Neighbour>> {
        let address = match self.pack.records().record(record_id)? {
            Record::Address(record) => record.address,
            Record::Poi(PoiRecord {
                address: Some(address),
                ..
            }) => address,
            _ => return Ok(None),
        };
        let Some(street) = address
            .street
            .as_deref()
            .or(address.place.as_deref())
            .and_then(street_search_text)
        else {
            return Ok(None);
        };
        let (_, lon, lat) = self.pack.records().point(record_id)?;
        Ok(Some(Neighbour {
            record_id,
            number,
            point: [lon, lat],
            street,
            address,
            postcode_agreement,
        }))
    }

    pub(super) fn on_named_street(&self, at: [f64; 2], street: &str) -> Result<bool> {
        self.street_near(at, NEIGHBOUR_STREET_RADIUS_M, |name| {
            street_search_text(name).as_deref() == Some(street)
        })
    }

    fn on_road(&self, at: [f64; 2], street: &str, within_m: f64) -> Result<bool> {
        let Some(road) = road::RoadName::of(street) else {
            return Ok(false);
        };
        self.street_near(at, within_m, |name| {
            road::RoadName::of(name).is_some_and(|other| other.same_road(&road))
        })
    }

    fn street_near(
        &self,
        [lon, lat]: [f64; 2],
        within_m: f64,
        named: impl Fn(&str) -> bool,
    ) -> Result<bool> {
        let mut seen = HashSet::new();
        for candidate in self
            .spatial
            .segment_candidates(lon, lat, Layer::Street, within_m, 0)?
        {
            if seen.insert(candidate.record_id)
                && named(&self.pack.records().summary(candidate.record_id)?.name)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn neighbour_estimate(
        &self,
        number: u32,
        low: &Neighbour,
        high: &Neighbour,
        [lon, lat]: [f64; 2],
    ) -> Result<TextSearchHit> {
        let nearer = if number - low.number <= high.number - number {
            low
        } else {
            high
        };
        let address = AddressComponents {
            number: number.to_string(),
            unit: None,
            postcode: low
                .address
                .postcode
                .clone()
                .filter(|_| low.address.postcode == high.address.postcode),
            ..nearer.address.clone()
        };
        let id = |neighbour: &Neighbour| -> Result<String> {
            Ok(self.pack.records().summary(neighbour.record_id)?.id)
        };
        Ok(TextSearchHit::of_record(
            nearer.record_id,
            Summary {
                id: labels::estimated_address_id(number, &id(low)?, &id(high)?),
                layer: Layer::Address.as_str().to_string(),
                name: labels::address_name(&address),
                label: labels::address_label(&address),
                address: Address::from(&address),
                category: None,
                road_class: None,
                brand: None,
                contact: None,
                opening_hours: None,
                cuisine: Vec::new(),
                bbox: None,
                timezone: None,
                street_postcode: None,
                access: Vec::new(),
                building: None,
                point: Some(Point {
                    lon,
                    lat,
                    precision: PointPrecision::Estimated,
                }),
                source: Source {
                    dataset: "osm".to_string(),
                    object_type: None,
                    object_id: None,
                    derived_from: Some(DERIVED_FROM_ADDRESS_RECORDS.to_string()),
                    record_count: Some(2),
                },
            },
        ))
    }
}

const NEIGHBOUR_CANDIDATES: usize = 4;

pub(super) const NEIGHBOUR_STREET_RADIUS_M: f64 = 100.0;

#[derive(Debug)]
pub(super) struct Neighbour {
    record_id: RowIndex,
    pub(super) number: u32,
    point: [f64; 2],
    street: String,
    pub(super) address: AddressComponents,
    postcode_agreement: u8,
}

fn tiger_street_written(query: &str, number: u32, street: &str) -> bool {
    let mut words = query.split_whitespace();
    if !words.any(|word| word.parse::<u32>() == Ok(number)) {
        return false;
    }
    let mut name = String::new();
    let max = street.split_whitespace().count() + 2;
    words.take(max).any(|word| {
        if !name.is_empty() {
            name.push(' ');
        }
        name.push_str(word);
        road::same_road(&name, street)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feature_properties::PartMatch;
    use crate::search::{
        AddressGeocodeOptions, TextAutocompleteOptions, TextSearchOptions, suggest_text,
        test_corpus::*,
    };

    #[test]
    fn stated_numbers_rank_before_range_estimates_before_streets() {
        let searcher = TextSearcher::open(&*NUMBERS).expect("searcher");

        assert_eq!(
            top_ids(&searcher, "10 Wellesley Street"),
            vec!["osm:node:610", "osm:way:620:interp:2-98"],
            "the stated number first, then the range that contains it"
        );

        let hits = searcher
            .search(&TextSearchOptions::new("50 Wellesley Street", 5))
            .expect("search");
        assert_eq!(
            hits.len(),
            1,
            "the street does not answer a number a range has"
        );
        let estimate = &hits[0].record;
        assert_eq!(estimate.label, "50 Wellesley Street");
        let point = estimate.point.expect("point");
        assert_eq!(point.precision, PointPrecision::Estimated);
        assert!((point.lat - 43.0005).abs() < 1e-6, "{point:?}");
        assert!((point.lon + 79.0).abs() < 1e-6, "{point:?}");

        assert_eq!(
            top_ids(&searcher, "51 Wellesley Street"),
            vec!["osm:way:630"]
        );
    }

    #[test]
    fn a_missing_number_is_placed_between_its_stated_neighbours() {
        let searcher = TextSearcher::open(&*NUMBERS).expect("searcher");
        let top = |query: &str| {
            searcher
                .search(&TextSearchOptions::new(query, 5))
                .expect("search")
                .into_iter()
                .next()
                .expect("a hit")
                .record
        };

        let estimate = top("14 Bayview Ave");
        assert_eq!(estimate.layer, "address");
        assert_eq!(estimate.label, "14 Bayview Avenue");
        assert_eq!(estimate.id, "derived:estimate:14:osm:node:710:osm:node:711");
        let point = estimate.point.expect("point");
        assert_eq!(point.precision, PointPrecision::Estimated);
        assert!((point.lat - 46.0014).abs() < 1e-9, "{point:?}");
        assert!((point.lon + 79.0002).abs() < 1e-9, "{point:?}");
        assert_eq!(
            geocode(&searcher, "14 Bayview Avenue", None, None).as_deref(),
            Some("derived:estimate:14:osm:node:710:osm:node:711")
        );
        let in_france = searcher
            .search(&TextSearchOptions {
                countries: vec!["FR".to_string()],
                ..TextSearchOptions::new("14 Bayview Ave", 5)
            })
            .expect("search");
        assert!(in_france.is_empty(), "{in_france:?}");
        let odd = top("25 Bayview Ave").point.expect("point");
        assert!((odd.lat - 46.0025).abs() < 1e-9, "{odd:?}");
        assert_eq!(top("40 Bayview Ave").id, "osm:way:701");
        assert_eq!(
            geocode(&searcher, "40 Bayview Avenue", None, None).as_deref(),
            Some("osm:way:701")
        );
        assert_eq!(top("85 Victoria St").layer, "street");
    }

    #[test]
    fn autocomplete_recovers_a_house_number_on_its_stated_street_and_locality() {
        let searcher = TextSearcher::open(&*AUTOCOMPLETE).expect("searcher");
        let places = searcher.places();
        let options = TextAutocompleteOptions::new("189 Haynes St SW Atlanta", 5);
        let estimate_id = "derived:estimate:189:osm:node:13011:osm:node:13012";
        for hit in [
            searcher
                .autocomplete_text(&options)
                .expect("address suggestions"),
            suggest_text(&searcher, &places, &options).expect("mixed suggestions"),
        ] {
            assert_eq!(hit.len(), 1);
            assert_eq!(hit[0].record.id, estimate_id);
            assert_eq!(
                hit[0].record.point.expect("point").precision,
                PointPrecision::Estimated
            );
        }

        let suggest_for = |query: &str| {
            suggest_text(
                &searcher,
                &places,
                &TextAutocompleteOptions {
                    query: query.to_string(),
                    ..options.clone()
                },
            )
            .expect("mixed suggestions")
        };
        assert_eq!(
            suggest_for("181 Haynes St SW Atlanta")[0].record.id,
            "osm:node:13011"
        );
        for query in [
            "189 Haynes St SW",
            "189 Haynes St SW Atlan",
            "189 Haynes St NE Atlanta",
            "189 Haynes St SW Boston",
            "199 Haynes St SW Atlanta",
        ] {
            assert!(
                !suggest_for(query)
                    .iter()
                    .any(|hit| hit.record.id.starts_with("derived:estimate:")),
                "{query}"
            );
        }

        for excluded in [
            TextAutocompleteOptions {
                countries: vec!["CA".to_string()],
                ..options.clone()
            },
            TextAutocompleteOptions {
                layer: Some("street".to_string()),
                ..options
            },
        ] {
            assert!(
                searcher
                    .autocomplete_text(&excluded)
                    .expect("suggestions")
                    .is_empty()
            );
        }
    }

    #[test]
    fn qualified_geocode_and_autocomplete_recover_a_tiger_address() {
        let addresses = TextSearcher::open(&*NUMBERS).expect("searcher");
        let places = addresses.places();
        let ask = |query: &str, layer: Option<Layer>| {
            suggest_text(
                &addresses,
                &places,
                &TextAutocompleteOptions {
                    layer: layer.map(|layer| layer.as_str().to_string()),
                    ..TextAutocompleteOptions::new(query, 5)
                },
            )
            .expect("suggestions")
        };
        for query in [
            "50 Queen Street West, Fairview",
            "Queen Street West 50, Fairview",
        ] {
            let hits = ask(query, None);
            assert_eq!(hits.len(), 1, "{query}");
            assert_eq!(hits[0].record.id, "derived:tiger:820:L:50", "{query}");
            assert!(!hits[0].highlights.is_empty(), "{query}");
        }
        let street = ask("51 Queen Street West, Fairview", None);
        assert_eq!(street.len(), 1);
        assert_eq!(street[0].record.layer, Layer::Street.as_str());
        assert!(street[0].fallback);
        for query in [
            "50 Queen Street West, Wrongtown",
            "50 Queen Street West, Fairview, Massachusetts",
        ] {
            assert!(ask(query, None).is_empty(), "{query}");
        }
        assert!(ask("50 Queen Street West, Fairview", Some(Layer::Address)).is_empty());
        let filters = AddressGeocodeOptions {
            locality: Some("Fairview".to_string()),
            region: Some("Rhode Island".to_string()),
            postcode: Some("02852".to_string()),
            ..address_options("50 Queen Street West", 1)
        };
        let found = addresses
            .geocode_address(&filters)
            .expect("structured geocode")
            .expect("interpolated address");
        assert_eq!(found.hit.record.id, "derived:tiger:820:L:50");
        assert_eq!(found.hit.matched.postcode, Some(PartMatch::Matched));
        let with_other_zip = addresses
            .geocode_address(&AddressGeocodeOptions {
                postcode: Some("02853".to_string()),
                ..filters
            })
            .expect("structured geocode");
        assert!(
            with_other_zip
                .is_none_or(|found| found.hit.record.layer != Layer::Interpolation.as_str())
        );
    }

    #[tokio::test]
    async fn an_estimated_house_keeps_its_number_when_lang_names_its_street() {
        use crate::http::{server::router_tests::state_for, test_reply::get_ok};
        let router = crate::runtime::build_router(state_for(&NUMBERS, true), None, None);
        let tiger = "50%20Queen%20Street%20West,%20Fairview";
        for (uri, id, name, label, street) in [
            (
                format!("/geocode?q={tiger}&lang=zh"),
                "derived:tiger:820:L:50",
                "50 皇后西街",
                "50 皇后西街, Fairview, RI, 02852",
                "皇后西街",
            ),
            (
                format!("/geocode?q={tiger}&lang=en"),
                "derived:tiger:820:L:50",
                "50 Queen Street West",
                "50 Queen Street West, Fairview, RI, 02852",
                "Queen Street West",
            ),
            (
                format!("/autocomplete?q={tiger}&lang=zh"),
                "derived:tiger:820:L:50",
                "50 皇后西街",
                "50 皇后西街, Fairview, RI, 02852",
                "皇后西街",
            ),
            (
                "/reverse?lon=-71.40002&lat=41.8005&lang=zh".to_string(),
                "derived:tiger:820:L:50",
                "50 皇后西街",
                "50 皇后西街, Fairview, Rhode Island, 02852",
                "皇后西街",
            ),
            (
                "/geocode?q=50%20Wellesley%20Street&lang=mi".to_string(),
                "osm:way:620:interp:2-98",
                "50 Te Tiriti o Wellesley",
                "50 Te Tiriti o Wellesley",
                "Te Tiriti o Wellesley",
            ),
            (
                "/reverse?lon=-79.0&lat=43.0008&lang=mi".to_string(),
                "osm:way:620:interp:2-98",
                "78 Te Tiriti o Wellesley",
                "78 Te Tiriti o Wellesley",
                "Te Tiriti o Wellesley",
            ),
            (
                "/geocode?q=14%20Bayview%20Avenue&lang=fr".to_string(),
                "derived:estimate:14:osm:node:710:osm:node:711",
                "14 Avenue Bayview",
                "14 Avenue Bayview",
                "Avenue Bayview",
            ),
        ] {
            let answer = get_ok(&router, &uri).await;
            let found = &answer["features"][0]["properties"];
            assert_eq!(
                [
                    &found["id"],
                    &found["name"],
                    &found["label"],
                    &found["address"]["street"],
                ],
                [id, name, label, street],
                "{uri}"
            );
        }
    }

    #[tokio::test]
    async fn every_vendor_keeps_the_number_of_an_estimated_house_in_the_language_asked() {
        use crate::http::{server::router_tests::state_for, test_reply::get_ok};
        let router = crate::runtime::build_router(state_for(&NUMBERS, true), None, None);
        let q = "50%20Queen%20Street%20West,%20Fairview";
        for (uri, pointer, named) in [
            (
                format!("/compat/google/v4/geocode/address?addressQuery={q}&languageCode=zh"),
                "/results/0/postalAddress/addressLines/0",
                "50 皇后西街",
            ),
            (
                format!("/compat/mapbox/search/geocode/v6/forward?q={q}&language=zh"),
                "/features/0/properties/name",
                "50 皇后西街",
            ),
            (
                format!("/compat/here/v1/geocode?q={q}&lang=zh"),
                "/items/0/title",
                "50 皇后西街, Fairview, RI, 02852",
            ),
        ] {
            let answer = get_ok(&router, &uri).await;
            assert_eq!(
                answer.pointer(pointer).and_then(serde_json::Value::as_str),
                Some(named),
                "{uri} {answer}"
            );
        }
    }

    #[test]
    fn a_range_on_the_written_street_beats_a_rooftop_missing_its_direction() {
        let searcher = TextSearcher::open(&*AUTOCOMPLETE).expect("searcher");
        for q in ["12 Queen St W Toronto", "12 Queen Street West, Toronto"] {
            for limit in [1, 5] {
                let options = TextSearchOptions::new(q, limit);
                let hits = searcher.search(&options).expect("search");
                assert_eq!(
                    hits.first().map(|hit| hit.record.id.as_str()),
                    Some("osm:way:14020:interp:2-98"),
                    "{q} {limit} {:?}",
                    hit_ids(&hits)
                );
                let hits = suggest_text(
                    &searcher,
                    &searcher.places(),
                    &TextAutocompleteOptions::new(q, limit),
                )
                .expect("complete");
                assert_eq!(
                    hits.first().map(|hit| hit.record.id.as_str()),
                    Some("osm:way:14020:interp:2-98"),
                    "{q} {limit} {:?}",
                    hit_ids(&hits)
                );
            }
        }
    }

    #[test]
    fn autocomplete_can_use_a_mapped_house_number_range() {
        let searcher = TextSearcher::open(&*AUTOCOMPLETE).expect("searcher");
        let places = searcher.places();
        let ask = |query: &str, layer: Option<Layer>, focus| {
            suggest_text(
                &searcher,
                &places,
                &TextAutocompleteOptions {
                    layer: layer.map(|layer| layer.as_str().to_string()),
                    focus,
                    ..TextAutocompleteOptions::new(query, 5)
                },
            )
            .expect("suggestions")
        };
        let hits = ask("50 Queen St W Toronto", None, None);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].record.id, "osm:way:14020:interp:2-98");
        assert_eq!(
            hits[0].record.point.expect("point").precision,
            PointPrecision::Estimated
        );
        for query in [
            "51 Queen St W Toronto",
            "50 Queen St E Toronto",
            "50 Queen St W Vancouver",
        ] {
            assert!(ask(query, None, None).is_empty(), "{query}");
        }
        assert!(ask("50 Queen St W Toronto", Some(Layer::Address), None).is_empty());
        let bare = "50 Queen St W";
        assert_eq!(ask(bare, None, None)[0].record.id, "osm:node:14050");
        assert_eq!(
            ask(bare, None, Some([-79.0, 43.0]))[0].record.id,
            "osm:way:14020:interp:2-98",
        );
        assert_eq!(
            ask(bare, None, Some([-75.7, 45.4]))[0].record.id,
            "osm:node:14050",
        );
        assert!(ask("50 Queen St W Vancouver", None, Some([-79.0, 43.0])).is_empty());
    }
}
