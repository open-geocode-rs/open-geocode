use std::collections::{BTreeMap, HashMap};

use crate::{
    builder::report::CandidateIssue,
    record::{ObjectType, Record, RoadClass, SortedWayIds, SourceProvenance, StreetRecord},
    util::geo::haversine_m,
    util::geo::{METRES_PER_DEGREE, line_geometry, line_parts},
};

use super::{
    emitted::Emitted,
    geometry::line_string_geometry,
    tags::{OsmTags, add_alt_names, alternate_names, language_names, name_tags},
};

const STREET_TAG_KEYS: [&str; 2] = ["highway", "ref"];

const NOT_STREETS: [&str; 7] = [
    "abandoned",
    "bus_stop",
    "corridor",
    "platform",
    "proposed",
    "rest_area",
    "services",
];

pub(crate) fn has_highway_tag(tags: &BTreeMap<String, String>) -> bool {
    tags.has("highway")
}

pub(crate) fn is_street(tags: &BTreeMap<String, String>) -> bool {
    tags.get("highway")
        .is_some_and(|value| !NOT_STREETS.contains(&value.as_str()))
}

pub(crate) fn street_name(tags: &BTreeMap<String, String>) -> Option<String> {
    tags.cleaned("name")
}

pub(crate) fn street_tags(tags: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    STREET_TAG_KEYS
        .into_iter()
        .filter_map(|key| Some((key.to_string(), tags.get(key)?.clone())))
        .chain(name_tags(tags))
        .collect()
}

pub(crate) fn missing_street_name_issue(tags: &BTreeMap<String, String>) -> CandidateIssue {
    if tags.has("ref") {
        CandidateIssue::StreetRefOnlyName
    } else {
        CandidateIssue::StreetMissingName
    }
}

pub(crate) fn emit_street(
    way_id: i64,
    tags: &BTreeMap<String, String>,
    points: Option<&[(f64, f64)]>,
    out: &mut Emitted,
) {
    let record = street_name(tags).zip(points).and_then(|(name, points)| {
        let built = line_string_geometry(points)?;
        Some(StreetRecord {
            other_ways: Default::default(),
            language_names: Some(language_names(tags))
                .filter(|names| names.iter().any(|(_, translated)| *translated != name))
                .unwrap_or_default(),
            alt_names: alternate_names(tags, &name),
            locality: None,
            road_class: tags
                .get("highway")
                .map_or(RoadClass::Other, |value| RoadClass::of_highway(value)),
            name,
            geometry: built.geometry,
            representative_point: built.representative_point,
            source: SourceProvenance::osm(ObjectType::Way, way_id),
        })
    });
    match record {
        Some(record) => {
            out.report.accept_street();
            out.records.push(Record::Street(record));
        }
        None => out.reject(
            CandidateIssue::StreetUnresolvedGeometry,
            ObjectType::Way,
            way_id,
            tags,
            Some(&BTreeMap::new()),
            Some("street"),
        ),
    }
}

pub(crate) const JOIN_GAP_M: f64 = 50.0;

