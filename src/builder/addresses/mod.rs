pub mod japan_chiban;
pub mod openaddresses;

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    fs::File,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
};

use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::geo::point_geometry;
use crate::{
    error::{Error, IoPathExt, Result},
    record::{AddressComponents, AddressRecord, DatasetMeta, LocationPrecision, SourceProvenance},
    util::text::collapse_whitespace,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Coverage {
    World,
    Areas(Vec<Covered>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Covered {
    pub named: BTreeSet<String>,
    pub excluded: BTreeSet<String>,
    pub outline: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Clip {
    pub excluded: Vec<String>,
    pub outlines: Vec<String>,
}

impl Covered {
    fn take(&self, code: &str) -> Option<String> {
        if self
            .excluded
            .iter()
            .any(|excluded| openaddresses::inside(code, excluded))
        {
            return None;
        }
        let mut taking = self.named.iter().filter(|named| {
            openaddresses::inside(code, named) || openaddresses::above(code, named)
        });
        let first = taking.next()?;
        Some(match taking.next() {
            Some(_) => openaddresses::country_of(code).to_owned(),
            None => first.clone(),
        })
    }

    fn excluded_within(&self, area: &str) -> BTreeSet<String> {
        self.excluded
            .iter()
            .filter(|code| openaddresses::inside(code, area))
            .cloned()
            .collect()
    }
}

impl Coverage {
    pub fn named(codes: impl IntoIterator<Item = String>) -> Self {
        Self::Areas(vec![Covered {
            named: codes.into_iter().collect(),
            excluded: BTreeSet::new(),
            outline: None,
        }])
    }

    pub fn excluding(self, codes: &[String]) -> Self {
        self.each(|covered| covered.excluded.extend(codes.iter().cloned()))
    }

    pub fn within(self, outline: &str) -> Self {
        self.each(|covered| covered.outline = Some(outline.to_owned()))
    }

    fn each(self, mut change: impl FnMut(&mut Covered)) -> Self {
        match self {
            Self::World => Self::World,
            Self::Areas(mut areas) => {
                areas.iter_mut().for_each(&mut change);
                Self::Areas(areas)
            }
        }
    }

    pub fn join(self, other: Self) -> Self {
        match (self, other) {
            (Self::Areas(mut areas), Self::Areas(more)) => {
                for covered in more {
                    if !areas.contains(&covered) {
                        areas.push(covered);
                    }
                }
                Self::Areas(areas)
            }
            _ => Self::World,
        }
    }

    pub fn take(&self, code: &str) -> Option<String> {
        let Self::Areas(areas) = self else {
            return Some(openaddresses::country_of(code).to_owned());
        };
        let mut taken = areas.iter().filter_map(|covered| covered.take(code));
        let first = taken.next()?;
        Some(if taken.all(|area| area == first) {
            first
        } else {
            openaddresses::country_of(code).to_owned()
        })
    }

    pub fn clip(&self, code: &str, area: &str) -> Clip {
        let Self::Areas(areas) = self else {
            return Clip::default();
        };
        let taking = areas
            .iter()
            .filter(|covered| covered.take(code).is_some())
            .collect::<Vec<_>>();
        if let Some(outlines) = taking
            .iter()
            .map(|covered| covered.outline.clone())
            .collect::<Option<BTreeSet<_>>>()
        {
            return Clip {
                excluded: Vec::new(),
                outlines: outlines.into_iter().collect(),
            };
        }
        let excluded = taking
            .iter()
            .map(|covered| covered.excluded_within(area))
            .reduce(|one, other| one.intersection(&other).cloned().collect())
            .unwrap_or_default();
        Clip {
            excluded: excluded.into_iter().collect(),
            outlines: Vec::new(),
        }
    }
}

pub trait AddressSource: Send + Sync + fmt::Debug {
    fn pick(&self) -> Result<Picked>;
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Picked {
    pub files: Vec<AddressFile>,
    pub left_out: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AddressFile {
    pub dataset: String,
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub area: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outlines: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<DatasetMeta>,
}

impl AddressFile {
    pub fn bytes(&self) -> Result<u64> {
        match &self.entry {
            Some(entry) => Ok(zip_entry(&self.path, entry)?.compressed_bytes),
            None => std::fs::metadata(&self.path)
                .map(|metadata| metadata.len())
                .at("failed to read", &self.path),
        }
    }

    pub fn describe(&self) -> String {
        match &self.entry {
            Some(entry) => format!("{}!{entry}", self.path.display()),
            None => self.path.display().to_string(),
        }
    }
}

pub fn address_file_meta(path: &Path) -> Result<Option<DatasetMeta>> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Stated {
        licence: Option<String>,
        url: Option<String>,
        attribution: Option<String>,
        numbers: Option<String>,
    }
    let mut beside = path.as_os_str().to_owned();
    beside.push(".meta.json");
    let beside = PathBuf::from(beside);
    let text = match std::fs::read_to_string(&beside) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(Error::io_path("failed to read", beside, error));
        }
    };
    let stated: Stated = serde_json::from_str(&text).map_err(|error| {
        Error::BadInput(format!(
            "{} is not an address file description: {error}",
            beside.display()
        ))
    })?;
    let parcels = match stated.numbers.as_deref() {
        None | Some("house") => false,
        Some("parcel") => true,
        Some(other) => {
            return Err(Error::BadInput(format!(
                "{}: numbers is \"house\" or \"parcel\", not {other:?}",
                beside.display()
            )));
        }
    };
    if stated.attribution.is_some() && stated.licence.is_none() && stated.url.is_none() {
        return Err(Error::BadInput(format!(
            "{}: attribution needs a licence or URL",
            beside.display()
        )));
    }
    let licence =
        stated
            .licence
            .or_else(|| stated.url.clone())
            .map(|name| crate::licences::Licence {
                name,
                url: stated.url,
                attribution: stated.attribution,
            });
    Ok(Some(DatasetMeta { licence, parcels }))
}

struct ZipEntry {
    data_start: u64,
    compressed_bytes: u64,
    deflated: bool,
}

fn zip_entry(path: &Path, entry: &str) -> Result<ZipEntry> {
    let file = File::open(path).at("failed to open", path)?;
    let bad = |detail: String| Error::BadInput(format!("{}: {detail}", path.display()));
    let mut archive = zip::ZipArchive::new(BufReader::new(file))
        .map_err(|error| bad(format!("not a readable zip archive: {error}")))?;
    let found = archive
        .by_name(entry)
        .map_err(|error| bad(format!("no entry {entry}: {error}")))?;
    let deflated = match found.compression() {
        zip::CompressionMethod::Deflated => true,
        zip::CompressionMethod::Stored => false,
        other => {
            return Err(bad(format!(
                "{entry} is compressed with {other}, not deflate"
            )));
        }
    };
    let data_start = found
        .data_start()
        .ok_or_else(|| bad(format!("{entry} has no local header")))?;
    Ok(ZipEntry {
        data_start,
        compressed_bytes: found.compressed_size(),
        deflated,
    })
}

#[derive(Debug, Clone, Default)]
pub struct AddressFiles(pub Vec<AddressFile>);

impl AddressSource for AddressFiles {
    fn pick(&self) -> Result<Picked> {
        Ok(Picked {
            files: self.0.clone(),
            left_out: Vec::new(),
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct AddressSources(pub Vec<std::sync::Arc<dyn AddressSource>>);

impl AddressSource for AddressSources {
    fn pick(&self) -> Result<Picked> {
        let mut picked = Picked::default();
        for source in &self.0 {
            let one = source.pick()?;
            picked.files.extend(one.files);
            picked.left_out.extend(one.left_out);
        }
        Ok(picked)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImportReport {
    pub dataset: String,
    pub path: String,
    pub bytes: u64,
    pub rows: u64,
    pub accepted: u64,
    pub rejected: BTreeMap<String, u64>,
    pub duplicates: u64,
    pub disputes: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub parcels: bool,
}

#[derive(Debug, Default, Deserialize)]
struct Feature {
    geometry: Option<FeatureGeometry>,
    #[serde(default)]
    properties: Properties,
}

#[derive(Debug, Deserialize)]
struct FeatureGeometry {
    coordinates: Vec<f64>,
}

#[derive(Debug, Default, Deserialize)]
struct Properties {
    number: Option<String>,
    street: Option<String>,
    unit: Option<String>,
    city: Option<String>,
    district: Option<String>,
    region: Option<String>,
    postcode: Option<String>,
    area: Option<String>,
}

#[derive(Debug, Default)]
struct Row {
    lon: Option<f64>,
    lat: Option<f64>,
    properties: Properties,
}

pub fn read_file(
    file: &AddressFile,
    accept: impl FnMut(AddressRecord) -> Result<Option<&'static str>>,
) -> Result<ImportReport> {
    read_rows(file, |record| Ok(Ok(record)), accept)
}

pub fn read_file_prepared<P: Send>(
    file: &AddressFile,
    prepare: impl Fn(AddressRecord) -> Result<std::result::Result<P, &'static str>> + Sync,
    accept: impl FnMut(P) -> Result<Option<&'static str>>,
) -> Result<ImportReport> {
    read_rows(file, prepare, accept)
}

const ROW_BATCH: usize = 1 << 14;

enum Unparsed {
    Line(Vec<u8>),
    Row(Box<std::result::Result<Row, &'static str>>),
}

fn read_rows<P: Send>(
    file: &AddressFile,
    prepare: impl Fn(AddressRecord) -> Result<std::result::Result<P, &'static str>> + Sync,
    mut accept: impl FnMut(P) -> Result<Option<&'static str>>,
) -> Result<ImportReport> {
    let mut report = ImportReport {
        dataset: file.dataset.clone(),
        path: file.describe(),
        bytes: file.bytes()?,
        parcels: file.meta.as_ref().is_some_and(|meta| meta.parcels),
        ..ImportReport::default()
    };
    let (input, named) = match &file.entry {
        Some(entry) => (open_entry(&file.path, entry)?, Path::new(entry.as_str())),
        None => (open(&file.path)?, file.path.as_path()),
    };
    let describe = file.describe();
    let rows: Box<dyn Iterator<Item = Result<Unparsed>> + Send> = match layout(named)? {
        Layout::GeoJson => Box::new(input.split(b'\n').filter_map(move |line| match line {
            Ok(line) if line.trim_ascii().is_empty() => None,
            Ok(line) => Some(Ok(Unparsed::Line(line))),
            Err(source) => Some(Err(Error::io_path("failed to read", &describe, source))),
        })),
        Layout::Csv => {
            let mut reader = csv::ReaderBuilder::new().flexible(true).from_reader(input);
            let headers = reader
                .headers()
                .map_err(|error| Error::BadInput(format!("{}: {error}", file.path.display())))?
                .iter()
                .map(str::to_ascii_lowercase)
                .collect::<Vec<_>>();
            let column = |name: &str| headers.iter().position(|header| header == name);
            let [lon, lat, number, street] = ["lon", "lat", "number", "street"].map(column);
            let (Some(lon), Some(lat), Some(number), Some(street)) = (lon, lat, number, street)
            else {
                return Err(Error::BadInput(format!(
                    "{} needs the columns LON, LAT, NUMBER and STREET",
                    file.path.display()
                )));
            };
            let [unit, city, district, region, postcode, area] =
                ["unit", "city", "district", "region", "postcode", "area"].map(column);
            Box::new(reader.into_records().map(move |record| {
                let record = match record {
                    Ok(record) => record,
                    Err(error) => {
                        return Ok(Unparsed::Row(Box::new(Err(match error.kind() {
                            csv::ErrorKind::Utf8 { .. } => "invalid_utf8",
                            _ => "malformed_row",
                        }))));
                    }
                };
                let text = |index: Option<usize>| {
                    index
                        .and_then(|index| record.get(index))
                        .map(str::to_string)
                };
                Ok(Unparsed::Row(Box::new(Ok(Row {
                    lon: record.get(lon).and_then(|value| value.trim().parse().ok()),
                    lat: record.get(lat).and_then(|value| value.trim().parse().ok()),
                    properties: Properties {
                        number: text(Some(number)),
                        street: text(Some(street)),
                        unit: text(unit),
                        city: text(city),
                        district: text(district),
                        region: text(region),
                        postcode: text(postcode),
                        area: text(area),
                    },
                }))))
            }))
        }
    };
    let dataset = file.dataset.as_str();
    let prepare = &prepare;
    std::thread::scope(|scope| {
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let reader = scope.spawn(move || -> Result<()> {
            let mut rows = rows;
            loop {
                let batch = rows.by_ref().take(ROW_BATCH).collect::<Result<Vec<_>>>()?;
                if batch.is_empty() || sender.send(batch).is_err() {
                    return Ok(());
                }
            }
        });
        let mut row_number = 0i64;
        for batch in receiver {
            let first = row_number + 1;
            row_number += i64::try_from(batch.len())?;
            let ready = batch
                .into_par_iter()
                .enumerate()
                .map(|(at, unparsed)| {
                    let number = first + i64::try_from(at)?;
                    let row = match unparsed {
                        Unparsed::Line(line) => parse_feature(&line),
                        Unparsed::Row(row) => *row,
                    };
                    match row.and_then(|row| address(row, dataset, number)) {
                        Ok(record) => prepare(record),
                        Err(reason) => Ok(Err(reason)),
                    }
                })
                .collect::<Result<Vec<_>>>()?;
            for row in ready {
                report.rows += 1;
                let rejected = match row {
                    Ok(prepared) => accept(prepared)?,
                    Err(reason) => Some(reason),
                };
                match rejected {
                    None => report.accepted += 1,
                    Some(reason) => *report.rejected.entry(reason.to_string()).or_default() += 1,
                }
            }
        }
        reader
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })?;
    Ok(report)
}

fn parse_feature(line: &[u8]) -> std::result::Result<Row, &'static str> {
    std::str::from_utf8(line)
        .map_err(|_| "invalid_utf8")
        .and_then(|line| serde_json::from_str::<Feature>(line).map_err(|_| "malformed_row"))
        .map(|feature| Row {
            lon: feature
                .geometry
                .as_ref()
                .and_then(|g| g.coordinates.first().copied()),
            lat: feature
                .geometry
                .as_ref()
                .and_then(|g| g.coordinates.get(1).copied()),
            properties: feature.properties,
        })
}

enum Layout {
    GeoJson,
    Csv,
}

fn layout(path: &Path) -> Result<Layout> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let name = name.strip_suffix(".gz").unwrap_or(&name);
    if name.ends_with(".geojson") || name.ends_with(".geojsonl") || name.ends_with(".json") {
        Ok(Layout::GeoJson)
    } else if name.ends_with(".csv") {
        Ok(Layout::Csv)
    } else {
        Err(Error::BadInput(format!(
            "{}: address files are .geojson or .csv, either gzipped or not",
            path.display()
        )))
    }
}

fn open_entry(path: &Path, entry: &str) -> Result<Box<dyn BufRead + Send>> {
    use std::io::{Seek, SeekFrom};
    let ZipEntry {
        data_start,
        compressed_bytes,
        deflated,
    } = zip_entry(path, entry)?;
    let failed = |source| Error::io_path("failed to read", path, source);
    let mut file = File::open(path).map_err(failed)?;
    file.seek(SeekFrom::Start(data_start)).map_err(failed)?;
    let data = BufReader::with_capacity(1 << 20, file).take(compressed_bytes);
    Ok(if deflated {
        Box::new(BufReader::with_capacity(
            1 << 20,
            flate2::read::DeflateDecoder::new(data),
        ))
    } else {
        Box::new(data)
    })
}

fn open(path: &Path) -> Result<Box<dyn BufRead + Send>> {
    let failed = |source| Error::io_path("failed to open", path, source);
    let mut magic = [0; 2];
    let gzipped = File::open(path)
        .map_err(failed)?
        .read(&mut magic)
        .map_err(failed)?
        == 2
        && magic == [0x1f, 0x8b];
    let file = File::open(path).map_err(failed)?;
    Ok(if gzipped {
        Box::new(BufReader::with_capacity(
            1 << 20,
            flate2::read::MultiGzDecoder::new(BufReader::new(file)),
        ))
    } else {
        Box::new(BufReader::with_capacity(1 << 20, file))
    })
}

fn address(
    row: Row,
    dataset: &str,
    row_number: i64,
) -> std::result::Result<AddressRecord, &'static str> {
    let text = |value: Option<String>| value.as_deref().and_then(collapse_whitespace);
    let properties = row.properties;
    let number = text(properties.number).ok_or("missing_number")?;
    let street = text(properties.street).ok_or("missing_street")?;
    let (Some(lon), Some(lat)) = (row.lon, row.lat) else {
        return Err("bad_coordinates");
    };
    if !(lon.is_finite() && lat.is_finite())
        || lon.abs() > 180.0
        || lat.abs() > 90.0
        || (lon == 0.0 && lat == 0.0)
    {
        return Err("bad_coordinates");
    }
    Ok(AddressRecord {
        building: None,
        access: Vec::new(),
        disputed: false,
        street_postcodes: Vec::new(),
        address: AddressComponents {
            block_number_len: None,
            number,
            street: Some(street),
            place: None,
            unit: text(properties.unit),
            locality: text(properties.city).or_else(|| text(properties.district)),
            areas: text(properties.area).into_iter().collect(),
            region: text(properties.region),
            postcode: text(properties.postcode),
            country: None,
        },
        geometry: point_geometry(lon, lat),
        location_precision: LocationPrecision::Point,
        source: SourceProvenance::imported(dataset, row_number),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    fn temp_file(dir: &Path, name: &str, contents: &[u8]) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, contents).expect("write");
        path
    }

    fn read(path: PathBuf) -> (Vec<AddressRecord>, ImportReport) {
        let mut records = Vec::new();
        let report = read_file(
            &AddressFile {
                dataset: "openaddresses:test".into(),
                path,
                entry: None,
                area: None,
                excluded: Vec::new(),
                outlines: Vec::new(),
                meta: None,
            },
            |record| {
                records.push(record);
                Ok(None)
            },
        )
        .expect("read");
        (records, report)
    }

    #[test]
    fn reads_openaddresses_geojson_lines_gzipped() {
        let dir = TempDir::new("addresses");
        let lines = concat!(
            r#"{"type":"Feature","properties":{"hash":"a","number":"12","street":"Queen  Street","unit":"","city":"","district":"Auckland","region":"","postcode":"1010","id":""},"geometry":{"type":"Point","coordinates":[174.76,-36.85]}}"#,
            "\n\n",
            r#"{"type":"Feature","properties":{"number":"","street":"Queen Street"},"geometry":{"type":"Point","coordinates":[174.76,-36.85]}}"#,
            "\n",
            r#"{"type":"Feature","properties":{"number":"14","street":"Queen Street"},"geometry":null}"#,
            "\n",
            "not json\n",
        );
        let mut gzipped = Vec::new();
        {
            let mut encoder =
                flate2::write::GzEncoder::new(&mut gzipped, flate2::Compression::fast());
            std::io::Write::write_all(&mut encoder, lines.as_bytes()).expect("gzip");
            encoder.finish().expect("gzip");
        }
        let (records, report) = read(temp_file(&dir, "source.geojson.gz", &gzipped));
        assert_eq!(records.len(), 1);
        let address = &records[0].address;
        assert_eq!(address.number, "12");
        assert_eq!(address.street.as_deref(), Some("Queen Street"));
        assert_eq!(address.unit, None);
        assert_eq!(
            address.locality.as_deref(),
            Some("Auckland"),
            "district stands in for city"
        );
        assert_eq!(address.postcode.as_deref(), Some("1010"));
        assert_eq!(
            records[0].source,
            SourceProvenance::imported("openaddresses:test", 1)
        );
        assert_eq!(report.rows, 4);
        assert_eq!(report.accepted, 1);
        assert_eq!(
            report.rejected,
            BTreeMap::from([
                ("bad_coordinates".to_string(), 1),
                ("malformed_row".to_string(), 1),
                ("missing_number".to_string(), 1),
            ])
        );
    }

    #[test]
    fn a_row_not_in_utf8_is_rejected_and_the_rows_after_it_are_read() {
        let dir = TempDir::new("addresses");
        let feature = |number: &str, street: &[u8]| {
            [
                br#"{"type":"Feature","properties":{"number":""#.as_slice(),
                number.as_bytes(),
                br#"","street":""#,
                street,
                br#""},"geometry":{"type":"Point","coordinates":[6.13,49.61]}}"#,
                b"\n",
            ]
            .concat()
        };
        let geojson = [
            feature("1", b"Rue Test"),
            feature("2", b"Rue T\xe9st"),
            feature("3", b"Rue Test"),
        ]
        .concat();
        let csv = b"lon,lat,number,street\n6.13,49.61,1,Rue Test\n6.13,49.61,2,Rue T\xe9st\n6.13,49.61,3,Rue Test\n";
        for path in [
            temp_file(&dir, "source.geojson", &geojson),
            temp_file(&dir, "source.csv", csv),
        ] {
            let (records, report) = read(path);
            assert_eq!(
                records
                    .iter()
                    .map(|record| (record.address.number.as_str(), &record.source))
                    .collect::<Vec<_>>(),
                [
                    ("1", &SourceProvenance::imported("openaddresses:test", 1)),
                    ("3", &SourceProvenance::imported("openaddresses:test", 3)),
                ]
            );
            assert_eq!(report.rows, 3);
            assert_eq!(report.accepted, 2);
            assert_eq!(
                report.rejected,
                BTreeMap::from([("invalid_utf8".to_string(), 1)])
            );
        }
    }

    #[test]
    fn reads_openaddresses_csv_with_columns_in_any_order() {
        let dir = TempDir::new("addresses");
        let csv = "street,NUMBER,Lat,lon,unit\nKing St,10,43.6,-79.4,2\nKing St,11,oops,-79.4,\n";
        let (records, report) = read(temp_file(&dir, "addresses.csv", csv.as_bytes()));
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].address.unit.as_deref(), Some("2"));
        assert_eq!(
            report.rejected,
            BTreeMap::from([("bad_coordinates".to_string(), 1)])
        );

        let missing = temp_file(&dir, "addresses.csv", b"lon,lat,number\n1,2,3\n");
        assert!(
            read_file(
                &AddressFile {
                    dataset: "x".into(),
                    path: missing,
                    entry: None,
                    area: None,
                    excluded: Vec::new(),
                    outlines: Vec::new(),
                    meta: None,
                },
                |_| Ok(None)
            )
            .is_err()
        );
    }

    #[test]
    fn rows_prepared_on_the_pool_are_taken_in_file_order() {
        let dir = TempDir::new("addresses");
        let rows = 2 * ROW_BATCH + 3;
        let mut csv = String::from("lon,lat,number,street\n");
        for row in 1..=rows {
            let lat = if row % 7 == 0 { "oops" } else { "43.6" };
            csv.push_str(&format!("-79.4,{lat},{row},King St\n"));
        }
        let path = temp_file(&dir, "addresses.csv", csv.as_bytes());
        let mut taken = Vec::new();
        let report = read_file_prepared(
            &AddressFile {
                dataset: "openaddresses:test".into(),
                path: path.clone(),
                entry: None,
                area: None,
                excluded: Vec::new(),
                outlines: Vec::new(),
                meta: None,
            },
            |record| {
                let number = record.address.number.parse::<usize>().expect("number");
                Ok(if number % 3 == 0 {
                    Err("third")
                } else {
                    Ok((number, record.source))
                })
            },
            |prepared| {
                taken.push(prepared);
                Ok(None)
            },
        )
        .expect("read");
        let _ = std::fs::remove_dir_all(path.parent().expect("dir"));

        let expected = (1..=rows)
            .filter(|row| row % 7 != 0 && row % 3 != 0)
            .map(|row| {
                let id = i64::try_from(row).expect("row");
                (row, SourceProvenance::imported("openaddresses:test", id))
            })
            .collect::<Vec<_>>();
        assert_eq!(taken, expected);
        assert_eq!(report.rows, 32_771);
        assert_eq!(report.accepted, 18_727);
        assert_eq!(
            report.rejected,
            BTreeMap::from([
                ("bad_coordinates".to_string(), 4_681),
                ("third".to_string(), 9_363),
            ])
        );
    }
}
