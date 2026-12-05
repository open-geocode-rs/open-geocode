use std::{collections::BTreeMap, sync::LazyLock};

use super::rank_window::{MAX_RANK_WINDOW, TIE_WINDOW};
use super::*;
use crate::{
    api::Address,
    pack::{Source, Writer},
    record::{
        AddressComponents, AddressRecord, DerivedSourceProvenance, LocationPrecision, ObjectType,
        PostcodeRecord, Prominence, SourceProvenance, StreetRecord, point_geometry,
    },
    test_support::TempDir,
    text_index::PostcodeAreas,
};

pub(super) fn corpus(name: &str, write: impl FnOnce(&mut Writer)) -> TempDir {
    let dir = TempDir::new(name);
    let mut writer = Writer::create(&dir).expect("writer");
    write(&mut writer);
    writer.finish().expect("finish");
    dir
}

pub(super) static RANKING: LazyLock<TempDir> =
    LazyLock::new(|| corpus("search-ranking", write_ranking));

pub(super) fn write_ranking(writer: &mut Writer) {
    let mut prince = address_record("osm:node:1", "342", "Prince Albert Street", None, None);
    prince.geometry = point_geometry(-75.6, 45.4);
    let mut way = address_record("osm:node:9", "342", "Albert Street", None, None);
    way.source.object_type = ObjectType::Way;
    for record in [
        prince,
        way,
        address_record("osm:node:7", "342", "Albert Street", None, None),
        address_record("osm:node:5", "342", "Albert Street", None, None),
    ] {
        writer.write(&record.into(), None).expect("write");
    }

    let mut disputed = address_record("osm:node:15", "77", "Dunmore Avenue", None, None);
    disputed.disputed = true;
    for record in [
        disputed,
        address_record("osm:node:17", "77", "Dunmore Avenue", None, None),
    ] {
        writer.write(&record.into(), None).expect("write");
    }

    for index in 1..=40 {
        let mut street = street_record(&format!("osm:way:{}", 100 + index), "Tamarack Road");
        let lon = -100.0 + f64::from(index);
        street.geometry = point_geometry(lon, 45.0);
        street.representative_point = [lon, 45.0];
        writer.write(&street.into(), None).expect("street");
    }
    let prince = address_record("osm:node:21", "342", "Prince Regent Street", None, None);
    write_located(writer, prince, [-60.0, 45.0], None);
    let regent = address_record("osm:node:22", "342", "Regent Street", None, None);
    write_located(writer, regent, [-120.0, 45.0], None);

    for index in 1..=60 {
        writer
            .write(
                &street_record(&format!("osm:way:{}", 300 + index), "Richmond Road").into(),
                None,
            )
            .expect("road");
    }
    for (object_id, place_type) in [(101, "hamlet"), (102, "town")] {
        writer
            .write(
                &Record::Place(
                    PlaceLayer::Locality,
                    place_record(
                        "Richmond",
                        place_type,
                        [-79.0, 43.0],
                        SourceProvenance::osm(ObjectType::Node, object_id),
                    ),
                ),
                None,
            )
            .expect("place");
    }
    let mut upper = street_record("osm:way:201", "Upper Kent Street");
    upper.alt_names = vec!["Belgium Street".to_string()];
    writer.write(&upper.into(), None).expect("upper");
    writer
        .write(&street_record("osm:way:202", "Kent Street").into(), None)
        .expect("kent");

    for number in 1..=6 {
        let address = address_record(
            &format!("osm:node:{}", 30 + number),
            &number.to_string(),
            "Birch Road",
            None,
            None,
        );
        write_located(
            writer,
            address,
            [-79.0 + f64::from(number) * 0.001, 43.0],
            None,
        );
    }
    let far = address_record("osm:node:39", "2", "Birch Road", None, None);
    write_located(writer, far, [10.0, 50.0], None);
}

pub(super) static NUMBERS: LazyLock<TempDir> = LazyLock::new(|| {
    let dir = TempDir::new("search-numbers");
    let mut writer = Writer::create(&dir).expect("writer");
    let street = write_numbers(&mut writer);
    let scratch = std::sync::Arc::clone(writer.scratch());
    let (mut pack, _) = writer.seal().expect("seal");
    crate::structured::add_to(
        &mut pack,
        &scratch,
        &crate::memory::Budget::unlimited(),
        usize::MAX,
    )
    .expect("structured index");
    crate::ids::add_to(
        &mut pack,
        &scratch,
        &crate::memory::Budget::unlimited(),
        usize::MAX,
    )
    .expect("ids");
    let ranges = crate::tiger::encode(vec![crate::tiger::Range {
        street,
        from: 2,
        to: 98,
        start: 0.0,
        end: 1.0,
        zip: Some(2852),
        line: 820,
        step: 2,
        side: b'L',
    }])
    .expect("ranges");
    pack.add_section(crate::tiger::SECTION, crate::tiger::VERSION, &ranges)
        .expect("TIGER section");
    pack.publish().expect("publish");
    dir
});