pub(crate) fn join_ways(mut ways: Vec<StreetRecord>) -> Vec<StreetRecord> {
    fn root(parent: &mut [usize], mut way: usize) -> usize {
        while parent[way] != way {
            parent[way] = parent[parent[way]];
            way = parent[way];
        }
        way
    }
    if ways.len() < 2 {
        return ways;
    }
    ways.sort_by_key(|way| way.source.object_id);
    let lines = ways
        .iter()
        .map(|way| {
            line_parts(&way.geometry)
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|position| match position.as_slice() {
                    [lon, lat, ..] if lon.is_finite() && lat.is_finite() => Some([*lon, *lat]),
                    _ => None,
                })
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    let latitude = ways
        .iter()
        .map(|way| way.representative_point[1])
        .sum::<f64>()
        / ways.len() as f64;
    let cell_lat = JOIN_GAP_M / METRES_PER_DEGREE;
    let cell_lon = cell_lat / latitude.to_radians().cos().max(0.01);
    let cell = |[lon, lat]: [f64; 2]| {
        (
            (lon / cell_lon).floor() as i64,
            (lat / cell_lat).floor() as i64,
        )
    };
    let mut grid = HashMap::<(i64, i64), Vec<(usize, [f64; 2])>>::new();
    for (way, points) in lines.iter().enumerate() {
        for point in points {
            grid.entry(cell(*point)).or_default().push((way, *point));
        }
    }
    let mut parent = (0..ways.len()).collect::<Vec<_>>();
    for (way, points) in lines.iter().enumerate() {
        for end in [points.first(), points.last()].into_iter().flatten() {
            let (x, y) = cell(*end);
            for near in (x - 1..=x + 1).flat_map(|x| (y - 1..=y + 1).map(move |y| (x, y))) {
                for (other, point) in grid.get(&near).into_iter().flatten() {
                    if *other != way
                        && haversine_m(end[0], end[1], point[0], point[1]) <= JOIN_GAP_M
                    {
                        let (left, right) = (root(&mut parent, way), root(&mut parent, *other));
                        parent[left.max(right)] = left.min(right);
                    }
                }
            }
        }
    }
    let mut streets = Vec::<(usize, Vec<usize>)>::new();
    let mut street_of = HashMap::<usize, usize>::new();
    for way in 0..ways.len() {
        let first = root(&mut parent, way);
        if let Some(&at) = street_of.get(&first) {
            streets[at].1.push(way);
        } else {
            street_of.insert(first, streets.len());
            streets.push((first, vec![way]));
        }
    }
    let mut ways = ways.into_iter().map(Some).collect::<Vec<_>>();
    streets
        .into_iter()
        .map(|(_, members)| {
            join(
                members
                    .into_iter()
                    .map(|way| {
                        (
                            ways[way].take().expect("a way joins one street"),
                            lines[way].as_slice(),
                        )
                    })
                    .collect(),
            )
        })
        .collect()
}

fn join(mut members: Vec<(StreetRecord, &[[f64; 2]])>) -> StreetRecord {
    if members.len() == 1 {
        return members.remove(0).0;
    }
    let length = |points: &[[f64; 2]]| {
        points
            .windows(2)
            .map(|pair| haversine_m(pair[0][0], pair[0][1], pair[1][0], pair[1][1]))
            .sum::<f64>()
    };
    let (mut total, mut lon, mut lat) = (0.0, 0.0, 0.0);
    for (way, points) in &members {
        let weight = length(points).max(f64::EPSILON);
        total += weight;
        lon += way.representative_point[0] * weight;
        lat += way.representative_point[1] * weight;
    }
    let middle = [lon / total, lat / total];
    let distance = |point: &[f64; 2]| haversine_m(middle[0], middle[1], point[0], point[1]);
    let point = members
        .iter()
        .flat_map(|(_, points)| points.iter())
        .min_by(|left, right| distance(left).total_cmp(&distance(right)))
        .copied()
        .unwrap_or(middle);
    let mut members = members.into_iter().map(|(way, _)| way);
    let mut street = members.next().expect("a street has a way");
    let mut other_ways = std::mem::take(&mut street.other_ways).into_vec();
    let mut parts = line_parts(&street.geometry)
        .into_iter()
        .flatten()
        .map(<[_]>::to_vec)
        .collect::<Vec<_>>();
    for way in members {
        other_ways.push(way.source.object_id);
        other_ways.extend(way.other_ways.into_vec());
        street.road_class = street.road_class.min(way.road_class);
        parts.extend(
            line_parts(&way.geometry)
                .into_iter()
                .flatten()
                .map(<[_]>::to_vec),
        );
        add_alt_names(
            &street.name,
            &mut street.alt_names,
            std::iter::once(way.name).chain(way.alt_names),
        );
        for (code, translated) in way.language_names {
            if !street.language_names.iter().any(|(held, _)| *held == code) {
                street.language_names.push((code, translated));
            }
        }
    }
    street.language_names.sort_unstable();
    let own = street.source.object_id;
    other_ways.retain(|way| *way != own);
    street.other_ways = SortedWayIds::new(other_ways);
    street.geometry = line_geometry(parts);
    street.representative_point = point;
    street
}

pub(crate) fn is_settlement(place_type: &str) -> bool {
    matches!(
        place_type,
        "city" | "town" | "village" | "hamlet" | "suburb" | "borough" | "quarter" | "municipality"
    )
}

#[cfg(test)]
mod tests {
    use geojson::GeometryValue;

    use super::*;
    use crate::builder::osm::test_pbf::tag_map;

    fn tags() -> BTreeMap<String, String> {
        tag_map(&[
            ("highway", "residential"),
            ("name", " King   Street "),
            ("surface", "asphalt"),
        ])
    }

    #[test]
    fn builds_street_record_from_named_highway_way() {
        let mut out = Emitted::default();
        emit_street(
            99,
            &street_tags(&tags()),
            Some(&[(43.64, -79.41), (43.66, -79.36)]),
            &mut out,
        );

        let Some(Record::Street(record)) = out.records.first() else {
            panic!("expected a street record");
        };
        assert_eq!(record.id(), "osm:way:99");
        assert_eq!(record.name, "King Street");
        assert!((record.representative_point[0] - -79.385).abs() < 0.000001);
        assert!((record.representative_point[1] - 43.65).abs() < 0.000001);
        match &record.geometry.value {
            GeometryValue::LineString { coordinates } => {
                assert_eq!(coordinates.len(), 2);
                assert_eq!(coordinates[0].as_slice(), &[-79.41, 43.64]);
            }
            other => panic!("expected LineString, got {}", other.type_name()),
        }
        assert_eq!(out.report.accepted.street_segments, 1);
    }

    #[test]
    fn rejects_named_highway_without_complete_geometry() {
        let mut out = Emitted::default();
        emit_street(99, &street_tags(&tags()), None, &mut out);

        assert!(out.records.is_empty());
        assert_eq!(out.rejections.len(), 1);
        assert_eq!(out.rejections[0].reason, "street_unresolved_geometry");
        assert_eq!(out.rejections[0].layer_hint.as_deref(), Some("street"));
        assert_eq!(out.report.disposition.unresolved_geometry, 1);
    }

    #[test]
    fn a_link_road_is_its_road_and_an_unknown_value_is_other() {
        assert_eq!(RoadClass::of_highway("motorway_link"), RoadClass::Motorway);
        assert_eq!(RoadClass::of_highway("residential"), RoadClass::Residential);
        assert_eq!(RoadClass::of_highway("construction"), RoadClass::Other);
        for class in [RoadClass::Motorway, RoadClass::Steps, RoadClass::Other] {
            assert_eq!(RoadClass::from_byte(class.to_byte()), Some(class));
        }
        assert_eq!(RoadClass::from_byte(17), None);
    }

    #[test]
    fn a_platform_or_a_proposed_way_is_no_street_but_a_footway_is() {
        let highway = |value: &str| BTreeMap::from([("highway".to_string(), value.to_string())]);
        for value in ["platform", "proposed", "bus_stop", "services"] {
            assert!(!is_street(&highway(value)), "{value}");
        }
        for value in ["residential", "footway", "pedestrian", "construction"] {
            assert!(is_street(&highway(value)), "{value}");
        }
        assert!(!is_street(&BTreeMap::new()));
    }

    #[test]
    fn keeps_only_street_tags_and_distinguishes_ref_only_highways() {
        assert_eq!(street_tags(&tags()).len(), 2);
        let ref_only = tag_map(&[("highway", "primary"), ("ref", "401")]);
        let unnamed = tag_map(&[("highway", "path")]);
        assert_eq!(
            missing_street_name_issue(&ref_only),
            CandidateIssue::StreetRefOnlyName
        );
        assert_eq!(
            missing_street_name_issue(&unnamed),
            CandidateIssue::StreetMissingName
        );
    }

    #[test]
    fn joins_the_ways_that_meet_and_keeps_a_far_one_apart() {
        let way = |id: i64, points: &[[f64; 2]], alt_names: &[&str]| {
            let coordinates = points.iter().map(|point| point.to_vec().into()).collect();
            StreetRecord {
                language_names: Vec::new(),
                other_ways: Default::default(),
                road_class: RoadClass::Residential,
                alt_names: alt_names.iter().map(ToString::to_string).collect(),
                name: "King Street".to_string(),
                locality: None,
                geometry: line_geometry(vec![coordinates]),
                representative_point: points[0],
                source: SourceProvenance::osm(ObjectType::Way, id),
            }
        };
        let streets = join_ways(vec![
            way(3, &[[-79.002, 43.0], [-79.003, 43.0]], &["Rue King"]),
            way(1, &[[-79.0, 43.0], [-79.001, 43.0]], &[]),
            StreetRecord {
                road_class: RoadClass::Primary,
                ..way(2, &[[-79.0013, 43.0], [-79.002, 43.0]], &["King St"])
            },
            way(4, &[[-79.1, 43.0], [-79.101, 43.0]], &[]),
        ]);
        assert_eq!(streets.len(), 2);
        let joined = &streets[0];
        assert_eq!(joined.id(), "osm:way:1", "named by its lowest way");
        assert_eq!(*joined.other_ways, [2, 3], "its other ways find it");
        assert!(streets[1].other_ways.is_empty(), "a lone way has none");
        let twice = join_ways(vec![
            way(1, &[[-79.0, 43.0], [-79.001, 43.0]], &[]),
            way(1, &[[-79.0, 43.0], [-79.001, 43.0]], &[]),
            way(2, &[[-79.0013, 43.0], [-79.002, 43.0]], &[]),
            way(2, &[[-79.0013, 43.0], [-79.002, 43.0]], &[]),
        ]);
        assert_eq!(twice.len(), 1);
        assert_eq!(*twice[0].other_ways, [2]);
        assert_eq!(
            joined.road_class,
            RoadClass::Primary,
            "its most important way's class"
        );
        assert_eq!(joined.alt_names, ["King St", "Rue King"]);
        let parts = line_parts(&joined.geometry).expect("a line");
        assert_eq!(parts.len(), 3);
        assert!(
            parts
                .iter()
                .flat_map(|part| part.iter())
                .any(|vertex| vertex.as_slice() == joined.representative_point),
            "its point is one of its vertices"
        );
        assert_eq!(streets[1].id(), "osm:way:4");
    }
}
