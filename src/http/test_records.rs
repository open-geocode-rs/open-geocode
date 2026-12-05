use crate::geo::point_geometry;
use crate::record::{
    AddressComponents, AddressRecord, LocationPrecision, ObjectType, PlaceRecord, PoiRecord,
    SourceProvenance,
};

pub(crate) fn address(number: &str, street: &str) -> AddressComponents {
    AddressComponents {
        number: number.to_string(),
        block_number_len: None,
        street: Some(street.to_string()),
        place: None,
        unit: None,
        locality: None,
        areas: Vec::new(),
        region: None,
        postcode: None,
        country: None,
    }
}

pub(crate) fn house(id: i64, [lon, lat]: [f64; 2], address: AddressComponents) -> AddressRecord {
    AddressRecord {
        address,
        building: None,
        street_postcodes: Vec::new(),
        geometry: point_geometry(lon, lat),
        location_precision: LocationPrecision::Point,
        source: SourceProvenance::osm(ObjectType::Node, id),
        disputed: false,
        access: Vec::new(),
    }
}

pub(crate) fn poi(id: i64, name: &str, category: &str, [lon, lat]: [f64; 2]) -> PoiRecord {
    PoiRecord {
        name: name.to_string(),
        alt_names: Vec::new(),
        category: category.to_string(),
        address: None,
        geometry: point_geometry(lon, lat),
        location_precision: LocationPrecision::Point,
        source: SourceProvenance::osm(ObjectType::Node, id),
        prominence: Default::default(),
        wikidata: None,
        brand: None,
        details: None,
        aliases: Vec::new(),
        gers_aliases: Vec::new(),
    }
}

pub(crate) fn place(id: i64, name: &str, place_type: &str, [lon, lat]: [f64; 2]) -> PlaceRecord {
    PlaceRecord {
        name: name.to_string(),
        alt_names: Vec::new(),
        place_type: place_type.to_string(),
        geometry: point_geometry(lon, lat),
        source: SourceProvenance::osm(ObjectType::Relation, id),
        prominence: Default::default(),
        wikidata: None,
    }
}