pub(super) fn write_numbers(writer: &mut Writer) -> RecordId {
    for (id, locality, point) in [
        ("osm:node:101", "Portside", [-90.0, 35.0]),
        ("osm:node:102", "Queensport", [-89.0, 35.0]),
        ("osm:node:103", "Queensport", [-86.0, 37.0]),
    ] {
        let record = address_record(id, "1-12", "Quay Street", Some(locality), None);
        write_located(writer, record, point, None);
    }

    for (id, number, street) in [
        ("osm:node:201", "350", "5th Avenue"),
        ("osm:node:202", "200", "Fifth Street"),
        ("osm:node:203", "350", "Main Street"),
    ] {
        let record = address_record(id, number, street, None, None);
        write_located(writer, record, [-95.0, 40.0], None);
    }

    for (id, street) in [
        ("osm:node:301", "Michael Jones Drive"),
        ("osm:node:302", "Morgan Jones Drive"),
    ] {
        let record = address_record(id, "53", street, None, None);
        write_located(writer, record, [-96.0, 40.0], None);
    }

    for (id, street) in [
        ("osm:node:401", "Highfield Way"),
        ("osm:node:402", "Highfield Terrace"),
        ("osm:node:403", "Highfield Road"),
    ] {
        let record = address_record(id, "46", street, None, None);
        write_located(writer, record, [-97.0, 40.0], None);
    }

    let mut flat = address_record("osm:node:501", "45", "Lomond Crescent", None, None);
    flat.address.unit = Some("2".to_string());
    for record in [
        flat,
        address_record("osm:node:502", "45", "Ben Lomond Crescent", None, None),
        address_record("osm:node:503", "47", "Mill Road", None, None),
        address_record(
            "osm:node:504",
            "47",
            "Millton Park Road",
            Some("Mill Road"),
            None,
        ),
    ] {
        write_located(writer, record, [-98.0, 40.0], None);
    }

    let mut street = street_record("osm:way:630", "Wellesley Street");
    street.geometry = queen_street_line();
    writer.write(&street.into(), None).expect("street");
    writer
        .write(
            &interpolation("Wellesley Street", "even", [2, 98], 620).into(),
            None,
        )
        .expect("interpolation");
    writer
        .write(
            &address_record("osm:node:610", "10", "Wellesley Street", None, None).into(),
            None,
        )
        .expect("address");

    let mut street = |id: &str, name: &str, lon: f64| {
        let mut street = street_record(id, name);
        street.geometry = line(lon, [46.0, 46.01]);
        street.representative_point = [lon, 46.005];
        writer.write(&street.into(), None).expect("street");
    };
    street("osm:way:701", "Bayview Avenue", -79.0);
    street("osm:way:702", "Victoria Street", -79.1);
    street("osm:way:703", "Victoria Street", -79.12);
    for (id, number, street, lon, lat) in [
        ("osm:node:710", "10", "Bayview Avenue", -79.0002, 46.001),
        ("osm:node:711", "20", "Bayview Avenue", -79.0002, 46.002),
        ("osm:node:712", "30", "Bayview Avenue", -79.0002, 46.003),
        ("osm:node:713", "81", "Victoria Street", -79.1002, 46.001),
        ("osm:node:714", "91", "Victoria Street", -79.1202, 46.002),
    ] {
        let address = address_record(id, number, street, None, None);
        write_located(writer, address, [lon, lat], None);
    }

    let tiger = write_tiger_street(writer);

    for (id, number) in [("osm:node:901", "1"), ("osm:node:902", "3")] {
        let record = address_record(id, number, "Elizabeth Lane", None, None);
        write_located(writer, record, [-99.0, 40.0], None);
    }

    for (id, number, street) in [
        ("osm:node:1001", "1384 1/2", "Dundas Street East"),
        ("osm:node:1002", "1384", "Dundas Street East"),
        ("osm:node:1003", "993", "Bloor Street West"),
        ("osm:node:1004", "100", "Highway 7"),
        ("osm:node:1005", "100", "Highway 8"),
        ("osm:node:1006", "8", "The Donway East"),
    ] {
        let record = address_record(id, number, street, None, None);
        write_located(writer, record, [-100.0, 40.0], None);
    }

    for (index, (id, number)) in [
        ("osm:node:1101", "81"),
        ("osm:node:1102", "81 к1"),
        ("osm:node:1103", "81 к2"),
        ("osm:node:1104", "83"),
        ("osm:node:1105", "85 с1"),
        ("osm:node:1106", "85 соор1"),
    ]
    .into_iter()
    .enumerate()
    {
        let record = address_record(id, number, "улица Вавилова", Some("Москва"), None);
        let point = [37.54 + index as f64 * 0.001, 55.68];
        write_located(writer, record, point, None);
    }

    for (index, (id, number, postcode)) in [
        ("osm:node:1201", "85 с1", "420015"),
        ("osm:node:1202", "85 соор1", "420016"),
        ("osm:node:1203", "87 к1", "420015"),
        ("osm:node:1204", "87 корпус 1", "420016"),
        ("osm:node:1205", "88к1", "420015"),
        ("osm:node:1206", "88 к1", "420016"),
    ]
    .into_iter()
    .enumerate()
    {
        let record = address_record(id, number, "улица Пушкина", Some("Казань"), Some(postcode));
        let point = [49.12 + index as f64 * 0.001, 55.79];
        write_located(writer, record, point, None);
    }

    for (index, number) in ["1", "3", "5", "5", "5A", "7", "9;11", "13"]
        .iter()
        .enumerate()
    {
        let mut record = address_record(
            &format!("osm:node:{}", 1301 + index),
            number,
            "Spruce Street",
            Some("Toronto"),
            None,
        );
        record.geometry = point_geometry(-101.0 + index as f64 * 0.0002, 40.0);
        if index == 3 {
            record.address.unit = Some("Unit 2".to_string());
        }
        writer.write(&record.into(), None).expect("address");
    }
    let oakville = address_record(
        "osm:node:1320",
        "5",
        "Spruce Street",
        Some("Oakville"),
        None,
    );
    write_located(writer, oakville, [-101.0, 40.0], None);

    let mut flat = address_record("osm:node:1401", "5", "Albion Street", None, None);
    flat.address.unit = Some("Unit 2".to_string());
    let building = address_record("osm:node:1402", "5", "Albion Street", None, None);
    for (record, point) in [(flat, [-102.0, 40.0]), (building, [-102.0002, 40.0])] {
        write_located(writer, record, point, None);
    }

    let descriptors = [-103.0, 40.0];
    for record in [
        located(
            address_record("osm:node:1510", "5525", "South US Highway 281", None, None),
            descriptors,
        )
        .into(),
        street_at("osm:way:1520", "North US Highway 281", descriptors).into(),
        street_at("osm:way:1521", "South US Highway 281", descriptors).into(),
        located(
            address_record("osm:node:1511", "3935", "16th Avenue North", None, None),
            descriptors,
        )
        .into(),
        street_at("osm:way:1522", "16th Street North", descriptors).into(),
    ] {
        writer.write(&record, None).expect("descriptors");
    }

    for (id, street, lon) in [
        ("osm:node:1601", "Wilderinksstraat", 6.7930),
        ("osm:node:1602", "Wilderinksplein", 6.7935),
    ] {
        let record = address_record(id, "2", street, Some("Hengelo"), None);
        write_located(writer, record, [lon, 52.265], None);
    }

    let dayton = [-84.2, 39.75];
    for record in [
        address_record(
            "osm:node:1710",
            "1040",
            "West Harrison Street",
            None,
            Some("60607"),
        ),
        address_record(
            "osm:node:1711",
            "8600",
            "North Main Street",
            None,
            Some("45415"),
        ),
        address_record("osm:node:1712", "73", "Eibacher Hauptstraße", None, None),
        address_record("osm:node:1713", "131", "Impasse de la Noria", None, None),
        address_record("osm:node:1714", "7451", "Warner Avenue", None, None),
        address_record("osm:node:1715", "5", "Unit Road", None, None),
    ] {
        write_located(writer, record, dayton, None);
    }
    writer
        .write(
            &PostcodeRecord {
                postcode: "45415".to_string(),
                country: None,
                geometry: point_geometry(dayton[0], dayton[1]),
                source: DerivedSourceProvenance::osm_address_records(1),
            }
            .into(),
            None,
        )
        .expect("postcode");

    tiger
}

