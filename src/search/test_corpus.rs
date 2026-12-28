use crate::pack::fixture::PackFixture;
use std::{collections::BTreeMap, sync::LazyLock};

use super::rank_window::{MAX_RANK_WINDOW, TIE_WINDOW};
use super::*;
use crate::geo::point_geometry;
use crate::{
    feature_properties::Address,
    pack::Source,
    record::{
        AddressComponents, AddressRecord, DerivedSourceProvenance, LocationPrecision, ObjectType,
        PostcodeRecord, Prominence, SourceProvenance, StreetRecord,
    },
    test_support::TempDir,
    text_index::PostcodeAreas,
    util::random::SplitMix64,
};

pub(crate) fn corpus(name: &str, write: impl FnOnce(&mut PackFixture)) -> TempDir {
    let dir = TempDir::new(name);
    let mut writer = PackFixture::create(&dir).expect("writer");
    write(&mut writer);
    writer.finish().expect("finish");
    dir
}

pub(super) static RANKING: LazyLock<TempDir> =
    LazyLock::new(|| corpus("search-ranking", write_ranking));

fn write_ranking(writer: &mut PackFixture) {
    let mut prince = address_record("osm:node:1", "342", "Prince Albert Street", None, None);
    prince.geometry = point_geometry(-75.6, 45.4);
    let mut way = address_record("osm:node:9", "342", "Albert Street", None, None);
    way.source.object_type = ObjectType::Way;
    let apart = |mut record: AddressRecord, lon: f64| {
        record.geometry = point_geometry(lon, 44.0);
        record
    };
    for record in [
        prince,
        apart(way, -75.0),
        apart(
            address_record("osm:node:7", "342", "Albert Street", None, None),
            -75.1,
        ),
        apart(
            address_record("osm:node:5", "342", "Albert Street", None, None),
            -75.2,
        ),
    ] {
        writer.add(&record.into(), None).expect("write");
    }

    let mut disputed = address_record("osm:node:15", "77", "Dunmore Avenue", None, None);
    disputed.disputed = true;
    for record in [
        apart(disputed, -75.3),
        apart(
            address_record("osm:node:17", "77", "Dunmore Avenue", None, None),
            -75.4,
        ),
    ] {
        writer.add(&record.into(), None).expect("write");
    }

    for index in 1..=40 {
        let mut street = street_record(&format!("osm:way:{}", 100 + index), "Tamarack Road");
        let lon = -100.0 + f64::from(index);
        street.geometry = point_geometry(lon, 45.0);
        street.representative_point = [lon, 45.0];
        writer.add(&street.into(), None).expect("street");
    }
    let prince = address_record("osm:node:21", "342", "Prince Regent Street", None, None);
    write_located(writer, prince, [-60.0, 45.0], None);
    let regent = address_record("osm:node:22", "342", "Regent Street", None, None);
    write_located(writer, regent, [-120.0, 45.0], None);

    for index in 1..=60 {
        writer
            .add(
                &street_record(&format!("osm:way:{}", 300 + index), "Richmond Road").into(),
                None,
            )
            .expect("road");
    }
    for (object_id, place_type) in [(101, "hamlet"), (102, "town")] {
        writer
            .add(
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
    writer.add(&upper.into(), None).expect("upper");
    writer
        .add(&street_record("osm:way:202", "Kent Street").into(), None)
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
    let far = address_record("osm:node:39", "2", "Birch Road", Some("Farholm"), None);
    write_located(writer, far, [10.0, 50.0], None);
}

pub(super) static NUMBERS: LazyLock<TempDir> = LazyLock::new(|| {
    let dir = TempDir::new("search-numbers");
    let mut writer = PackFixture::create(&dir).expect("writer");
    let street = write_numbers(&mut writer);
    finish_with_ranges(
        writer,
        vec![crate::tiger::Range {
            street,
            from: 2,
            to: 98,
            start: 0.0,
            end: 1.0,
            zip: Some(2852),
            line: 820,
            step: 2,
            side: b'L',
        }],
    );
    dir
});

fn finish_with_ranges(writer: PackFixture, ranges: Vec<crate::tiger::Range>) {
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
    let ranges = crate::tiger::encode(ranges).expect("ranges");
    pack.add_section(crate::tiger::SECTION, crate::tiger::VERSION, &ranges)
        .expect("TIGER section");
    pack.publish().expect("publish");
}

fn write_numbers(writer: &mut PackFixture) -> RowIndex {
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
    street.language_names = in_languages(&[("mi", "Te Tiriti o Wellesley")]);
    writer.add(&street.into(), None).expect("street");
    writer
        .add(
            &interpolation("Wellesley Street", "even", [2, 98], 620).into(),
            None,
        )
        .expect("interpolation");
    writer
        .add(
            &address_record("osm:node:610", "10", "Wellesley Street", None, None).into(),
            None,
        )
        .expect("address");

    let mut street = |id: &str, name: &str, lon: f64| {
        let mut street = street_record(id, name);
        street.geometry = line(lon, [46.0, 46.01]);
        street.representative_point = [lon, 46.005];
        if name == "Bayview Avenue" {
            street.language_names = in_languages(&[("fr", "Avenue Bayview")]);
        }
        writer.add(&street.into(), None).expect("street");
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

    for (index, (id, number, street)) in [
        ("osm:node:1111", "18", "Ломоносовский проспект"),
        ("osm:node:1112", "18", "улица Космонавтов"),
        ("osm:node:1113", "3", "Ореховый бульвар"),
        ("osm:node:1114", "3", "улица Кутузова"),
    ]
    .into_iter()
    .enumerate()
    {
        let record = address_record(id, number, street, Some("Москва"), None);
        let point = [37.5 + index as f64 * 0.01, 55.7];
        write_located(writer, record, point, None);
    }

    for (id, number, street, point) in [
        ("osm:node:1127", "9", "проспект Мира", [37.62, 55.8]),
        ("osm:node:1128", "9", "улица Мира", [37.63, 55.8]),
    ] {
        let record = address_record(id, number, street, Some("Москва"), None);
        write_located(writer, record, point, None);
    }
    writer
        .add(
            &street_at("osm:way:1133", "Ореховый бульвар", [37.52, 55.7]).into(),
            None,
        )
        .expect("street");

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

    for (index, (id, number)) in [
        ("osm:node:1251", "бл. 47"),
        ("osm:node:1252", "бл. 10"),
        ("osm:node:1253", "бл48"),
    ]
    .into_iter()
    .enumerate()
    {
        let mut record = address_record(id, number, "", Some("София"), None);
        record.address.street = None;
        record.address.place = Some("ж.к. Илинден".to_string());
        let point = [23.29 + index as f64 * 0.001, 42.70];
        write_located(writer, record, point, None);
    }
    let decoy = address_record("osm:node:1254", "47", "Илинден", Some("Рилци"), None);
    write_located(writer, decoy, [23.10, 41.99], None);
    let numbered = address_record("osm:node:1255", "No 20", "Jalan Stesen", None, None);
    write_located(writer, numbered, [101.69, 3.15], None);
    let plain = address_record("osm:node:1256", "20", "Jalan Stesen", None, None);
    write_located(writer, plain, [103.74, 1.48], None);
    let mut estate = address_record("osm:node:1257", "бл. 512", "", Some("София"), None);
    estate.address.street = None;
    estate.address.place = Some("ж.к. Люлин 5".to_string());
    write_located(writer, estate, [23.26, 42.72], None);
    let elsewhere = address_record("osm:node:1258", "No 14", "Jalan Stesen", None, None);
    write_located(writer, elsewhere, [101.70, 3.15], None);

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
        writer.add(&record.into(), None).expect("address");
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
        writer.add(&record, None).expect("descriptors");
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
        .add(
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

pub(super) static ABBREVIATED: LazyLock<TempDir> = LazyLock::new(|| {
    corpus("search-abbreviated", |writer| {
        for (id, number, street, town, point) in [
            (
                "osm:node:1122",
                "7",
                "улица Победы",
                "Москва",
                [37.61, 55.8],
            ),
            (
                "osm:node:1121",
                "7",
                "пр-кт Победы",
                "Москва",
                [37.60, 55.8],
            ),
            (
                "osm:node:1124",
                "5",
                "Strada Decebal",
                "București",
                [26.13, 44.4],
            ),
            (
                "osm:node:1123",
                "5",
                "B-dul Decebal",
                "București",
                [26.12, 44.4],
            ),
            (
                "osm:node:1125",
                "5",
                "Calle Le Corbusier",
                "Madrid",
                [-3.70, 40.4],
            ),
            (
                "osm:node:1126",
                "5",
                "Calle Corbusier",
                "Madrid",
                [-3.71, 40.4],
            ),
        ] {
            let record = address_record(id, number, street, Some(town), None);
            write_located(writer, record, point, None);
        }
        for (id, street, point) in [
            ("osm:way:1131", "пр-кт Победы", [37.60, 55.8]),
            ("osm:way:1132", "улица Победы", [37.61, 55.8]),
            ("osm:way:1134", "Ломоносовский проспект", [37.50, 55.7]),
        ] {
            writer
                .add(&street_at(id, street, point).into(), None)
                .expect("street");
        }
    })
});

fn in_languages(names: &[(&str, &str)]) -> pack::LanguageNames {
    names
        .iter()
        .map(|(code, name)| (code.to_string(), name.to_string()))
        .collect()
}

fn write_tiger_street(writer: &mut PackFixture) -> RowIndex {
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
    road.language_names = in_languages(&[("en", "Queen Street West"), ("zh", "皇后西街")]);
    road.geometry = line(at[0], [at[1], at[1] + 0.001]);
    road.representative_point = [at[0], at[1] + 0.0005];
    writer
        .add(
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

fn write_postcodes(writer: &mut PackFixture) {
    for (id, street) in [
        ("osm:node:38551", "Boulevard Saint Martin"),
        ("osm:node:38552", "Boulevard Sainte Marie"),
    ] {
        let record = address_record(id, "24", street, Some("Belleville"), None);
        write_located(writer, record, [2.34, 48.85], None);
    }
    writer
        .add(
            &address_record("osm:node:1", "10", "Gerrard Street", None, Some("M5V 1A1")).into(),
            None,
        )
        .expect("write");

    let write_street = |writer: &mut PackFixture, id: &str, lon: f64, postcode: &str| {
        let record = address_record(id, "10", "King Street", None, None);
        write_located(writer, record, [lon, 43.0], None);
        writer
            .add(&postcode_record(postcode, None, [lon + 0.001, 43.0]), None)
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
        .add(&postcode_record("3902", None, [-76.15, 30.0]), None)
        .expect("postcode");
    for id in 1..=12 {
        writer
            .add(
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
        .add(&postcode_record("J0J 1K0", None, [-76.881, 45.631]), None)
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
            .add(&postcode_record(code, Some(country), [lon, lat]), None)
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
            .add(&postcode_record(code, None, [lon, 38.65]), None)
            .expect("postcode");
    }
    let mut east = address_record("osm:node:501", "1161", "Dundas Street East", None, None);
    east.street_postcodes = vec!["M4M 1L2".to_string(), "M4M 1L5".to_string()];
    east.geometry = point_geometry(-79.3334, 38.65);
    let mut west = address_record("osm:node:502", "1161", "Dundas Street West", None, None);
    west.street_postcodes = vec!["M6J 1H9".to_string(), "M6J 1J2".to_string()];
    west.geometry = point_geometry(-79.4255, 38.65);
    for record in [east, west] {
        writer.add(&record.into(), None).expect("address");
    }

    let border = address_record("osm:node:601", "5", "Line Road", None, None);
    write_located(writer, border, [-70.0, 43.0], None);
    for index in 0..20 {
        writer
            .add(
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
        .add(&postcode_record("E4E 1E1", None, [-69.9, 43.0]), None)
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
        writer.add(&record.into(), None).expect("address");
    }

    let mut elsewhere = address_record("osm:node:801", "8", "High Street", None, Some("7018"));
    elsewhere.geometry = point_geometry(147.4, -42.9);
    let street = street_at("osm:way:802", "High Street", [146.65, -41.52]);
    writer.add(&elsewhere.into(), None).expect("address");
    writer.add(&street.into(), None).expect("street");

    writer.set_postcode_areas(PostcodeAreas::new([
        ("S5C 1A1".to_string(), [-79.0, 43.0005]),
        ("S8V 1A1".to_string(), [-79.5, 43.6]),
    ]));
    let elsewhere = address_record("osm:node:901", "23", "Victoria Street", None, None);
    write_located(writer, elsewhere, [-79.5, 43.6], None);
    writer
        .add(
            &interpolation("Victoria Street", "odd", [1, 99], 920).into(),
            None,
        )
        .expect("range");
    let mut elm = street_record("osm:way:930", "Elm Street");
    elm.geometry = queen_street_line();
    elm.representative_point = [-79.0, 43.0005];
    writer.add(&elm.into(), None).expect("street");
    let number = address_record("osm:node:904", "7", "Elm Street", None, None);
    write_located(writer, number, [-79.5, 43.6], None);
    let atlantis = address_record("osm:node:905", "1", "Ocean Drive", Some("Atlantis"), None);
    write_located(writer, atlantis, [-60.0, 30.0], None);
}

pub(super) static PLACES: LazyLock<TempDir> =
    LazyLock::new(|| corpus("search-places", write_places));

fn write_places(writer: &mut PackFixture) {
    use crate::record::{PlaceLayer, PlaceRecord, PoiRecord, Record};

    let township = writer
        .add(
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
        .add(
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
        .add(
            &fire_station(104, "Lowther Avenue Parkette", Some(parkette_address)).into(),
            None,
        )
        .expect("parkette");

    let mut street = street_record("osm:way:201", "Walmer Road");
    street.geometry = queen_street_line();
    writer.add(&street.into(), None).expect("street");
    writer
        .add(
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
        writer.add(&record.into(), None).expect("poi");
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
        writer.add(&street.into(), None).expect("street");
    }
    for id in 10_002..=(10_001 + NAMED_PLACES_WINDOW as i64) {
        writer
            .add(&cafe(id, Prominence::default()), None)
            .expect("cafe");
    }
    writer
        .add(&city(10_001, Prominence::default()), None)
        .expect("benin");
    writer.add(&city(19_999, known), None).expect("france");
    writer.add(&cafe(19_998, known), None).expect("known cafe");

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
        writer.add(&record, None).expect("record");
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
        writer.add(&record, None).expect("poi");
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
        writer.add(&record.into(), None).expect("cafe");
    }

    for record in [
        poi(701, "Apotheek Dam", "amenity:pharmacy", [4.89, 52.37]),
        poi(702, "Pharmacy Neumann", "amenity:pharmacy", [4.71, 52.01]),
        poi(703, "Pharmacy", "amenity:pharmacy", [6.57, 51.33]),
        poi(704, "Etos", "shop:chemist", [4.89, 52.37]),
        poi(705, "Pharmacy Cafe", "amenity:cafe", [4.89, 52.371]),
        poi(706, "Snackbar", "amenity:fast_food", [4.891, 52.37]),
    ] {
        writer.add(&record.into(), None).expect("poi");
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
        .add(&town(ObjectType::Node, known), None)
        .expect("node");
    let boundary = writer
        .add(&town(ObjectType::Relation, Prominence::default()), None)
        .expect("boundary");
    extents.push((
        boundary,
        crate::geo::Extent::from_sides([-717_900_000, 415_000_000, -715_000_000, 416_000_000]),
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
        .add(&station(ObjectType::Node, "Providence"), None)
        .expect("node");
    let building = writer
        .add(&station(ObjectType::Way, "Union Station Providence"), None)
        .expect("building");
    extents.push((
        building,
        crate::geo::Extent::from_sides([-714_200_000, 418_100_000, -714_000_000, 418_300_000]),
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
        .add(&town(1001, [4.89, 52.37], known), None)
        .expect("netherlands");
    writer
        .add(&town(1002, [-111.3, 45.8], Prominence::default()), None)
        .expect("montana");

    writer
        .add(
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
    writer.add(&queen.into(), None).expect("street");

    let mut dental = address_record(
        "osm:node:1201",
        "300",
        "St. Clair Avenue West",
        Some("Toronto"),
        None,
    );
    dental.geometry = point_geometry(-81.0, 44.0);
    writer
        .add(&dental.clone().into(), None)
        .expect("dental address");
    writer
        .add(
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
        writer.add(&record.into(), None).expect("place");
    }
    writer
        .add(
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

fn write_autocomplete(writer: &mut PackFixture) {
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
        writer.add(&record.into(), None).expect("poi");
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
        .add(
            &poi(2003, "Pier 39", "tourism:attraction", [-122.41, 37.81]).into(),
            None,
        )
        .expect("poi");
    for (id, number, street, town, point) in [
        ("osm:node:2005", "1", "3e Esweg", "Wierden", [6.57, 52.36]),
        ("osm:node:2006", "1", "1e Esweg", "Wierden", [6.58, 52.36]),
        (
            "osm:node:2007",
            "18",
            "Rozengaard 14",
            "Lelystad",
            [5.5, 52.5],
        ),
        (
            "osm:node:2008",
            "1",
            "Rozengaard 18",
            "Lelystad",
            [5.51, 52.5],
        ),
    ] {
        let record = address_record(id, number, street, Some(town), None);
        write_located(writer, record, point, None);
    }
    for (id, number, postcode, lon) in [
        ("osm:node:2009", "1.1", Some("5330"), 8.29),
        ("osm:node:2010", "1", None, 8.291),
    ] {
        let record = address_record(id, number, "Bahnhofstrasse", Some("Zurzach"), postcode);
        write_located(writer, record, [lon, 47.59], None);
    }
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
        writer.add(&far.into(), None).expect("far");
    }
    writer
        .add(&poi(4001, "Greggs", cafe, [13.40, 52.52]).into(), None)
        .expect("near");

    writer
        .add(&poi(5001, "Alki Point", cafe, [-87.26, 34.74]).into(), None)
        .expect("far");
    writer
        .add(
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
        .add(&town(6001, "Paris", [2.35, 48.86], known), None)
        .expect("paris");
    writer
        .add(
            &town(6002, "Moxee", [-96.3, 33.3], Prominence::default()),
            None,
        )
        .expect("moxee");
    for (object_id, name) in [(6003, "Paris Bakery"), (6004, "Moxee Grocery")] {
        writer
            .add(
                &poi(object_id, name, "shop:bakery", [-102.34, 47.61]).into(),
                None,
            )
            .expect("shop");
    }

    writer
        .add(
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
    writer.add(&street.into(), None).expect("street");

    for (object_id, name) in [(9001, "Blackbirds"), (9002, "Gasworks Harbor Market")] {
        writer
            .add(&poi(object_id, name, cafe, [-117.34, 47.61]).into(), None)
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
        writer.add(&record.into(), None).expect("poi");
    }
    let house = address_record("osm:node:10005", "10", "King Street", Some("Toronto"), None);
    write_located(writer, house, [-127.35, 47.62], None);

    writer
        .add(&poi(11001, "Moonbuks", cafe, [127.02, 37.62]).into(), None)
        .expect("far");
    for object_id in 11002..11005 {
        writer
            .add(
                &poi(object_id, "Moonbucks", cafe, [-92.34, 47.61]).into(),
                None,
            )
            .expect("near");
    }

    for (object_id, name) in [(12001, "Sunbuks"), (12002, "Sunbucks"), (12003, "Sunbucks")] {
        writer
            .add(&poi(object_id, name, cafe, [129.0, 35.0]).into(), None)
            .expect("far");
    }
    let road = street_at("osm:way:12004", "Sunbucks Road", [-84.0, 40.0]);
    writer.add(&road.into(), None).expect("street");

    let street_name = "Haynes Street Southwest";
    let mut street = street_record("osm:way:13001", street_name);
    street.geometry = line(-84.4, [33.75, 33.76]);
    street.representative_point = [-84.4, 33.755];
    writer.add(&street.into(), None).expect("street");
    for (id, number, lat) in [
        ("osm:node:13011", "181", 33.751),
        ("osm:node:13012", "197", 33.753),
    ] {
        let record = address_record(id, number, street_name, Some("Atlanta"), Some("30313"));
        write_located(writer, record, [-84.4001, lat], None);
    }

    for (id, street) in [
        ("osm:node:14051", "Queen Street Crescent"),
        ("osm:node:14052", "Queen Street East"),
    ] {
        let wrong = address_record(id, "12", street, Some("Toronto"), None);
        write_located(writer, wrong, [-79.05, 43.05], None);
    }
    let mut queen = interpolation("Queen Street West", "even", [2, 98], 14020);
    queen.address.locality = Some("Toronto".to_string());
    writer.add(&queen.into(), None).expect("interpolation");
    writer
        .add(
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
    writer.add(&distant.into(), None).expect("distant address");
}

pub(super) fn assert_labels_once(hits: &[TextSearchHit]) {
    for (at, hit) in hits.iter().enumerate() {
        assert!(
            hit.record.layer != Layer::Address.as_str()
                || !hits[..at]
                    .iter()
                    .any(|held| held.record.layer == hit.record.layer
                        && held.record.label == hit.record.label),
            "{} is listed twice",
            hit.record.label
        );
    }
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
            query_words: &QueryWords::new(&plan.text()),
            filters: Filters::default(),
            focus: None,
            limit: 5,
        };
        let stated = searcher
            .judging()
            .placer()
            .resolve(plan, &[])
            .expect("stated places");
        let Judged {
            hits,
            contradicted: kept,
            ..
        } = searcher
            .search_plan(
                plan,
                &stated,
                attempt,
                &search,
                &Request::new(Budget::DEFAULT),
                &mut |_| Ok(true),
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
    searcher
        .queries()
        .with_number_forms(plan)
        .expect("number forms")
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

pub(crate) fn address_record(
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

pub(crate) fn street_record(id: &str, label: &str) -> StreetRecord {
    let object_id = id
        .strip_prefix("osm:way:")
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(9);
    StreetRecord {
        language_names: Vec::new(),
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

pub(crate) fn write_located(
    writer: &mut PackFixture,
    record: AddressRecord,
    at: [f64; 2],
    context: Option<crate::pack::RecordContext>,
) -> RowIndex {
    writer
        .add(&located(record, at).into(), context)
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

fn queen_street_line() -> geojson::Geometry {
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
pub(crate) fn chain(
    tiers: &[(crate::record::PlaceLayer, RowIndex)],
) -> Option<crate::pack::RecordContext> {
    Some(crate::pack::RecordContext {
        admin_context: crate::record::context::AdminContextTuple::from_tiers(tiers.iter().copied()),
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

pub(crate) fn place(
    writer: &mut PackFixture,
    layer: crate::record::PlaceLayer,
    name: &str,
    object_type: ObjectType,
    object_id: i64,
    [lon, lat]: [f64; 2],
    context: Option<crate::pack::RecordContext>,
) -> RowIndex {
    writer
        .add(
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
    writer: &mut PackFixture,
    layer: crate::record::PlaceLayer,
    name: &str,
    object_id: i64,
    at: [f64; 2],
    context: Option<crate::pack::RecordContext>,
) -> RowIndex {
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

pub(super) static AREAS: LazyLock<TempDir> = LazyLock::new(|| corpus("search-areas", write_areas));

pub(super) fn write_areas(writer: &mut PackFixture) {
    let mut names = HashMap::new();
    write_variants(writer, &mut names);
    write_unconfirmed_neighbourhood(writer);
    write_named_localities(writer, &mut names);
    write_community(writer, &mut names);
    write_partial_town(writer);
    write_county(writer, &mut names);
    write_any_area(writer, &mut names);
    write_countries(writer, &mut names);
    write_postal_towns(writer, &mut names);
    write_locality_runs(writer, &mut names);
    write_known_towns(writer, &mut names);
    write_matched(writer, &mut names);
}

pub(super) fn extend_context_names<'a>(
    writer: &mut PackFixture,
    names: &mut HashMap<RowIndex, Vec<String>>,
    more: impl IntoIterator<Item = (RowIndex, &'a str)>,
) {
    names.extend(
        more.into_iter()
            .map(|(id, name)| (id, vec![name.to_string()])),
    );
    writer.set_context_names(names.clone());
}

pub(super) fn write_variants(writer: &mut PackFixture, names: &mut HashMap<RowIndex, Vec<String>>) {
    use crate::record::{PlaceLayer, Record};

    let at = [-100.0, 20.0];
    let mut locality = |name: &str, object_id: i64| {
        writer
            .add(
                &Record::Place(
                    PlaceLayer::Locality,
                    place_record(
                        name,
                        "city",
                        at,
                        SourceProvenance::osm(ObjectType::Node, object_id),
                    ),
                ),
                None,
            )
            .expect("locality")
    };
    let guelph = locality("Guelph", 1100);
    let brampton = locality("Brampton", 1101);
    extend_context_names(writer, names, [(guelph, "Guelph"), (brampton, "Brampton")]);
    let in_locality = |record_id| chain(&[(PlaceLayer::Locality, record_id)]);
    write_located(
        writer,
        address_record("osm:node:1001", "10", "King St W", None, None),
        at,
        in_locality(guelph),
    );
    write_located(
        writer,
        address_record("osm:node:1002", "10", "King Street West", None, None),
        at,
        in_locality(brampton),
    );
}

pub(super) static BASICS: LazyLock<TempDir> =
    LazyLock::new(|| corpus("search-basics", write_basics));

pub(super) fn write_basics(writer: &mut PackFixture) {
    for record in [
        address_record(
            "osm:node:1",
            "10",
            "King Street",
            Some("Toronto"),
            Some("M5V 1A1"),
        ),
        address_record("osm:node:2", "20", "Queen Street", Some("Toronto"), None),
        address_record(
            "osm:node:11",
            "10",
            "Dufferin Street",
            Some("Toronto"),
            None,
        ),
        address_record("osm:node:21", "10", "Spadina Avenue", Some("Toronto"), None),
        address_record(
            "osm:node:31",
            "221",
            "Baker Street",
            Some("London"),
            Some("NW1 6XE"),
        ),
        address_record("osm:node:41", "10", "Bloor Street", None, None),
    ] {
        writer.add(&record.into(), None).expect("address");
    }
    for (id, name) in [
        ("osm:way:19", "Dufferin Street"),
        ("osm:way:29", "Spadina Avenue"),
        ("osm:way:49", "Bloor Street"),
    ] {
        writer
            .add(&street_record(id, name).into(), None)
            .expect("street");
    }
    writer
        .add(
            &PostcodeRecord {
                postcode: "V6B".to_string(),
                country: None,
                geometry: point_geometry(-123.1, 49.28),
                source: DerivedSourceProvenance::osm_address_records(2),
            }
            .into(),
            None,
        )
        .expect("write postcode");
}

pub(super) fn write_unconfirmed_neighbourhood(writer: &mut PackFixture) {
    for (id, number, city, neighbourhood) in [
        ("osm:node:2041", "182", "Maridale", None),
        ("osm:node:2042", "184", "Maridale", Some("Riverbend")),
        ("osm:node:2043", "182", "Old Market", None),
    ] {
        let mut address = located(
            address_record(id, number, "Pedro Street", Some(city), None),
            [-105.0, 20.0],
        );
        if let Some(neighbourhood) = neighbourhood {
            address.address.areas.push(neighbourhood.to_string());
        }
        writer.add(&address.into(), None).expect("address");
    }
}

pub(super) fn write_named_localities(
    writer: &mut PackFixture,
    names: &mut HashMap<RowIndex, Vec<String>>,
) {
    use crate::record::{InterpolationRecord, PlaceLayer, Record};

    let at = [-110.0, 20.0];
    let mut locality = |name: &str, object_id: i64| {
        writer
            .add(
                &Record::Place(
                    PlaceLayer::Locality,
                    place_record(
                        name,
                        "city",
                        at,
                        SourceProvenance::osm(ObjectType::Relation, object_id),
                    ),
                ),
                None,
            )
            .expect("locality")
    };
    let toronto = locality("Toronto", 3100);
    let st_catharines = locality("St. Catharines", 3101);
    extend_context_names(
        writer,
        names,
        [(toronto, "Toronto"), (st_catharines, "St. Catharines")],
    );
    let in_locality = |record_id| chain(&[(PlaceLayer::Locality, record_id)]);
    write_located(
        writer,
        address_record("osm:node:3001", "182", "Baldwin Street", None, None),
        at,
        None,
    );
    writer
        .add(
            &InterpolationRecord {
                geometry: line(at[0], [at[1], at[1] + 0.001]),
                representative_point: [at[0], at[1] + 0.0005],
                ..interpolation("Baldwin Street", "even", [100, 200], 3020)
            }
            .into(),
            in_locality(toronto),
        )
        .expect("baldwin range in toronto");
    write_located(
        writer,
        address_record(
            "osm:node:3003",
            "2228",
            "Gibraltar Road",
            Some("Kingston"),
            None,
        ),
        at,
        None,
    );
    writer
        .add(
            &street_at("osm:way:3040", "Kingston Road", at).into(),
            in_locality(toronto),
        )
        .expect("kingston road");
    write_located(
        writer,
        address_record("osm:node:3005", "99", "Queen Street", None, None),
        at,
        None,
    );
    writer
        .add(
            &street_at("osm:way:3050", "Queen Street", at).into(),
            in_locality(toronto),
        )
        .expect("queen street");
    write_located(
        writer,
        address_record("osm:node:3006", "5", "Geneva Street", None, None),
        at,
        in_locality(st_catharines),
    );
}

pub(super) fn write_community(
    writer: &mut PackFixture,
    names: &mut HashMap<RowIndex, Vec<String>>,
) {
    use crate::record::{PlaceLayer, Record};

    let huron_east = writer
        .add(
            &Record::Place(
                PlaceLayer::Locality,
                place_record(
                    "Huron East",
                    "admin_level:8",
                    [-81.4, 43.5],
                    SourceProvenance::osm(ObjectType::Relation, 4001),
                ),
            ),
            None,
        )
        .expect("municipality");
    extend_context_names(writer, names, [(huron_east, "Huron East")]);
    let at = [-120.0, 20.0];
    write_located(
        writer,
        address_record("osm:node:4003", "1", "The Square", Some("Goderich"), None),
        at,
        None,
    );
    write_located(
        writer,
        address_record(
            "osm:node:4002",
            "18",
            "Main Street South",
            Some("Seaforth"),
            None,
        ),
        at,
        chain(&[(PlaceLayer::Locality, huron_east)]),
    );
}

pub(super) fn write_partial_town(writer: &mut PackFixture) {
    write_located(
        writer,
        address_record(
            "osm:node:5001",
            "60",
            "Crompton Avenue",
            Some("West Warwick"),
            None,
        ),
        [-115.0, 20.0],
        None,
    );
}

pub(super) fn write_county(writer: &mut PackFixture, names: &mut HashMap<RowIndex, Vec<String>>) {
    use crate::record::{PlaceLayer, Record};

    let mut area = |layer: PlaceLayer, name: &str, object_id: i64| {
        let id = writer
            .add(
                &Record::Place(
                    layer,
                    place_record(
                        name,
                        "admin_level:6",
                        [-71.5, 41.9],
                        SourceProvenance::osm(ObjectType::Relation, object_id),
                    ),
                ),
                None,
            )
            .expect("area");
        (id, name.to_string())
    };
    let (county, county_name) = area(PlaceLayer::District, "Providence County", 6001);
    let (town, town_name) = area(PlaceLayer::Locality, "Woonsocket", 6002);
    extend_context_names(
        writer,
        names,
        [(county, county_name.as_str()), (town, town_name.as_str())],
    );
    let at = [-125.0, 20.0];
    write_located(
        writer,
        address_record("osm:node:6003", "1", "Social Street", None, None),
        at,
        chain(&[(PlaceLayer::District, county), (PlaceLayer::Locality, town)]),
    );
    write_located(
        writer,
        address_record("osm:node:6004", "7", "Farm Lane", None, None),
        at,
        chain(&[(PlaceLayer::District, county)]),
    );
}

pub(super) fn write_any_area(writer: &mut PackFixture, names: &mut HashMap<RowIndex, Vec<String>>) {
    use crate::record::PlaceLayer;

    let mut area = |layer: PlaceLayer, name: &str, object_id: i64| {
        boundary(writer, layer, name, object_id, [175.28, -37.78], None)
    };
    let hamilton = area(PlaceLayer::Locality, "Hamilton", 7001);
    let dickson = area(PlaceLayer::SubLocality, "Dickson", 7002);
    extend_context_names(
        writer,
        names,
        [(hamilton, "Hamilton"), (dickson, "Dickson")],
    );
    let at = [-130.0, 20.0];
    write_located(
        writer,
        address_record("osm:node:7005", "1", "Jervois Road", Some("Frankton"), None),
        at,
        None,
    );
    let mut te_rapa = located(
        address_record("osm:node:7003", "123", "Crummer Road", None, None),
        at,
    );
    te_rapa.address.areas = vec!["Te Rapa".to_string()];
    writer
        .add(&te_rapa.into(), chain(&[(PlaceLayer::Locality, hamilton)]))
        .expect("stated suburb");
    write_located(
        writer,
        address_record("osm:node:7004", "38", "Archer Street", None, None),
        at,
        chain(&[(PlaceLayer::SubLocality, dickson)]),
    );
}

pub(super) fn answer(searcher: &TextSearcher, reading: &str) -> Vec<String> {
    let plan = reading_plan(searcher, reading);
    answer_plan(searcher, &plan)
        .into_iter()
        .filter(|hit| hit.placement.is_held())
        .map(|hit| hit.record.id)
        .collect()
}

pub(super) fn countries<const N: usize>(
    writer: &mut PackFixture,
    countries: [(&str, &str, i64, [f64; 2]); N],
) -> [RowIndex; N] {
    let ids = countries.map(|(_, name, object_id, at)| {
        boundary(writer, PlaceLayer::Country, name, object_id, at, None)
    });
    writer.set_country_codes(
        ids.iter()
            .zip(countries)
            .map(|(id, (code, ..))| (*id, CountryCode::parse(code).expect("country code")))
            .collect(),
    );
    ids
}

pub(super) fn write_countries(
    writer: &mut PackFixture,
    names: &mut HashMap<RowIndex, Vec<String>>,
) {
    use crate::record::PlaceLayer::{Country, Locality, Region};

    let at = [-83.2, 35.05];
    let [us, canada] = countries(
        writer,
        [
            ("US", "United States", 8001, at),
            ("CA", "Canada", 8002, at),
        ],
    );
    let carolina = boundary(
        writer,
        Region,
        "North Carolina",
        8003,
        at,
        chain(&[(Country, us)]),
    );
    let texas = boundary(writer, Region, "Texas", 8004, at, chain(&[(Country, us)]));
    let ontario = boundary(
        writer,
        Region,
        "Ontario",
        8005,
        at,
        chain(&[(Country, canada)]),
    );
    writer.set_subdivision_codes(HashMap::from([
        (carolina, "US-NC".to_string()),
        (texas, "US-TX".to_string()),
        (ontario, "CA-ON".to_string()),
    ]));
    let in_region = |country, region| chain(&[(Country, country), (Region, region)]);
    let highlands_nc = boundary(
        writer,
        Locality,
        "Highlands",
        8006,
        at,
        in_region(us, carolina),
    );
    let highlands_tx = boundary(
        writer,
        Locality,
        "Highlands",
        8007,
        at,
        in_region(us, texas),
    );
    let addington = boundary(
        writer,
        Locality,
        "Addington Highlands",
        8008,
        at,
        in_region(canada, ontario),
    );
    extend_context_names(
        writer,
        names,
        [
            (us, "United States"),
            (canada, "Canada"),
            (carolina, "North Carolina"),
            (texas, "Texas"),
            (ontario, "Ontario"),
            (highlands_nc, "Highlands"),
            (highlands_tx, "Highlands"),
            (addington, "Addington Highlands"),
        ],
    );
    let in_town = |country, region, locality| {
        chain(&[(Country, country), (Region, region), (Locality, locality)])
    };
    for (id, region, context) in [
        ("osm:node:8010", "NC", in_town(us, carolina, highlands_nc)),
        ("osm:node:8011", "TX", in_town(us, texas, highlands_tx)),
        ("osm:node:8012", "ON", in_town(canada, ontario, addington)),
    ] {
        let mut address = located(
            address_record(id, "134", "North 5th Street", None, None),
            [-135.0, 20.0],
        );
        address.address.region = Some(region.to_string());
        writer.add(&address.into(), context).expect("address");
    }
    writer
        .add(
            &street_at("osm:way:8020", "Main Street", [-135.0, 20.0]).into(),
            in_town(us, texas, highlands_tx),
        )
        .expect("street");
}

pub(super) fn write_postal_towns(
    writer: &mut PackFixture,
    names: &mut HashMap<RowIndex, Vec<String>>,
) {
    use crate::record::PlaceLayer::{District, Locality, Neighbourhood};

    let kingstowne_at = [-80.5, 37.2];
    let kingstowne = boundary(writer, Locality, "Kingstowne", 9001, kingstowne_at, None);
    let peoria = boundary(writer, Locality, "Peoria", 9002, [-89.6, 39.8], None);
    let sefton = boundary(writer, District, "Sefton", 9003, [-3.0, 53.46], None);
    place(
        writer,
        Neighbourhood,
        "Bootle",
        ObjectType::Node,
        9004,
        [-2.99, 53.455],
        None,
    );
    extend_context_names(
        writer,
        names,
        [
            (kingstowne, "Kingstowne"),
            (peoria, "Peoria"),
            (sefton, "Sefton"),
        ],
    );
    write_located(
        writer,
        address_record(
            "osm:node:9010",
            "1",
            "Cedar Street",
            Some("Lorton"),
            Some("22079"),
        ),
        kingstowne_at,
        chain(&[(Locality, kingstowne)]),
    );
    writer
        .add(
            &PostcodeRecord {
                postcode: "22079".to_string(),
                country: None,
                geometry: point_geometry(kingstowne_at[0], kingstowne_at[1]),
                source: DerivedSourceProvenance::osm_address_records(1),
            }
            .into(),
            None,
        )
        .expect("postcode");
    writer
        .add(
            &street_at("osm:way:9020", "Hollyhock Lane", kingstowne_at).into(),
            chain(&[(Locality, kingstowne)]),
        )
        .expect("hollyhock lane");
    write_located(
        writer,
        address_record("osm:node:9011", "5", "Elm Street", None, None),
        [-89.6, 39.8],
        chain(&[(Locality, peoria)]),
    );
    write_located(
        writer,
        address_record("osm:node:9012", "7", "Stanley Road", Some("Bootle"), None),
        [-2.98, 53.45],
        chain(&[(District, sefton)]),
    );
    writer
        .add(
            &street_at("osm:way:9021", "Knowsley Road", [-3.0, 53.46]).into(),
            chain(&[(District, sefton)]),
        )
        .expect("knowsley road");
}

pub(super) fn write_locality_runs(
    writer: &mut PackFixture,
    names: &mut HashMap<RowIndex, Vec<String>>,
) {
    use crate::record::PlaceLayer::{Locality, Neighbourhood};

    let at = [10.6, 47.03];
    let serfaus = boundary(writer, Locality, "Serfaus", 10001, at, None);
    let fiss = boundary(writer, Locality, "Fiss", 10002, at, None);
    let ladis = boundary(writer, Locality, "Ladis", 10003, at, None);
    let dunedin = boundary(writer, Locality, "Dunedin", 10004, at, None);
    let mount_eden = boundary(
        writer,
        Neighbourhood,
        "Mount Eden",
        10005,
        at,
        chain(&[(Locality, dunedin)]),
    );
    extend_context_names(
        writer,
        names,
        [
            (serfaus, "Serfaus"),
            (fiss, "Fiss"),
            (ladis, "Ladis"),
            (dunedin, "Dunedin"),
            (mount_eden, "Mount Eden"),
        ],
    );
    for (id, number, street, context) in [
        (
            "osm:node:10010",
            "15",
            "Dorfbahnstraße",
            chain(&[(Locality, serfaus)]),
        ),
        (
            "osm:node:10011",
            "3",
            "Dorfstraße",
            chain(&[(Locality, fiss)]),
        ),
        (
            "osm:node:10012",
            "5",
            "Dorfstraße",
            chain(&[(Locality, ladis)]),
        ),
        (
            "osm:node:10013",
            "10",
            "Eden Road",
            chain(&[(Locality, dunedin), (Neighbourhood, mount_eden)]),
        ),
        (
            "osm:node:10014",
            "10",
            "Eden Road",
            chain(&[(Locality, dunedin)]),
        ),
    ] {
        write_located(
            writer,
            address_record(id, number, street, None, None),
            [-140.0, 20.0],
            context,
        );
    }
}

pub(super) fn write_known_towns(
    writer: &mut PackFixture,
    names: &mut HashMap<RowIndex, Vec<String>>,
) {
    use crate::record::PlaceLayer::{Locality, Neighbourhood, Region};

    let (auckland_at, wellington_at, christchurch_at) =
        ([174.76, -36.85], [174.776, -41.286], [172.63, -43.53]);
    let mut towns = Vec::new();
    for (object_id, (town, region, at)) in [
        ("Auckland", "Auckland", auckland_at),
        ("Wellington", "Wellington", wellington_at),
        ("Christchurch", "Canterbury", christchurch_at),
    ]
    .into_iter()
    .enumerate()
    {
        let object_id = 11000 + object_id as i64 * 2;
        let region = boundary(writer, Region, region, object_id + 1, at, None);
        let town = boundary(
            writer,
            Locality,
            town,
            object_id + 2,
            at,
            chain(&[(Region, region)]),
        );
        towns.push((region, town));
    }
    let [auckland, wellington, christchurch] = towns[..] else {
        panic!("three towns");
    };
    let in_town =
        |(region, town): (RowIndex, RowIndex)| chain(&[(Region, region), (Locality, town)]);
    place(
        writer,
        Neighbourhood,
        "Ponsonby",
        ObjectType::Node,
        11010,
        [174.745, -36.855],
        in_town(auckland),
    );
    place(
        writer,
        Neighbourhood,
        "Thorndon",
        ObjectType::Node,
        11011,
        [174.775, -41.28],
        in_town(wellington),
    );
    extend_context_names(
        writer,
        names,
        [
            (auckland.0, "Auckland"),
            (auckland.1, "Auckland"),
            (wellington.0, "Wellington"),
            (wellington.1, "Wellington"),
            (christchurch.0, "Canterbury"),
            (christchurch.1, "Christchurch"),
        ],
    );
    for (id, name, at, town) in [
        (
            "osm:way:11020",
            "Ponsonby Road",
            [174.746, -36.855],
            auckland,
        ),
        (
            "osm:way:11021",
            "Lambton Quay",
            [174.776, -41.282],
            wellington,
        ),
        (
            "osm:way:11022",
            "Riccarton Road",
            [172.6, -43.53],
            christchurch,
        ),
    ] {
        writer
            .add(&street_at(id, name, at).into(), in_town(town))
            .expect("street");
    }
}

pub(super) static STRUCTURED: LazyLock<TempDir> =
    LazyLock::new(|| corpus("search-structured", write_structured));

pub(super) fn write_structured(writer: &mut PackFixture) {
    for (id, number, street, town, postcode, at) in [
        (
            "osm:node:101",
            "10",
            "Queen Street",
            "Toronto",
            "M5H 2N2",
            [-79.38, 43.65],
        ),
        (
            "osm:node:102",
            "12",
            "Queen Street",
            "Toronto",
            "M5H 2N2",
            [-79.381, 43.65],
        ),
        (
            "osm:node:103",
            "10",
            "Queen Street",
            "Ottawa",
            "K1P 5G4",
            [-75.7, 45.42],
        ),
        (
            "osm:node:104",
            "10",
            "King Street",
            "Toronto",
            "M5V 1A1",
            [-79.39, 43.64],
        ),
        (
            "osm:node:105",
            "7",
            "Hauptstraße",
            "Berlin",
            "10115",
            [13.4, 52.52],
        ),
        (
            "osm:node:106",
            "64",
            "Hauptstraße",
            "Berlin",
            "10115",
            [13.41, 52.52],
        ),
        (
            "osm:node:107",
            "3",
            "Breite Straße",
            "Potsdam",
            "14467",
            [13.06, 52.4],
        ),
        (
            "osm:node:301",
            "10",
            "James Street",
            "Hamilton",
            "L8P 4R5",
            [-79.87, 43.26],
        ),
        (
            "osm:node:302",
            "12",
            "James Street",
            "Hamilton",
            "L8P 4R5",
            [-79.871, 43.26],
        ),
        (
            "osm:node:303",
            "5",
            "Brant Street",
            "Burlington",
            "L7R 2G6",
            [-79.80, 43.33],
        ),
    ] {
        let record = located(
            address_record(id, number, street, Some(town), Some(postcode)),
            at,
        );
        writer.add(&record.into(), None).expect("address");
    }
    for (id, street, lon) in [
        ("osm:node:201", "Mobilheimplatz B V", 16.91620),
        ("osm:node:202", "Mobilheimplatz B XI", 16.91640),
        ("osm:node:203", "Mobilheimplatz C XI", 16.91660),
    ] {
        let record = located(
            address_record(
                id,
                "19",
                street,
                Some("Sankt Andrä am Zicksee"),
                Some("7161"),
            ),
            [lon, 47.789],
        );
        writer.add(&record.into(), None).expect("address");
    }
    for (id, street, unit) in [
        ("osm:node:401", "Cedar Square", Some("1")),
        ("osm:node:402", "Sequoia Square", None),
        ("osm:node:403", "Cedar Square", Some("2")),
        ("osm:node:404", "Cedar Square", Some("Unit 2-7")),
    ] {
        let mut unit_record = address_record(id, "22", street, Some("Vancouver"), None);
        unit_record.address.unit = unit.map(str::to_owned);
        write_located(writer, unit_record, [-123.12, 49.28], None);
    }
}

pub(super) fn structured_answer(searcher: &TextSearcher, query: &str) -> (Vec<String>, bool) {
    LAST_STRUCTURED.with(|last| last.set(false));
    let found = top_ids_limited(searcher, query, 1);
    (found, LAST_STRUCTURED.with(Cell::get))
}

pub(super) fn write_matched(writer: &mut PackFixture, names: &mut HashMap<RowIndex, Vec<String>>) {
    use crate::record::PlaceLayer::Locality;

    let town_at = [-77.15, 38.78];
    let town = boundary(writer, Locality, "Franconia", 12001, town_at, None);
    let west = boundary(
        writer,
        Locality,
        "West Franconia",
        12002,
        [-78.0, 39.5],
        None,
    );
    extend_context_names(
        writer,
        names,
        [(town, "Franconia"), (west, "West Franconia")],
    );
    writer
        .add(
            &PostcodeRecord {
                postcode: "22310".to_string(),
                country: None,
                geometry: point_geometry(town_at[0], town_at[1]),
                source: DerivedSourceProvenance::osm_address_records(1),
            }
            .into(),
            None,
        )
        .expect("postcode");
    let mut street = street_record("osm:way:12001", "Bayview Avenue");
    street.geometry = line(-77.15, [38.78, 38.79]);
    street.representative_point = [-77.15, 38.785];
    writer
        .add(&street.into(), chain(&[(Locality, town)]))
        .expect("street");
    for (id, number, unit, lat) in [
        ("osm:node:12010", "10", None, 38.781),
        ("osm:node:12011", "20", None, 38.782),
        ("osm:node:12012", "30", Some("4"), 38.783),
    ] {
        let mut address = address_record(id, number, "Bayview Avenue", None, Some("22310"));
        address.address.unit = unit.map(str::to_string);
        write_located(writer, address, [-77.1502, lat], chain(&[(Locality, town)]));
    }
    writer
        .add(
            &street_at("osm:way:12002", "Applemint Lane", town_at).into(),
            chain(&[(Locality, town)]),
        )
        .expect("lane");
    write_located(
        writer,
        address_record(
            "osm:node:12013",
            "1",
            "Maple Street",
            Some("Alexandria"),
            Some("22310"),
        ),
        [-77.16, 38.78],
        chain(&[(Locality, town)]),
    );
}

pub(super) static SCOPES: LazyLock<TempDir> = LazyLock::new(|| {
    corpus("search-scopes", |writer| {
        let towns = [
            ("FR", "France", 9101, [2.0, 47.0]),
            ("BE", "Belgium", 9102, [4.0, 50.0]),
            ("NL", "Netherlands", 9103, [5.0, 52.0]),
        ];
        let first = writer.record_count();
        writer.set_country_codes(
            (first..)
                .zip(towns)
                .map(|(id, (code, ..))| (id, CountryCode::parse(code).expect("country code")))
                .collect(),
        );
        let ids = countries(writer, towns);
        for (at, (country, (code, _, object_id, [lon, lat]))) in
            ids.into_iter().zip(towns).enumerate()
        {
            let context = chain(&[(PlaceLayer::Country, country)]);
            let town = place(
                writer,
                PlaceLayer::Locality,
                "Lindon",
                ObjectType::Node,
                object_id + 100,
                [lon + 0.01, lat],
                context,
            );
            let context = chain(&[(PlaceLayer::Country, country), (PlaceLayer::Locality, town)]);
            for (step, number) in ["12", "14"].into_iter().enumerate() {
                let house = address_record(
                    &format!("osm:node:{}", object_id * 10 + step as i64),
                    number,
                    "Maple Street",
                    Some("Lindon"),
                    Some("4410"),
                );
                let offset = 0.001 * (step as f64 + 1.0);
                write_located(writer, house, [lon + offset, lat + offset], context.clone());
            }
            let street = street_at(
                &format!("osm:way:{}", object_id * 10 + at as i64),
                "Maple Street",
                [lon, lat + 0.002],
            );
            writer.add(&street.into(), context.clone()).expect("street");
            writer
                .add(
                    &poi(
                        object_id * 10 + 5,
                        "Lindon Bakery",
                        "shop:bakery",
                        [lon, lat],
                    )
                    .into(),
                    context.clone(),
                )
                .expect("bakery");
            writer
                .add(
                    &postcode_record(
                        "4410",
                        CountryCode::parse(code).map(|_| code),
                        [lon, lat + 0.003],
                    ),
                    context,
                )
                .expect("postcode");
        }
    })
});

const CODES: [&str; 10] = ["ar", "de", "el", "en", "hi", "ko", "ru", "sw", "th", "zh"];

fn street_name(random: &mut SplitMix64) -> String {
    const WORDS: [[&[&str]; 2]; 10] = [
        [&["Quay", "Mews"], &["O'Hara", "Granite", "Saint-Jean"]],
        [&["Rua", "Travessa"], &["São João", "Ávila", "do Carmo"]],
        [&["улица", "проспект"], &["Ленина", "Большая", "Мира"]],
        [&["شارع", "طريق"], &["الملك", "فهد", "النيل"]],
        [&["大道", "路"], &["格兰特", "皇后", "中山"]],
        [&["대로", "길"], &["세종", "강남", "한강"]],
        [&["मार्ग", "पथ"], &["महात्मा", "गांधी", "नेहरू"]],
        [&["ถนน", "ซอย"], &["สุขุมวิท", "สีลม"]],
        [&["Λεωφόρος", "Οδός"], &["Αθηνών", "Ερμού"]],
        [
            &["Barabara", "Njia"],
            &["ya Uhuru, Kenyatta", "Moi", "Nyerere"],
        ],
    ];
    let [kinds, names] = WORDS[random.below(WORDS.len())];
    let kind = kinds[random.below(kinds.len())];
    let name = names[random.below(names.len())];
    match random.below(3) {
        0 => name.to_string(),
        1 => format!("{kind} {name}"),
        _ => format!("{name} {kind}"),
    }
}

fn town_name(at: usize) -> String {
    const SYLLABLES: [&str; 8] = ["ba", "ke", "lo", "mi", "ru", "ta", "vo", "ni"];
    let mut left = at * 1237 % 4096;
    let mut name = "W".to_string();
    for _ in 0..4 {
        name += SYLLABLES[left % 8];
        left /= 8;
    }
    name
}

pub(crate) const KINDS: [&str; 6] = ["stored", "unit", "range", "tiger", "neighbour", "poi"];

impl NamedStreet {
    pub(crate) fn beside(&self) -> f64 {
        self.lon
            + if self.kind == "tiger" {
                -0.00002
            } else {
                0.00005
            }
    }

    pub(crate) fn two_codes(&self, random: &mut SplitMix64) -> [&str; 2] {
        let any = CODES[random.below(CODES.len())];
        match self.names.as_slice() {
            [] => [any, "xx"],
            names => [&names[random.below(names.len())].0, any],
        }
    }
}

pub(crate) struct NamedStreet {
    pub(crate) kind: &'static str,
    pub(crate) lon: f64,
    pub(crate) name: String,
    pub(crate) names: pack::LanguageNames,
    pub(crate) lat: f64,
    pub(crate) number: String,
    pub(crate) town: String,
    pub(crate) house: Option<String>,
    pub(crate) shop: String,
}

fn write_street(
    writer: &mut PackFixture,
    ranges: &mut Vec<crate::tiger::Range>,
    towns: &mut HashMap<RowIndex, Vec<String>>,
    random: &mut SplitMix64,
    country: RowIndex,
    at: usize,
) -> NamedStreet {
    let kind = KINDS[at % KINDS.len()];
    let lon = -100.0 + at as f64 * 0.05;
    let name = street_name(random);
    let mut names = Vec::new();
    for code in CODES {
        if random.chance(0.4) {
            names.push((code.to_string(), street_name(random)));
        }
    }
    if names.iter().all(|(_, named)| *named == name) {
        names.clear();
    }
    let town = match random.below(3) {
        0 => name.clone(),
        _ => town_name(at),
    };
    let object_id = 10 * at as i64 + 1000;
    let locality = place(
        writer,
        crate::record::PlaceLayer::Locality,
        &town,
        ObjectType::Node,
        object_id,
        [lon, 40.0005],
        chain(&[(crate::record::PlaceLayer::Country, country)]),
    );
    towns.insert(locality, vec![town.clone()]);
    let context = || {
        chain(&[
            (crate::record::PlaceLayer::Country, country),
            (crate::record::PlaceLayer::Locality, locality),
        ])
    };
    let mut road = street_record(&format!("osm:way:{object_id}"), &name);
    road.locality = Some(town.clone());
    road.alt_names = names.iter().map(|(_, named)| named.clone()).collect();
    road.language_names.clone_from(&names);
    road.geometry = line(lon, [40.0, 40.001]);
    road.representative_point = [lon, 40.0005];
    let street = writer.add(&road.into(), context()).expect("street");
    let stated = match names.first() {
        Some((_, other)) if random.chance(0.3) => other,
        _ => &name,
    };
    let mut house = |id: i64, number: String, unit: Option<String>, lat: f64| {
        let mut record = address_record(
            &format!("osm:node:{id}"),
            &number,
            stated,
            Some(&town),
            None,
        );
        record.address.unit = unit;
        write_located(writer, record, [lon + 0.0001, lat], context());
    };
    let even = 2 + 2 * random.below(48);
    let (mut lat, mut number, mut house_id) = (40.0005, even.to_string(), None);
    match kind {
        "stored" => {
            number += ["", "A", "-14", "/3", " bis"][random.below(5)];
            house(object_id + 1, number.clone(), None, lat);
            house_id = (*stated == name).then(|| format!("osm:node:{}", object_id + 1));
        }
        "unit" => {
            let unit = (1 + random.below(90)).to_string();
            house(object_id + 1, number.clone(), Some(unit), lat);
        }
        "neighbour" => {
            lat = 40.0002;
            house(object_id + 1, number.clone(), None, lat);
            house(object_id + 2, (even + 8).to_string(), None, 40.0008);
            number = (even + 4).to_string();
        }
        "range" => {
            let mut range = interpolation(&name, "even", [2, 98], object_id + 1);
            range.address.locality = Some(town.clone());
            range.geometry = line(lon, [40.0, 40.001]);
            range.representative_point = [lon, 40.0005];
            writer.add(&range.into(), context()).expect("range");
        }
        "tiger" => ranges.push(crate::tiger::Range {
            street,
            from: 2,
            to: 98,
            start: 0.0,
            end: 1.0,
            zip: Some(2852),
            line: u32::try_from(object_id).expect("line"),
            step: 2,
            side: b'L',
        }),
        _ => {
            let point = [lon + 0.0001, lat];
            let mut shop = poi(
                object_id + 1,
                &format!("Kiosk {}", town_name(at)),
                "shop=kiosk",
                point,
            );
            let stated = address_record("osm:node:1", &number, &name, Some(&town), None);
            shop.address = Some(stated.address);
            writer.add(&shop.into(), context()).expect("shop");
        }
    }
    NamedStreet {
        kind,
        lon,
        name,
        names,
        lat,
        number,
        town,
        house: house_id,
        shop: format!("Kiosk {}", town_name(at)),
    }
}

pub(crate) static NAMED_STREETS: LazyLock<(TempDir, Vec<NamedStreet>)> = LazyLock::new(|| {
    let mut random = SplitMix64(298);
    let dir = TempDir::new("lang-property");
    let mut writer = PackFixture::create(&dir).expect("writer");
    let mut ranges = Vec::new();
    let holding = countries(
        &mut writer,
        [
            ("US", "United States", 9001, [-99.0, 40.0]),
            ("DE", "Deutschland", 9002, [-99.0, 40.0]),
        ],
    );
    let mut towns = holding
        .into_iter()
        .zip([
            vec!["United States".to_string()],
            vec!["Deutschland".to_string()],
        ])
        .collect::<HashMap<_, _>>();
    let streets = (0..24)
        .map(|at| {
            write_street(
                &mut writer,
                &mut ranges,
                &mut towns,
                &mut random,
                holding[at / KINDS.len() % 2],
                at,
            )
        })
        .collect::<Vec<_>>();
    writer.set_context_names(towns);
    finish_with_ranges(writer, ranges);
    (dir, streets)
});
