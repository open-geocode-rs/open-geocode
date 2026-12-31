use std::sync::Arc;

use rstar::{
    RTree,
    primitives::{GeomWithData, Rectangle},
};

use crate::{
    builder::places::Place,
    error::{Error, Result},
    extsort::{ExternalSorter, Scratch, Spool},
    memory::MemoryBudget,
    record::{PoiRecord, Record},
};

use super::{
    OvertureReport, poi, resolve_name_groups,
    spill::{Body, PendingNamed, PendingRecord},
};

const HALO: f64 = poi::OVERTURE_MATCH_RADIUS_M / 110_000.0;
const TILES_PER_DEGREE: i32 = 20;
const LONGITUDE_TILES: i32 = 360 * TILES_PER_DEGREE;

fn tile([lon, lat]: [f64; 2]) -> [i32; 2] {
    [
        ((lon + 180.0) * f64::from(TILES_PER_DEGREE)).floor() as i32,
        ((lat.clamp(-90.0, 90.0) + 90.0) * f64::from(TILES_PER_DEGREE)).floor() as i32,
    ]
}

fn point_window([lon, lat]: [f64; 2]) -> [f64; 4] {
    let most_poleward = (lat.abs() + HALO).min(90.0);
    let width = (HALO / most_poleward.to_radians().cos()).min(180.0);
    [lon - width, lat - HALO, lon + width, lat + HALO]
}

fn tiles([west, south, east, north]: [f64; 4]) -> impl Iterator<Item = [i32; 2]> {
    let [left, bottom] = tile([west, south]);
    let [right, top] = tile([east, north]);
    let right = right.min(left + LONGITUDE_TILES - 1);
    (bottom..=top)
        .flat_map(move |y| (left..=right).map(move |x| [x.rem_euclid(LONGITUDE_TILES), y]))
}

fn tile_key([x, y]: [i32; 2]) -> Vec<u8> {
    [x.to_be_bytes(), y.to_be_bytes()].concat()
}

fn point(place: &Place) -> Result<[f64; 2]> {
    poi::point_of(&place.record)
        .ok_or_else(|| Error::BadGeometry(format!("place {} has no point", place.record.id())))
}