pub(super) fn write_tiger_street(writer: &mut Writer) -> RecordId {
    let at = [-71.4, 41.8];
    let region = boundary(writer, PlaceLayer::Region, "Rhode Island", 802, at, None);
    writer.set_subdivision_codes([(region, "US-RI".to_string())].into_iter().collect());
    let locality = place(
        writer,
        PlaceLayer::Locality,
        "Fairview",
        ObjectType::Node,
        801,
        at,
        chain(&[(PlaceLayer::Region, region)]),
    );
    writer.set_context_names(
        [
            (region, vec!["Rhode Island".to_string()]),
            (locality, vec!["Fairview".to_string()]),
        ]
        .into_iter()
        .collect(),
    );
    let mut road = street_record("osm:way:820", "Queen Street West");
    road.locality = Some("Fairview".to_string());
    road.geometry = line(at[0], [at[1], at[1] + 0.001]);
    road.representative_point = [at[0], at[1] + 0.0005];
    writer
        .write(
            &road.into(),
            chain(&[
                (PlaceLayer::Region, region),
                (PlaceLayer::Locality, locality),
            ]),
        )
        .expect("street")
}

pub(super) static POSTCODES: LazyLock<TempDir> =
    LazyLock::new(|| corpus("search-postcodes", write_postcodes));

pub(super) fn postcode_record(
    postcode: &str,
    country: Option<&str>,
    [lon, lat]: [f64; 2],
) -> Record {
    PostcodeRecord {
        postcode: postcode.to_string(),
        country: country.and_then(CountryCode::parse),
        geometry: point_geometry(lon, lat),
        source: DerivedSourceProvenance::osm_address_records(5),
    }
    .into()
}

pub(super) fn write_postcodes(writer: &mut Writer) {
    writer
        .write(
            &address_record("osm:node:1", "10", "Gerrard Street", None, Some("M5V 1A1")).into(),
            None,
        )
        .expect("write");

    let write_street = |writer: &mut Writer, id: &str, lon: f64, postcode: &str| {
        let record = address_record(id, "10", "King Street", None, None);
        write_located(writer, record, [lon, 43.0], None);
        writer
            .write(&postcode_record(postcode, None, [lon + 0.001, 43.0]), None)
            .expect("postcode");
    };
    for id in 1..=12 {
        write_street(
            writer,
            &format!("osm:node:{}", 100 + id),
            -90.0 - f64::from(id),
            "L5L 1A1",
        );
    }
    write_street(writer, "osm:node:199", -76.0, "N7N 1A1");

    writer
        .write(&postcode_record("3902", None, [-76.15, 30.0]), None)
        .expect("postcode");
    for id in 1..=12 {
        writer
            .write(
                &postcode_record("3000", None, [-90.0 - f64::from(id) + 0.001, 30.0]),
                None,
            )
            .expect("postcode");
    }
    for id in 1..=12 {
        let town = format!("Town {id}");
        let record = address_record(
            &format!("osm:node:{}", 200 + id),
            "10",
            "Church Street",
            Some(&town),
            None,
        );
        write_located(writer, record, [-90.0 - f64::from(id), 30.0], None);
    }
    let rural = address_record(
        "osm:node:299",
        "10",
        "Church Street",
        Some("Bairnsdale"),
        None,
    );
    write_located(writer, rural, [-76.0, 30.0], None);

    let cobden = address_record("osm:node:301", "44", "Gould Street", None, None);
    write_located(writer, cobden, [-76.88, 45.63], None);
    writer
        .write(&postcode_record("J0J 1K0", None, [-76.881, 45.631]), None)
        .expect("postcode");
    let remote = address_record("osm:node:302", "7", "Far Road", None, None);
    write_located(writer, remote, [-90.0, 50.0], None);

    for (country, code, lon, lat) in [
        ("AU", "2110", 151.150, -33.830),
        ("AU", "2111", 151.135, -33.815),
        ("AU", "2112", 151.120, -33.800),
        ("NZ", "2110", 174.944, -37.065),
        ("NZ", "2112", 174.900, -37.150),
        ("NZ", "2113", 174.980, -37.120),
    ] {
        writer
            .write(&postcode_record(code, Some(country), [lon, lat]), None)
            .expect("postcode");
    }
    for (id, street, lon, lat) in [
        ("osm:node:401", "Elliot Street", 174.945, -37.066),
        ("osm:node:402", "Ferry Street", 151.151, -33.831),
    ] {
        let address = address_record(id, "10", street, None, None);
        write_located(writer, address, [lon, lat], None);
    }

    for (code, lon) in [
        ("M4M 1L2", -79.3330),
        ("M4M 1L5", -79.3338),
        ("M4M 1L7", -79.3345),
        ("M6J 1H9", -79.4250),
        ("M6J 1J2", -79.4258),
        ("M6J 1J4", -79.4265),
    ] {
        writer
            .write(&postcode_record(code, None, [lon, 38.65]), None)
            .expect("postcode");
    }
    let mut east = address_record("osm:node:501", "1161", "Dundas Street East", None, None);
    east.street_postcodes = vec!["M4M 1L2".to_string(), "M4M 1L5".to_string()];
    east.geometry = point_geometry(-79.3334, 38.65);
    let mut west = address_record("osm:node:502", "1161", "Dundas Street West", None, None);
    west.street_postcodes = vec!["M6J 1H9".to_string(), "M6J 1J2".to_string()];
    west.geometry = point_geometry(-79.4255, 38.65);
    for record in [east, west] {
        writer.write(&record.into(), None).expect("address");
    }

    let border = address_record("osm:node:601", "5", "Line Road", None, None);
    write_located(writer, border, [-70.0, 43.0], None);
    for index in 0..20 {
        writer
            .write(
                &postcode_record(
                    &format!("G5G {index}A{index}"),
                    None,
                    [-70.0 + 0.0001 * f64::from(index), 43.0],
                ),
                None,
            )
            .expect("postcode");
    }
    writer
        .write(&postcode_record("E4E 1E1", None, [-69.9, 43.0]), None)
        .expect("postcode");

    writer.set_postcode_areas(PostcodeAreas::new([(
        "A1A 1A1".to_string(),
        [-79.001, 43.001],
    )]));
    let mut stated = address_record("osm:node:701", "5", "Main Street", None, Some("B2B 2B2"));
    stated.geometry = point_geometry(-81.0, 45.0);
    let mut near = address_record("osm:node:702", "5", "Main Street", None, None);
    near.geometry = point_geometry(-79.0, 43.0);
    let mut far = address_record("osm:node:703", "5", "Main Street", None, None);
    far.geometry = point_geometry(-80.0, 44.0);
    for record in [stated, near, far] {
        writer.write(&record.into(), None).expect("address");
    }

    let mut elsewhere = address_record("osm:node:801", "8", "High Street", None, Some("7018"));
    elsewhere.geometry = point_geometry(147.4, -42.9);
    let street = street_at("osm:way:802", "High Street", [146.65, -41.52]);
    writer.write(&elsewhere.into(), None).expect("address");
    writer.write(&street.into(), None).expect("street");

    writer.set_postcode_areas(PostcodeAreas::new([
        ("S5C 1A1".to_string(), [-79.0, 43.0005]),
        ("S8V 1A1".to_string(), [-79.5, 43.6]),
    ]));
    let elsewhere = address_record("osm:node:901", "23", "Victoria Street", None, None);
    write_located(writer, elsewhere, [-79.5, 43.6], None);
    writer
        .write(
            &interpolation("Victoria Street", "odd", [1, 99], 920).into(),
            None,
        )
        .expect("range");
    let mut elm = street_record("osm:way:930", "Elm Street");
    elm.geometry = queen_street_line();
    elm.representative_point = [-79.0, 43.0005];
    writer.write(&elm.into(), None).expect("street");
    let number = address_record("osm:node:904", "7", "Elm Street", None, None);
    write_located(writer, number, [-79.5, 43.6], None);
    let atlantis = address_record("osm:node:905", "1", "Ocean Drive", Some("Atlantis"), None);
    write_located(writer, atlantis, [-60.0, 30.0], None);
}

