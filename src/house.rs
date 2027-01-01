use std::cmp::Reverse;

use crate::{
    feature_properties::{Accuracy, Address},
    geo::haversine_m,
    pack::Summary,
    record::Layer,
    text_index::compact_postcode,
    util::fold::search_key,
};

pub(crate) const DISPUTED_HOUSE_RADIUS_M: f64 = 1_000.0;

pub(crate) struct House {
    key: (String, String, Option<String>),
    point: [f64; 2],
    postcode: Option<String>,
    locality: Option<String>,
    accuracy: Accuracy,
    stated: usize,
}

impl House {
    pub(crate) fn from_hit(record: &Summary) -> Option<Self> {
        if record.layer != Layer::Address.as_str() {
            return None;
        }
        let point = record.point?;
        Self::new(
            &record.address,
            Accuracy::of(point.precision, &record.source),
            [point.lon, point.lat],
        )
    }

    pub(crate) fn new(address: &Address, accuracy: Accuracy, point: [f64; 2]) -> Option<Self> {
        let street = search_key(address.street.as_deref()?)?;
        let number = search_key(address.housenumber.as_deref()?)?;
        let unit = address.unit.as_deref().and_then(search_key);
        let stated = [
            &address.locality,
            &address.region,
            &address.postcode,
            &address.country,
        ]
        .iter()
        .filter(|part| part.is_some())
        .count();
        Some(Self {
            key: (street, number, unit),
            point,
            postcode: address.postcode.as_deref().and_then(compact_postcode),
            locality: address.locality.as_deref().and_then(search_key),
            accuracy,
            stated,
        })
    }

    pub(crate) fn is_same(&self, other: &Self) -> bool {
        fn differ(left: Option<&String>, right: Option<&String>) -> bool {
            left.zip(right).is_some_and(|(left, right)| left != right)
        }
        let apart = match (&self.postcode, &other.postcode) {
            (Some(left), Some(right)) => left != right,
            _ => differ(self.locality.as_ref(), other.locality.as_ref()),
        };
        self.key == other.key
            && !apart
            && haversine_m(self.point[0], self.point[1], other.point[0], other.point[1])
                <= DISPUTED_HOUSE_RADIUS_M
    }

    pub(crate) fn outranks(&self, held: &Self) -> bool {
        (self.accuracy, Reverse(self.stated)) < (held.accuracy, Reverse(held.stated))
    }
}