pub(super) fn resolve(
    places: ExternalSorter<PendingNamed>,
    scratch: &Arc<Scratch>,
    memory: &Arc<MemoryBudget>,
    budget: usize,
    report: &mut OvertureReport,
    emit: &mut impl FnMut(PoiRecord) -> Result<()>,
) -> Result<u64> {
    let mut spatial = ExternalSorter::new(scratch, "poi-match-tiles", memory, budget);
    let mut originals = Spool::create(scratch, "poi-match-osm")?;
    let mut matches = ExternalSorter::new(scratch, "poi-match-candidates", memory, budget);
    let mut sequence = 0;
    let merged = resolve_name_groups(places, &mut |group| {
        let (overture, osm): (Vec<_>, Vec<_>) = group
            .into_iter()
            .partition(|place| place.record.source.gers().is_some());
        let osm = poi::resolve_group(osm);
        let count = (osm.len() + overture.len()) as u64;
        for mut place in osm {
            let at = point(&place)?;
            let window = point_window(at);
            originals.write(&PendingRecord {
                key: sequence,
                seq: 0,
                origin: None,
                body: Record::Poi(place.record.clone()).into(),
            })?;
            if let Some(postcode) = place.identity.inherited_postcode.take()
                && let Some(address) = place.record.address.as_mut()
            {
                address.postcode = Some(postcode);
            }
            let mut row = PendingNamed::place(place, sequence)?;
            row.name_len = 0;
            for tile in tiles(window) {
                row.order = tile_key(tile);
                spatial.push(row.clone())?;
            }
            sequence += 1;
        }
        for place in overture {
            let [mut x, y] = tile(point(&place)?);
            x = x.rem_euclid(LONGITUDE_TILES);
            let mut row = PendingNamed::place(place, sequence)?;
            row.order = tile_key([x, y]);
            row.name_len = 0;
            spatial.push(row)?;
            sequence += 1;
        }
        Ok(count)
    })?;

    let mut key = Vec::new();
    let mut group = Vec::new();
    for row in spatial.finish()? {
        let row = row?;
        if row.order != key {
            scratch.check_cancelled()?;
            match_tile(&mut group, &mut matches, report, emit)?;
            key.clone_from(&row.order);
        }
        group.push((row.seq, row.into_place()));
    }
    match_tile(&mut group, &mut matches, report, emit)?;

    let mut matches = matches.finish()?;
    let mut offered = matches.next().transpose()?;
    for original in originals.into_reader()? {
        let original = original?;
        let key = original.key.to_be_bytes();
        let Body::Record(record) = original.body else {
            return Err(Error::Decode("an OSM POI is missing from the match spool"));
        };
        let Record::Poi(mut osm) = *record else {
            return Err(Error::Decode("an OSM POI is missing from the match spool"));
        };
        if offered.as_ref().is_some_and(|row| row.order == key) {
            let first = offered.take().expect("an offer for this OSM record");
            offered = matches.next().transpose()?;
            if offered.as_ref().is_some_and(|row| row.order == key) {
                let mut competing = first;
                loop {
                    keep_import(competing.into_place().record, true, report, emit)?;
                    if offered.as_ref().is_none_or(|row| row.order != key) {
                        break;
                    }
                    competing = offered.take().expect("another competing offer");
                    offered = matches.next().transpose()?;
                }
            } else {
                let place = first.into_place();
                let gers = place
                    .record
                    .source
                    .gers()
                    .and_then(|id| uuid::Uuid::parse_str(id).ok())
                    .ok_or(Error::Decode("an imported POI has no valid GERS ID"))?;
                osm.gers_aliases.push(gers);
                report.duplicates += 1;
            }
        }
        emit(osm)?;
    }
    if offered.is_some() {
        return Err(Error::Inconsistent(
            "an Overture match refers to a missing OSM record".into(),
        ));
    }
    Ok(merged + report.duplicates)
}

fn keep_import(
    record: PoiRecord,
    ambiguous: bool,
    report: &mut OvertureReport,
    emit: &mut impl FnMut(PoiRecord) -> Result<()>,
) -> Result<()> {
    report.ambiguous_matches += u64::from(ambiguous);
    report.kept += 1;
    emit(record)
}

fn match_tile(
    group: &mut Vec<(u64, Place)>,
    matches: &mut ExternalSorter<PendingNamed>,
    report: &mut OvertureReport,
    emit: &mut impl FnMut(PoiRecord) -> Result<()>,
) -> Result<()> {
    let (imports, osm): (Vec<_>, Vec<_>) = group
        .drain(..)
        .partition(|(_, place)| place.record.source.gers().is_some());
    if imports.is_empty() {
        return Ok(());
    }
    let mut envelopes = Vec::new();
    for (index, (_, place)) in osm.iter().enumerate() {
        let [west, south, east, north] = point_window(point(place)?);
        envelopes.push(GeomWithData::new(
            Rectangle::from_corners([west, south], [east, north]),
            index,
        ));
    }
    let index = RTree::bulk_load(envelopes);
    for (sequence, place) in imports {
        let at = point(&place)?;
        let [lon, lat] = at;
        let shifts: &[f64] = if lat.abs() > 89.9 {
            &[-360.0, 0.0, 360.0]
        } else if lon < -179.0 {
            &[0.0, 360.0]
        } else if lon > 179.0 {
            &[0.0, -360.0]
        } else {
            &[0.0]
        };
        let candidates = shifts
            .iter()
            .flat_map(|shift| index.locate_all_at_point([lon + shift, lat]))
            .map(|entry| entry.data);
        match choose_match(&osm, candidates, &place, at) {
            Match::One(index) => {
                let mut row = PendingNamed::place(place, sequence)?;
                row.order = osm[index].0.to_be_bytes().to_vec();
                row.name_len = 0;
                matches.push(row)?;
            }
            outcome => keep_import(place.record, outcome == Match::Ambiguous, report, emit)?,
        }
    }
    Ok(())
}