pub(super) static PLACES: LazyLock<TempDir> =
    LazyLock::new(|| corpus("search-places", write_places));

pub(super) fn write_places(writer: &mut Writer) {
    use crate::record::{PlaceLayer, PlaceRecord, PoiRecord, Record};

    let township = writer
        .write(
            &Record::Place(
                PlaceLayer::Locality,
                place_record(
                    "Muskoka Lakes Township",
                    "admin_level:8",
                    [-79.5, 45.1],
                    SourceProvenance::osm(ObjectType::Relation, 101),
                ),
            ),
            None,
        )
        .expect("township");
    writer.set_context_names(
        [(township, vec!["Muskoka Lakes Township".to_string()])]
            .into_iter()
            .collect(),
    );
    let in_township = chain(&[(PlaceLayer::Locality, township)]);
    let fire_station = |object_id, name: &str, address| PoiRecord {
        address,
        ..poi(object_id, name, "amenity:fire_station", [-79.5, 45.1])
    };
    writer
        .write(
            &fire_station(102, "Muskoka Lakes Township Fire Station", None).into(),
            in_township,
        )
        .expect("fire station");
    let lowther = address_record("osm:node:103", "4", "Lowther Avenue", Some("Toronto"), None);
    write_located(writer, lowther, [-80.5, 44.5], None);
    let parkette_address = address_record(
        "osm:node:104",
        "227",
        "Lowther Avenue",
        Some("Toronto"),
        None,
    )
    .address;
    writer
        .write(
            &fire_station(104, "Lowther Avenue Parkette", Some(parkette_address)).into(),
            None,
        )
        .expect("parkette");

    let mut street = street_record("osm:way:201", "Walmer Road");
    street.geometry = queen_street_line();
    writer.write(&street.into(), None).expect("street");
    writer
        .write(
            &address_record("osm:node:204", "4", "Walmer Road", Some("Toronto"), None).into(),
            None,
        )
        .expect("address");
    let store = |object_id, name: &str, number: Option<&str>, lon: f64| PoiRecord {
        address: number.map(|number| {
            address_record("osm:node:0", number, "Walmer Road", Some("Toronto"), None).address
        }),
        ..poi(object_id, name, "shop:convenience", [lon, 43.0005])
    };
    for record in [
        store(210, "Walmer Road Walmer Road Variety", Some("6"), -79.0),
        store(211, "Corner Store", Some("4"), -79.0),
        store(212, "Walmer Road Bakery", None, -79.3),
    ] {
        writer.write(&record.into(), None).expect("poi");
    }

    let known = Prominence {
        importance: 160,
        linked: true,
        languages: 100,
    };
    let city = |object_id, prominence| {
        Record::Place(
            PlaceLayer::Locality,
            PlaceRecord {
                prominence,
                ..place_record(
                    "Paris",
                    "city",
                    [2.35, 48.86],
                    SourceProvenance::osm(ObjectType::Node, object_id),
                )
            },
        )
    };
    let cafe = |object_id, prominence| {
        Record::from(PoiRecord {
            prominence,
            ..poi(object_id, "Paris", "amenity:cafe", [-75.0, 40.0])
        })
    };
    for id in 10_002..=(10_000 + TIE_WINDOW as i64 + 100) {
        let street = street_at(&format!("osm:way:{id}"), "Paris", [-75.0, 40.0]);
        writer.write(&street.into(), None).expect("street");
    }
    for id in 10_002..=(10_001 + NAMED_PLACES_WINDOW as i64) {
        writer
            .write(&cafe(id, Prominence::default()), None)
            .expect("cafe");
    }
    writer
        .write(&city(10_001, Prominence::default()), None)
        .expect("benin");
    writer.write(&city(19_999, known), None).expect("france");
    writer
        .write(&cafe(19_998, known), None)
        .expect("known cafe");

    let fame = |importance| Prominence {
        importance,
        linked: true,
        languages: 10,
    };
    let place = |object: (ObjectType, i64),
                 name: &str,
                 alt_names: &[&str],
                 [lon, lat]: [f64; 2],
                 importance,
                 wikidata| {
        Record::Place(
            PlaceLayer::Locality,
            PlaceRecord {
                alt_names: alt_names.iter().map(ToString::to_string).collect(),
                prominence: fame(importance),
                wikidata,
                ..place_record(
                    name,
                    "city",
                    [lon, lat],
                    SourceProvenance::osm(object.0, object.1),
                )
            },
        )
    };
    let roma = [12.48, 41.89];
    let georgia = [-85.16, 34.26];
    let rome_street = street_at("osm:way:404", "Rome", [-86.0, 36.0]);
    for record in [
        place(
            (ObjectType::Node, 401),
            "Roma",
            &["Rome", "Rom"],
            roma,
            160,
            Some(220),
        ),
        place(
            (ObjectType::Relation, 402),
            "Roma",
            &["Rome"],
            roma,
            160,
            Some(220),
        ),
        place((ObjectType::Node, 403), "Rome", &[], georgia, 60, None),
        place(
            (ObjectType::Node, 405),
            "Lagos",
            &[],
            [3.39, 6.46],
            154,
            Some(8673),
        ),
        place(
            (ObjectType::Node, 406),
            "Laos",
            &["Lagos"],
            [103.4, 20.0],
            163,
            Some(819),
        ),
        Record::from(rome_street),
    ] {
        writer.write(&record, None).expect("record");
    }

    let colosseo = |object_type, object_id, wikidata| {
        Record::from(PoiRecord {
            alt_names: vec!["Colosseum".to_string()],
            source: SourceProvenance::osm(object_type, object_id),
            prominence: Prominence {
                importance: 150,
                linked: true,
                languages: 50,
            },
            wikidata,
            ..poi(object_id, "Colosseo", "tourism:attraction", [12.49, 41.89])
        })
    };
    for record in [
        colosseo(ObjectType::Node, 501, Some(10285)),
        colosseo(ObjectType::Way, 502, Some(10285)),
        colosseo(ObjectType::Node, 503, None),
    ] {
        writer.write(&record, None).expect("poi");
    }

    let cafe = |object_id, prominence| PoiRecord {
        prominence,
        ..poi(object_id, "Blue Door", "amenity:cafe", [-74.0, 41.0])
    };
    for record in [
        cafe(601, Prominence::default()),
        cafe(
            602,
            Prominence {
                linked: false,
                languages: 3,
                importance: 0,
            },
        ),
        cafe(
            603,
            Prominence {
                linked: true,
                languages: 1,
                importance: 0,
            },
        ),
    ] {
        writer.write(&record.into(), None).expect("cafe");
    }

    for record in [
        poi(701, "Apotheek Dam", "amenity:pharmacy", [4.89, 52.37]),
        poi(702, "Pharmacy Neumann", "amenity:pharmacy", [4.71, 52.01]),
        poi(703, "Pharmacy", "amenity:pharmacy", [6.57, 51.33]),
        poi(704, "Etos", "shop:chemist", [4.89, 52.37]),
        poi(705, "Pharmacy Cafe", "amenity:cafe", [4.89, 52.371]),
        poi(706, "Snackbar", "amenity:fast_food", [4.891, 52.37]),
    ] {
        writer.write(&record.into(), None).expect("poi");
    }

    let mut extents = Vec::new();
    let town = |object_type, prominence| {
        Record::Place(
            PlaceLayer::Locality,
            PlaceRecord {
                prominence,
                wikidata: Some(7),
                ..place_record(
                    "Exeter",
                    "town",
                    [-71.6, 41.58],
                    SourceProvenance::osm(object_type, 807),
                )
            },
        )
    };
    let known = Prominence {
        importance: 40,
        linked: true,
        languages: 10,
    };
    writer
        .write(&town(ObjectType::Node, known), None)
        .expect("node");
    let boundary = writer
        .write(&town(ObjectType::Relation, Prominence::default()), None)
        .expect("boundary");
    extents.push((
        boundary,
        crate::record::Extent::from_sides([-717_900_000, 415_000_000, -715_000_000, 416_000_000]),
    ));

    let station = |object_type, name: &str| {
        Record::Poi(PoiRecord {
            source: SourceProvenance::osm(object_type, 909),
            prominence: Prominence {
                importance: 10,
                linked: true,
                languages: 2,
            },
            wikidata: Some(9),
            ..poi(909, name, "railway:station", [-71.41, 41.82])
        })
    };
    writer
        .write(&station(ObjectType::Node, "Providence"), None)
        .expect("node");
    let building = writer
        .write(&station(ObjectType::Way, "Union Station Providence"), None)
        .expect("building");
    extents.push((
        building,
        crate::record::Extent::from_sides([-714_200_000, 418_100_000, -714_000_000, 418_300_000]),
    ));
    writer.set_extents(extents);

    let town = |object_id, [lon, lat]: [f64; 2], prominence| {
        Record::Place(
            PlaceLayer::Locality,
            PlaceRecord {
                prominence,
                ..place_record(
                    "Amsterdam",
                    "town",
                    [lon, lat],
                    SourceProvenance::osm(ObjectType::Node, object_id),
                )
            },
        )
    };
    let known = Prominence {
        importance: 40,
        linked: true,
        languages: 100,
    };
    writer
        .write(&town(1001, [4.89, 52.37], known), None)
        .expect("netherlands");
    writer
        .write(&town(1002, [-111.3, 45.8], Prominence::default()), None)
        .expect("montana");

    writer
        .write(
            &Record::Place(
                PlaceLayer::Locality,
                PlaceRecord {
                    alt_names: vec!["Florence".to_string()],
                    ..place_record(
                        "Firenze",
                        "city",
                        [-82.0, 42.0],
                        SourceProvenance::osm(ObjectType::Node, 1101),
                    )
                },
            ),
            None,
        )
        .expect("firenze");
    let queen = street_at("osm:way:1102", "Queen Street", [-82.0, 42.0]);
    writer.write(&queen.into(), None).expect("street");

    let mut dental = address_record(
        "osm:node:1201",
        "300",
        "St. Clair Avenue West",
        Some("Toronto"),
        None,
    );
    dental.geometry = point_geometry(-81.0, 44.0);
    writer
        .write(&dental.clone().into(), None)
        .expect("dental address");
    writer
        .write(
            &PoiRecord {
                address: Some(dental.address),
                ..poi(
                    1201,
                    "St. Clair Spadina Dental",
                    "amenity:dentist",
                    [-79.41, 43.68],
                )
            }
            .into(),
            None,
        )
        .expect("poi");
    let spadina = address_record("osm:node:1202", "300", "Spadina Avenue", None, None);
    write_located(writer, spadina, [-81.0, 44.0], None);

    let place = |id: i64, name: &str, importance: u8, lon: f64| PoiRecord {
        alt_names: if name == "Luchthaven Schiphol" {
            vec!["AMS".to_string()]
        } else {
            Vec::new()
        },
        prominence: Prominence {
            importance,
            ..Prominence::default()
        },
        ..poi(id, name, "tourism:museum", [lon, 52.36])
    };
    for record in [
        place(1301, "Stedelijk Museum Breda", 0, 4.78),
        place(1302, "Stedelijk Museum Amsterdam", 120, 4.88),
        place(1303, "Van Gogh Museum", 140, 4.881),
        place(1304, "AMS", 0, 4.882),
        place(1305, "Luchthaven Schiphol", 160, 4.76),
    ] {
        writer.write(&record.into(), None).expect("place");
    }
    writer
        .write(
            &address_record(
                "osm:node:1309",
                "1",
                "Van Goghstraat",
                Some("Amsterdam"),
                None,
            )
            .into(),
            None,
        )
        .expect("address");
}

