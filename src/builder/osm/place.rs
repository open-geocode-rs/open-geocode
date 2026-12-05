use std::collections::BTreeMap;

use crate::geo::point_geometry;
use crate::{
    builder::report::CandidateIssue,
    record::{ObjectType, PlaceLayer, PlaceRecord, Record, SourceProvenance},
    util::text::normalize_for_compare,
};

use super::{
    emitted::Emitted,
    tags::{OsmTags, alternate_names, item, prominence},
};

pub(crate) fn has_place_tag(tags: &BTreeMap<String, String>) -> bool {
    tags.has("place")
}

pub(crate) fn emit_place_node(
    object_id: i64,
    lat: f64,
    lon: f64,
    tags: &BTreeMap<String, String>,
    out: &mut Emitted,
) {
    match place_record_from_node(object_id, lat, lon, tags) {
        Ok((record, layer)) => {
            out.report.accept_place(layer);
            out.records.push(Record::Place(layer, record));
        }
        Err(issue) => out.reject_in_report(
            issue,
            ObjectType::Node,
            object_id,
            tags,
            None,
            Some("place"),
        ),
    }
}

fn place_record_from_node(
    object_id: i64,
    lat: f64,
    lon: f64,
    tags: &BTreeMap<String, String>,
) -> std::result::Result<(PlaceRecord, PlaceLayer), CandidateIssue> {
    let place_type = tags
        .cleaned("place")
        .ok_or(CandidateIssue::PlaceUnsupportedValue)?;
    let layer = place_layer(&place_type).ok_or(CandidateIssue::PlaceUnsupportedValue)?;
    let name = tags
        .cleaned("name")
        .ok_or(CandidateIssue::PlaceMissingName)?;

    Ok((
        PlaceRecord {
            alt_names: alternate_names(tags, &name),
            name,
            place_type,
            geometry: point_geometry(lon, lat),
            source: SourceProvenance::osm(ObjectType::Node, object_id),
            prominence: prominence(tags),
            wikidata: item(tags, "wikidata"),
        },
        layer,
    ))
}

pub(crate) fn place_layer(place_type: &str) -> Option<PlaceLayer> {
    match normalize_for_compare(place_type).as_str() {
        "country" => Some(PlaceLayer::Country),
        "state" | "province" | "region" => Some(PlaceLayer::Region),
        "county" | "district" | "municipality" => Some(PlaceLayer::District),
        "city" | "town" | "village" | "hamlet" | "locality" => Some(PlaceLayer::Locality),
        "suburb" | "neighbourhood" | "quarter" | "borough" => Some(PlaceLayer::Neighbourhood),
        "island" | "islet" | "farm" | "isolated_dwelling" => Some(PlaceLayer::Place),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use geojson::GeometryValue;

    use crate::record::Prominence;

    use super::*;
    use crate::builder::osm::test_pbf::tag_map;

    #[test]
    fn builds_locality_record_from_city_node() {
        let tags = tag_map(&[("place", "city"), ("name", " Toronto ")]);

        let (record, layer) = place_record_from_node(42, 43.6532, -79.3832, &tags).expect("place");

        assert_eq!(layer, PlaceLayer::Locality);
        assert_eq!(record.id(), "osm:node:42");
        assert_eq!(record.label(), "Toronto");
        assert_eq!(record.place_type, "city");
        assert_eq!(record.wikidata, None);
        assert_eq!(record.prominence, Prominence::default());
        match record.geometry.value {
            GeometryValue::Point { coordinates } => {
                assert_eq!(coordinates.as_slice(), &[-79.3832, 43.6532]);
            }
            other => panic!("expected Point, got {}", other.type_name()),
        }
    }

    #[test]
    fn a_linked_place_node_keeps_its_item_and_languages() {
        let tags = tag_map(&[
            ("place", "city"),
            ("name", "Toronto"),
            ("name:fr", "Toronto"),
            ("name:ja", "トロント"),
            ("wikidata", "Q172"),
        ]);

        let (record, _) = place_record_from_node(42, 43.6532, -79.3832, &tags).expect("place");

        assert_eq!(record.wikidata, Some(172));
        assert_eq!(
            record.prominence,
            Prominence {
                importance: 0,
                linked: true,
                languages: 2,
            }
        );
    }

    #[test]
    fn rejects_unnamed_or_unsupported_places() {
        let unnamed = tag_map(&[("place", "city")]);
        assert_eq!(
            place_record_from_node(42, 0.0, 0.0, &unnamed),
            Err(CandidateIssue::PlaceMissingName)
        );
        let sea = tag_map(&[("place", "sea"), ("name", "Example Sea")]);
        let mut out = Emitted::default();
        emit_place_node(42, 0.0, 0.0, &sea, &mut out);
        assert!(out.records.is_empty());
        assert_eq!(
            out.report.rejected.by_reason.get("place_unsupported_value"),
            Some(&1)
        );
    }
}