#[derive(PartialEq, Eq, Debug)]
enum Match {
    None,
    One(usize),
    Ambiguous,
}

fn choose_match(
    osm: &[(u64, Place)],
    candidates: impl Iterator<Item = usize>,
    place: &Place,
    point: [f64; 2],
) -> Match {
    let mut seen = None;
    for candidate in candidates {
        if seen == Some(candidate) || !poi::same_imported_place(&osm[candidate].1, place, point) {
            continue;
        }
        if seen.is_some() {
            return Match::Ambiguous;
        }
        seen = Some(candidate);
    }
    seen.map_or(Match::None, Match::One)
}

#[cfg(test)]
mod tests {
    use crate::pack::fixture::PackFixture;

    use super::*;
    use crate::geo::point_geometry;
    use crate::{
        builder::places::Identity,
        pack::{Reader, ids},
        record::{
            AddressComponents, AddressRecord, DatasetMeta, LocationPrecision, ObjectType, Record,
            SourceProvenance,
        },
    };

    fn cafe(id: u64, name: &str, lon: f64, number: &str, unit: Option<&str>, phone: &str) -> Place {
        Place {
            record: PoiRecord {
                name: name.into(),
                alt_names: Vec::new(),
                category: "amenity:cafe".into(),
                address: Some(AddressComponents {
                    number: number.into(),
                    street: Some("Main Street".into()),
                    unit: unit.map(str::to_owned),
                    block_number_len: None,
                    place: None,
                    locality: None,
                    areas: Vec::new(),
                    region: None,
                    postcode: None,
                    country: None,
                }),
                geometry: point_geometry(lon, 43.65),
                location_precision: LocationPrecision::Point,
                source: SourceProvenance::osm(ObjectType::Node, id as i64),
                prominence: Default::default(),
                brand: None,
                wikidata: None,
                details: None,
                aliases: Vec::new(),
                gers_aliases: Vec::new(),
            },
            identity: Identity {
                phones: vec![phone.into()],
                ..Identity::default()
            },
        }
    }

    fn imported(id: u128, mut place: Place) -> Place {
        let id = uuid::Uuid::from_u128(id);
        place.record.source = SourceProvenance::imported(
            "overture:places:AllThePlaces+Overture",
            crate::record::gers_object_id(&id),
        );
        place.record.source.set_gers(id.to_string());
        place
    }

    fn postcode(mut place: Place, postcode: &str) -> Place {
        place.record.address.as_mut().unwrap().postcode = Some(postcode.into());
        place
    }