pub(super) static AUTOCOMPLETE: LazyLock<TempDir> =
    LazyLock::new(|| corpus("search-autocomplete", write_autocomplete));

pub(super) fn write_autocomplete(writer: &mut Writer) {
    fn town(object_id: i64, name: &str, [lon, lat]: [f64; 2], prominence: Prominence) -> Record {
        Record::Place(
            PlaceLayer::Locality,
            crate::record::PlaceRecord {
                prominence,
                ..place_record(
                    name,
                    "city",
                    [lon, lat],
                    SourceProvenance::osm(ObjectType::Node, object_id),
                )
            },
        )
    }
    let cafe = "amenity:cafe";

    let seattle = [-122.34, 47.61];
    for (object_id, name, number, street, area) in [
        (1001, "Tullys", "915", "Northwest 45th Street", "Ballard"),
        (1002, "Tullys", "3400", "Fremont Avenue North", "Fremont"),
        (
            1003,
            "Fred Meyer",
            "915",
            "Northwest 45th Street",
            "Ballard",
        ),
        (1004, "Pike Place Market", "85", "Pike Street", "Seattle"),
        (1005, "Pike Place Chowder", "1530", "Post Alley", "Seattle"),
    ] {
        let mut record = poi(object_id, name, cafe, seattle);
        record.address =
            Some(address_record("osm:node:0", number, street, Some(area), None).address);
        writer.write(&record.into(), None).expect("poi");
    }
    for (id, number, street) in [
        ("osm:node:1006", "2101", "North 34th Street"),
        ("osm:node:1007", "2101", "1st Avenue"),
    ] {
        let record = address_record(id, number, street, Some("Seattle"), None);
        write_located(writer, record, [-122.35, 47.62], None);
    }

    for (id, number, postcode) in [
        ("osm:node:2001", "12", "1017AA"),
        ("osm:node:2002", "29", "1211CK"),
    ] {
        let record = address_record(id, number, "Kerkstraat", Some("Amsterdam"), Some(postcode));
        write_located(writer, record, [4.88, 52.36], None);
    }
    writer
        .write(
            &poi(2003, "Pier 39", "tourism:attraction", [-122.41, 37.81]).into(),
            None,
        )
        .expect("poi");
    let pier = address_record("osm:node:2004", "39", "Pier Street", None, None);
    write_located(writer, pier, [-89.0, 41.0], None);

    let known = Prominence {
        importance: 30,
        linked: true,
        languages: 5,
    };
    for at in 0..MAX_RANK_WINDOW as i64 {
        let mut far = poi(at + 4010, "Greggs", cafe, [-1.0, 53.0]);
        far.prominence = known;
        writer.write(&far.into(), None).expect("far");
    }
    writer
        .write(&poi(4001, "Greggs", cafe, [13.40, 52.52]).into(), None)
        .expect("near");

    writer
        .write(&poi(5001, "Alki Point", cafe, [-87.26, 34.74]).into(), None)
        .expect("far");
    writer
        .write(
            &poi(5002, "Alki Point Fish Market", cafe, [-112.34, 47.61]).into(),
            None,
        )
        .expect("near");

    let known = Prominence {
        importance: 0,
        linked: true,
        languages: 40,
    };
    writer
        .write(&town(6001, "Paris", [2.35, 48.86], known), None)
        .expect("paris");
    writer
        .write(
            &town(6002, "Moxee", [-96.3, 33.3], Prominence::default()),
            None,
        )
        .expect("moxee");
    for (object_id, name) in [(6003, "Paris Bakery"), (6004, "Moxee Grocery")] {
        writer
            .write(
                &poi(object_id, name, "shop:bakery", [-102.34, 47.61]).into(),
                None,
            )
            .expect("shop");
    }

    writer
        .write(
            &Record::Place(
                PlaceLayer::Region,
                crate::record::PlaceRecord {
                    prominence: Prominence {
                        importance: 0,
                        linked: true,
                        languages: 30,
                    },
                    ..place_record(
                        "Amazonas",
                        "state",
                        [-64.6, -4.2],
                        SourceProvenance::osm(ObjectType::Node, 7001),
                    )
                },
            ),
            None,
        )
        .expect("region");
    let street = street_at("osm:way:7002", "Amazon Street", [-107.34, 47.61]);
    writer.write(&street.into(), None).expect("street");

    for (object_id, name) in [(9001, "Blackbirds"), (9002, "Gasworks Harbor Market")] {
        writer
            .write(&poi(object_id, name, cafe, [-117.34, 47.61]).into(), None)
            .expect("poi");
    }

    for (object_id, name, other) in [
        (10001, "Starbucks", &["Sbux"][..]),
        (10002, "Lake Shore Market", &[]),
        (10003, "Palais de l'Élysée", &[]),
        (10004, "Café Łódź", &[]),
    ] {
        let mut record = poi(object_id, name, cafe, [-127.34, 47.61]);
        record.alt_names = other.iter().map(ToString::to_string).collect();
        writer.write(&record.into(), None).expect("poi");
    }
    let house = address_record("osm:node:10005", "10", "King Street", Some("Toronto"), None);
    write_located(writer, house, [-127.35, 47.62], None);

    writer
        .write(&poi(11001, "Moonbuks", cafe, [127.02, 37.62]).into(), None)
        .expect("far");
    for object_id in 11002..11005 {
        writer
            .write(
                &poi(object_id, "Moonbucks", cafe, [-92.34, 47.61]).into(),
                None,
            )
            .expect("near");
    }

    for (object_id, name) in [(12001, "Sunbuks"), (12002, "Sunbucks"), (12003, "Sunbucks")] {
        writer
            .write(&poi(object_id, name, cafe, [129.0, 35.0]).into(), None)
            .expect("far");
    }
    let road = street_at("osm:way:12004", "Sunbucks Road", [-84.0, 40.0]);
    writer.write(&road.into(), None).expect("street");

    let street_name = "Haynes Street Southwest";
    let mut street = street_record("osm:way:13001", street_name);
    street.geometry = line(-84.4, [33.75, 33.76]);
    street.representative_point = [-84.4, 33.755];
    writer.write(&street.into(), None).expect("street");
    for (id, number, lat) in [
        ("osm:node:13011", "181", 33.751),
        ("osm:node:13012", "197", 33.753),
    ] {
        let record = address_record(id, number, street_name, Some("Atlanta"), Some("30313"));
        write_located(writer, record, [-84.4001, lat], None);
    }

    let mut queen = interpolation("Queen Street West", "even", [2, 98], 14020);
    queen.address.locality = Some("Toronto Centre".to_string());
    writer.write(&queen.into(), None).expect("interpolation");
    writer
        .write(
            &address_record("osm:node:14021", "1", "Bay Street", Some("Toronto"), None).into(),
            None,
        )
        .expect("locality evidence");
    let mut distant = address_record(
        "osm:node:14050",
        "50",
        "Queen Street West",
        Some("Ottawa"),
        None,
    );
    distant.geometry = point_geometry(-75.7, 45.4);
    writer
        .write(&distant.into(), None)
        .expect("distant address");
}

pub(super) fn top_ids(searcher: &TextSearcher, query: &str) -> Vec<String> {
    top_ids_limited(searcher, query, 5)
}

pub(super) fn top_ids_limited(searcher: &TextSearcher, query: &str, limit: usize) -> Vec<String> {
    search_near(searcher, query, limit, None, None)
}

pub(super) fn search_near(
    searcher: &TextSearcher,
    query: &str,
    limit: usize,
    focus: Option<[f64; 2]>,
    bbox: Option<BoundingBox>,
) -> Vec<String> {
    searcher
        .search(&TextSearchOptions {
            focus,
            bbox,
            ..TextSearchOptions::new(query, limit)
        })
        .expect("search")
        .into_iter()
        .map(|hit| hit.record.id)
        .collect()
}

pub(super) fn geocode(
    searcher: &TextSearcher,
    address: &str,
    locality: Option<&str>,
    postcode: Option<&str>,
) -> Option<String> {
    searcher
        .geocode_address(&AddressGeocodeOptions {
            locality: locality.map(str::to_string),
            postcode: postcode.map(str::to_string),
            ..address_options(address, 10)
        })
        .expect("geocode")
        .map(|hit| hit.hit.record.id)
}

pub(super) fn address_options(address: &str, limit: usize) -> AddressGeocodeOptions {
    AddressGeocodeOptions {
        countries: Vec::new(),
        address: address.to_string(),
        locality: None,
        region: None,
        postcode: None,
        limit,
        layer: None,
    }
}