    #[test]
    fn branch_fixtures_survive_spill_merge_and_exact_id_lookup() {
        let directory = tempfile::tempdir().unwrap();
        let scratch = Scratch::create(directory.path().join("scratch")).unwrap();
        let memory = MemoryBudget::new(16 << 20);
        let mut places = ExternalSorter::new(&scratch, "poi-fixtures", &memory, 1024);
        let fixtures = [
            cafe(11, "North Star", -79.3501, "10", None, "6475550110"),
            imported(
                100,
                cafe(
                    0,
                    "North Star Drive-Thru",
                    -79.3499,
                    "10",
                    None,
                    "6475550110",
                ),
            ),
            cafe(12, "Café du Marché", -79.3999, "24", None, "6475550111"),
            imported(
                101,
                cafe(0, "Market Café", -79.4001, "24", None, "6475550111"),
            ),
            cafe(13, "Corner Coffee A", -79.45, "36", Some("A"), "6475550112"),
            cafe(
                14,
                "Corner Coffee B",
                -79.4501,
                "36",
                Some("B"),
                "6475550112",
            ),
            imported(
                102,
                cafe(
                    0,
                    "Corner Coffee Express",
                    -79.45005,
                    "36",
                    None,
                    "6475550112",
                ),
            ),
            imported(
                103,
                cafe(
                    0,
                    "Corner Coffee C",
                    -79.45005,
                    "36",
                    Some("C"),
                    "6475550112",
                ),
            ),
            cafe(16, "Station Coffee", -79.49, "60", None, "6475550114"),
            imported(
                105,
                cafe(
                    0,
                    "Station Coffee North",
                    -79.4901,
                    "60",
                    None,
                    "6475550114",
                ),
            ),
            imported(
                106,
                cafe(
                    0,
                    "Station Coffee South",
                    -79.4899,
                    "60",
                    None,
                    "6475550114",
                ),
            ),
            cafe(17, "Union Coffee", -79.51, "72", None, "6475550115"),
            postcode(
                cafe(18, "Union Coffee", -79.51001, "72", None, "6475550115"),
                "98101",
            ),
            imported(
                107,
                postcode(
                    cafe(0, "Union Coffee", -79.5101, "72", None, "6475550115"),
                    "98101",
                ),
            ),
            imported(
                108,
                postcode(
                    cafe(0, "Union Coffee", -79.5099, "72", None, "6475550115"),
                    "98102",
                ),
            ),
            cafe(15, "Meridian Coffee", 179.9999, "52", None, "6475550113"),
            imported(
                104,
                cafe(0, "Meridian Roasters", -179.9999, "52", None, "6475550113"),
            ),
        ];
        for (sequence, place) in fixtures.into_iter().enumerate().rev() {
            places
                .push(PendingNamed::place(place, sequence as u64).unwrap())
                .unwrap();
        }
        let mut report = OvertureReport::default();
        let mut records = Vec::new();
        let merged = resolve(places, &scratch, &memory, 1024, &mut report, &mut |poi| {
            records.push(Record::Poi(poi));
            Ok(())
        })
        .unwrap();
        assert_eq!(
            (
                merged,
                report.duplicates,
                report.ambiguous_matches,
                report.kept
            ),
            (5, 4, 3, 5)
        );
        let leader = records
            .iter()
            .find_map(|record| match record {
                Record::Poi(place)
                    if place.source.object_type == ObjectType::Node
                        && place.source.object_id == 17 =>
                {
                    Some(place)
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(leader.aliases, [(ObjectType::Node, 18)]);
        assert_eq!(leader.address.as_ref().unwrap().postcode, None);
        let path = directory.path().join("pack");
        let mut writer = PackFixture::create(&path).unwrap();
        let parcel_source = "test:parcels";
        writer.set_dataset_meta(std::collections::BTreeMap::from([(
            parcel_source.into(),
            DatasetMeta {
                parcels: true,
                licence: None,
            },
        )]));
        let fixture = cafe(0, "Parcel fixture", 139.7, "31", None, "6475550110").record;
        writer
            .add(
                &Record::Address(AddressRecord {
                    address: fixture.address.unwrap(),
                    building: None,
                    street_postcodes: Vec::new(),
                    geometry: fixture.geometry,
                    location_precision: LocationPrecision::Point,
                    source: SourceProvenance::imported(parcel_source, 1),
                    disputed: false,
                    access: Vec::new(),
                }),
                None,
            )
            .unwrap();
        for record in records {
            writer.add(&record, None).unwrap();
        }
        writer.finish().unwrap();
        let reader = Reader::open(&path).unwrap();
        reader.verify().unwrap();
        assert!(reader.records().is_parcel(0).unwrap());
        let catalogue = ids::Catalogue::open(reader.container()).unwrap().unwrap();
        for (id, expected) in [
            (100, Some(11)),
            (101, Some(12)),
            (102, None),
            (103, None),
            (104, Some(15)),
            (105, None),
            (106, None),
            (107, Some(17)),
            (108, None),
        ] {
            let gers = format!("overture:places:{}", uuid::Uuid::from_u128(id));
            let id = ids::parse(&gers).unwrap().unwrap();
            let rows = catalogue.find_id(reader.records(), &id).unwrap();
            assert_eq!(rows.len(), 1, "{gers}");
            let actual = reader.record_summary(rows[0].index()).unwrap().id;
            assert_eq!(
                actual,
                expected.map(|id| format!("osm:node:{id}")).unwrap_or(gers)
            );
        }
    }
}