pub(super) fn answer_plan(searcher: &TextSearcher, plan: &QueryPlan) -> Vec<TextSearchHit> {
    let mut contradicted = Vec::<TextSearchHit>::new();
    for attempt in Attempt::ALL {
        if !attempt.searches(plan) {
            continue;
        }
        let search = Search {
            placed: &HashSet::new(),
            query_words: &QueryWords::new(&plan.text()),
            filters: Filters::default(),
            focus: None,
            limit: 5,
        };
        let Judged {
            hits,
            contradicted: kept,
        } = searcher
            .search_plan(
                plan,
                attempt,
                &search,
                &Session::new(SEARCH_BUDGET),
                &mut |_, _, _, _| Ok(true),
            )
            .expect("search");
        for hit in kept {
            if !contradicted
                .iter()
                .any(|held| held.record.id == hit.record.id)
            {
                contradicted.push(hit);
            }
        }
        if !hits.is_empty() {
            let mut answers = hits;
            for hit in contradicted {
                if !answers.iter().any(|held| held.record.id == hit.record.id) {
                    answers.push(hit);
                }
            }
            return answers;
        }
    }
    contradicted
}

pub(super) fn reading_plan(searcher: &TextSearcher, reading: &str) -> QueryPlan {
    let plan = QueryPlan::from_tagged(&tagged(reading), &[], &[], &[], |word| {
        searcher.describes_street(word)
    })
    .expect("plan");
    searcher.with_number_forms(plan).expect("number forms")
}

pub(super) fn street_summary() -> Summary {
    Summary {
        id: "osm:way:1".to_string(),
        layer: "street".to_string(),
        name: "Blue Door".to_string(),
        label: "Blue Door".to_string(),
        address: Address::default(),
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
        point: None,
        source: Source {
            dataset: "osm".to_string(),
            object_type: Some(ObjectType::Way),
            object_id: Some(1),
            derived_from: None,
            record_count: None,
        },
    }
}

pub(super) fn hit_ids(hits: &[TextSearchHit]) -> Vec<&str> {
    hits.iter().map(|hit| hit.record.id.as_str()).collect()
}

pub(super) fn address_record(
    id: &str,
    number: &str,
    street: &str,
    locality: Option<&str>,
    postcode: Option<&str>,
) -> AddressRecord {
    let object_id = id
        .strip_prefix("osm:node:")
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(1);
    AddressRecord {
        building: None,
        access: Vec::new(),
        disputed: false,
        street_postcodes: Vec::new(),
        address: AddressComponents {
            block_number_len: None,
            areas: Vec::new(),
            number: number.to_string(),
            street: Some(street.to_string()),
            place: None,
            unit: None,
            locality: locality.map(str::to_string),
            region: None,
            postcode: postcode.map(str::to_string),
            country: None,
        },
        geometry: point_geometry(-79.0, 43.0),
        location_precision: LocationPrecision::Point,
        source: SourceProvenance {
            dataset: "osm".to_string(),
            object_type: ObjectType::Node,
            object_id,
            tags: Some(BTreeMap::new()),
        },
    }
}

pub(super) fn street_record(id: &str, label: &str) -> StreetRecord {
    let object_id = id
        .strip_prefix("osm:way:")
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(9);
    StreetRecord {
        other_ways: Default::default(),
        road_class: crate::record::RoadClass::Residential,
        alt_names: Vec::new(),
        locality: None,
        name: label.to_string(),
        geometry: point_geometry(-79.0, 43.0),
        representative_point: [-79.0, 43.0],
        source: SourceProvenance {
            dataset: "osm".to_string(),
            object_type: ObjectType::Way,
            object_id,
            tags: Some(BTreeMap::new()),
        },
    }
}

pub(super) fn write_located(
    writer: &mut Writer,
    record: AddressRecord,
    at: [f64; 2],
    context: Option<crate::pack::RecordContext>,
) -> RecordId {
    writer
        .write(&located(record, at).into(), context)
        .expect("address")
}

pub(super) fn located(mut record: AddressRecord, [lon, lat]: [f64; 2]) -> AddressRecord {
    record.geometry = point_geometry(lon, lat);
    record
}

pub(super) fn poi(object_id: i64, name: &str, category: &str, [lon, lat]: [f64; 2]) -> PoiRecord {
    PoiRecord {
        alt_names: Vec::new(),
        name: name.to_string(),
        category: category.to_string(),
        address: None,
        geometry: point_geometry(lon, lat),
        location_precision: LocationPrecision::Point,
        source: SourceProvenance::osm(ObjectType::Node, object_id),
        prominence: Default::default(),
        wikidata: None,
        brand: None,
        details: None,
        gers_aliases: Vec::new(),
        aliases: Vec::new(),
    }
}

pub(super) fn place_record(
    name: &str,
    place_type: &str,
    [lon, lat]: [f64; 2],
    source: SourceProvenance,
) -> crate::record::PlaceRecord {
    crate::record::PlaceRecord {
        alt_names: Vec::new(),
        name: name.to_string(),
        place_type: place_type.to_string(),
        geometry: point_geometry(lon, lat),
        source,
        prominence: Default::default(),
        wikidata: None,
    }
}

pub(super) fn queen_street_line() -> geojson::Geometry {
    geojson::Geometry::new(geojson::GeometryValue::LineString {
        coordinates: vec![vec![-79.0, 43.0].into(), vec![-79.0, 43.001].into()],
    })
}

pub(super) fn interpolation(
    street: &str,
    kind: &str,
    [start, end]: [u32; 2],
    way_id: i64,
) -> crate::record::InterpolationRecord {
    crate::record::InterpolationRecord {
        address: crate::record::InterpolationAddressComponents {
            street: Some(street.to_string()),
            place: None,
            locality: None,
            region: None,
            postcode: None,
            country: None,
        },
        interpolation: crate::record::InterpolationRange {
            kind: kind.to_string(),
            start,
            end,
            step: 2,
        },
        anchor_node_ids: [start.into(), end.into()],
        geometry: queen_street_line(),
        representative_point: [-79.0, 43.0005],
        source: SourceProvenance::osm(ObjectType::Way, way_id),
    }
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "a test fills an optional context with it"
)]
pub(super) fn chain(
    tiers: &[(crate::record::PlaceLayer, RecordId)],
) -> Option<crate::pack::RecordContext> {
    Some(crate::pack::RecordContext {
        admin_context: crate::context::AdminContextTuple::from_tiers(tiers.iter().copied()),
        ..Default::default()
    })
}

pub(super) fn line(lon: f64, lats: [f64; 2]) -> geojson::Geometry {
    geojson::Geometry::new(geojson::GeometryValue::LineString {
        coordinates: vec![vec![lon, lats[0]].into(), vec![lon, lats[1]].into()],
    })
}

pub(super) fn tagged(text: &str) -> Vec<Tagged> {
    text.split_whitespace()
        .map(|pair| {
            let (token, label) = pair.split_once('/').expect("word/label");
            Tagged {
                token: token.to_string(),
                label: Label::from_name(label).expect("label"),
            }
        })
        .collect()
}

pub(super) fn place(
    writer: &mut Writer,
    layer: crate::record::PlaceLayer,
    name: &str,
    object_type: ObjectType,
    object_id: i64,
    [lon, lat]: [f64; 2],
    context: Option<crate::pack::RecordContext>,
) -> RecordId {
    writer
        .write(
            &crate::record::Record::Place(
                layer,
                place_record(
                    name,
                    "boundary",
                    [lon, lat],
                    SourceProvenance::osm(object_type, object_id),
                ),
            ),
            context,
        )
        .expect("place")
}

pub(super) fn boundary(
    writer: &mut Writer,
    layer: crate::record::PlaceLayer,
    name: &str,
    object_id: i64,
    at: [f64; 2],
    context: Option<crate::pack::RecordContext>,
) -> RecordId {
    place(
        writer,
        layer,
        name,
        ObjectType::Relation,
        object_id,
        at,
        context,
    )
}

pub(super) fn street_at(id: &str, name: &str, [lon, lat]: [f64; 2]) -> StreetRecord {
    let mut street = street_record(id, name);
    street.geometry = point_geometry(lon, lat);
    street.representative_point = [lon, lat];
    street
}
