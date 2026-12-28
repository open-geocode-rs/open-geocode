use std::{
    borrow::Cow,
    fmt,
    io::{BufRead, Read},
    path::Path,
    sync::Arc,
};

use serde::{Deserialize, Deserializer, de::Visitor};

use super::{AddressFile, Layout, layout, open, open_entry};
use crate::error::{Error, Result};

const BLOCK_BYTES: usize = 1 << 20;
const BLOCK_RECORDS: usize = 1 << 12;

pub(super) type Rejected = &'static str;

#[derive(Debug)]
pub(super) struct Text<'a>(Cow<'a, str>);

impl Text<'_> {
    pub(super) fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de: 'a, 'a> Deserialize<'de> for Text<'a> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct AnyText;

        impl<'de> Visitor<'de> for AnyText {
            type Value = Text<'de>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a string")
            }

            fn visit_borrowed_str<E>(self, text: &'de str) -> std::result::Result<Text<'de>, E> {
                Ok(Text(Cow::Borrowed(text)))
            }

            fn visit_str<E>(self, text: &str) -> std::result::Result<Text<'de>, E> {
                Ok(Text(Cow::Owned(text.to_owned())))
            }
        }

        deserializer.deserialize_str(AnyText)
    }
}

#[derive(Debug, Default, Deserialize)]
struct Feature<'a> {
    geometry: Option<FeatureGeometry>,
    #[serde(default, borrow)]
    properties: Properties<'a>,
}

#[derive(Debug, Deserialize)]
struct FeatureGeometry {
    coordinates: Vec<f64>,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct Properties<'a> {
    #[serde(borrow)]
    pub(super) number: Option<Text<'a>>,
    #[serde(borrow)]
    pub(super) street: Option<Text<'a>>,
    #[serde(borrow)]
    pub(super) unit: Option<Text<'a>>,
    #[serde(borrow)]
    pub(super) city: Option<Text<'a>>,
    #[serde(borrow)]
    pub(super) district: Option<Text<'a>>,
    #[serde(borrow)]
    pub(super) region: Option<Text<'a>>,
    #[serde(borrow)]
    pub(super) postcode: Option<Text<'a>>,
    #[serde(borrow)]
    pub(super) area: Option<Text<'a>>,
}

#[derive(Debug)]
pub(super) struct Row<'a> {
    pub(super) lon: Option<f64>,
    pub(super) lat: Option<f64>,
    pub(super) properties: Properties<'a>,
}

impl Row<'_> {
    pub(super) fn point(&self) -> std::result::Result<[f64; 2], Rejected> {
        let named = |text: &Option<Text<'_>>| {
            text.as_ref()
                .is_some_and(|text| !text.as_str().trim().is_empty())
        };
        if !named(&self.properties.number) {
            return Err("missing_number");
        }
        if !named(&self.properties.street) {
            return Err("missing_street");
        }
        match (self.lon, self.lat) {
            (Some(lon), Some(lat))
                if lon.is_finite()
                    && lat.is_finite()
                    && lon.abs() <= 180.0
                    && lat.abs() <= 90.0
                    && (lon, lat) != (0.0, 0.0) =>
            {
                Ok([lon, lat])
            }
            _ => Err("bad_coordinates"),
        }
    }
}

struct Columns {
    lon: usize,
    lat: usize,
    number: usize,
    street: usize,
    unit: Option<usize>,
    city: Option<usize>,
    district: Option<usize>,
    region: Option<usize>,
    postcode: Option<usize>,
    area: Option<usize>,
}

impl Columns {
    fn of(headers: &csv::StringRecord) -> Option<Self> {
        let column = |name: &str| {
            headers
                .iter()
                .position(|header| header.eq_ignore_ascii_case(name))
        };
        Some(Self {
            lon: column("lon")?,
            lat: column("lat")?,
            number: column("number")?,
            street: column("street")?,
            unit: column("unit"),
            city: column("city"),
            district: column("district"),
            region: column("region"),
            postcode: column("postcode"),
            area: column("area"),
        })
    }

    fn row<'a>(&self, record: &'a csv::StringRecord) -> Row<'a> {
        let number = |index: usize| {
            record
                .get(index)
                .and_then(|value| value.trim().parse().ok())
        };
        let text = |index: usize| record.get(index).map(|text| Text(Cow::Borrowed(text)));
        Row {
            lon: number(self.lon),
            lat: number(self.lat),
            properties: Properties {
                number: text(self.number),
                street: text(self.street),
                unit: self.unit.and_then(text),
                city: self.city.and_then(text),
                district: self.district.and_then(text),
                region: self.region.and_then(text),
                postcode: self.postcode.and_then(text),
                area: self.area.and_then(text),
            },
        }
    }
}

enum Input {
    Lines(Box<dyn BufRead + Send>),
    Records {
        reader: Box<csv::Reader<Box<dyn BufRead + Send>>>,
        columns: Arc<Columns>,
    },
}

enum Rows {
    Lines(Vec<u8>),
    Records {
        records: Vec<std::result::Result<csv::StringRecord, Rejected>>,
        columns: Arc<Columns>,
    },
}

pub(super) struct Block {
    pub(super) first: i64,
    rows: Rows,
}

impl Block {
    pub(super) fn for_each(
        &self,
        mut visit: impl FnMut(i64, std::result::Result<Row<'_>, Rejected>) -> Result<()>,
    ) -> Result<()> {
        match &self.rows {
            Rows::Lines(lines) => {
                for (number, line) in (self.first..).zip(full_lines(lines)) {
                    visit(number, parse_feature(line))?;
                }
            }
            Rows::Records { records, columns } => {
                for (number, record) in (self.first..).zip(records) {
                    let row = match record {
                        Ok(record) => Ok(columns.row(record)),
                        Err(reason) => Err(*reason),
                    };
                    visit(number, row)?;
                }
            }
        }
        Ok(())
    }
}

fn full_lines(lines: &[u8]) -> impl Iterator<Item = &[u8]> {
    lines
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.trim_ascii().is_empty())
}

fn count_lines(lines: &[u8]) -> i64 {
    let after_newline = lines.iter().zip(lines.get(1..).unwrap_or_default());
    let maybe_blank = lines.first().is_some_and(u8::is_ascii_whitespace)
        || after_newline.fold(false, |found, (byte, next)| {
            found | ((*byte == b'\n') & (*next <= b' '))
        });
    let count = if maybe_blank {
        full_lines(lines).count()
    } else {
        let unfinished = lines.last().is_some_and(|byte| *byte != b'\n');
        lines.iter().filter(|byte| **byte == b'\n').count() + usize::from(unfinished)
    };
    count as i64
}

fn parse_feature(line: &[u8]) -> std::result::Result<Row<'_>, Rejected> {
    let line = std::str::from_utf8(line).map_err(|_| "invalid_utf8")?;
    let feature = serde_json::from_str::<Feature<'_>>(line).map_err(|_| "malformed_row")?;
    let coordinate = |at: usize| {
        let geometry = feature.geometry.as_ref()?;
        geometry.coordinates.get(at).copied()
    };
    Ok(Row {
        lon: coordinate(0),
        lat: coordinate(1),
        properties: feature.properties,
    })
}

pub(super) struct Blocks {
    input: Input,
    described: String,
    next: i64,
    failed: bool,
}

impl Blocks {
    pub(super) fn open(file: &AddressFile) -> Result<Self> {
        let (input, named) = match &file.entry {
            Some(entry) => (open_entry(&file.path, entry)?, Path::new(entry.as_str())),
            None => (open(&file.path)?, file.path.as_path()),
        };
        let input = match layout(named)? {
            Layout::GeoJson => Input::Lines(input),
            Layout::Csv => {
                let mut reader = csv::ReaderBuilder::new().flexible(true).from_reader(input);
                let headers = reader.headers().map_err(|error| {
                    Error::BadInput(format!("{}: {error}", file.path.display()))
                })?;
                let columns = Columns::of(headers).ok_or_else(|| {
                    Error::BadInput(format!(
                        "{} needs the columns LON, LAT, NUMBER and STREET",
                        file.path.display()
                    ))
                })?;
                Input::Records {
                    reader: Box::new(reader),
                    columns: Arc::new(columns),
                }
            }
        };
        Ok(Self {
            input,
            described: file.describe(),
            next: 1,
            failed: false,
        })
    }

    fn read(&mut self) -> std::io::Result<Option<(Rows, i64)>> {
        Ok(match &mut self.input {
            Input::Lines(input) => {
                let mut lines = Vec::with_capacity(BLOCK_BYTES + (BLOCK_BYTES >> 4));
                input
                    .by_ref()
                    .take(BLOCK_BYTES as u64)
                    .read_to_end(&mut lines)?;
                if lines.is_empty() {
                    return Ok(None);
                }
                if lines.last() != Some(&b'\n') {
                    input.read_until(b'\n', &mut lines)?;
                }
                let count = count_lines(&lines);
                Some((Rows::Lines(lines), count))
            }
            Input::Records { reader, columns } => {
                let records = reader
                    .records()
                    .take(BLOCK_RECORDS)
                    .map(|record| {
                        record.map_err(|error| match error.kind() {
                            csv::ErrorKind::Utf8 { .. } => "invalid_utf8",
                            _ => "malformed_row",
                        })
                    })
                    .collect::<Vec<_>>();
                let count = records.len() as i64;
                (count > 0).then(|| {
                    let columns = Arc::clone(columns);
                    (Rows::Records { records, columns }, count)
                })
            }
        })
    }
}

impl Iterator for Blocks {
    type Item = Result<Block>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        match self.read() {
            Ok(None) => None,
            Ok(Some((rows, count))) => {
                let first = self.next;
                self.next += count;
                Some(Ok(Block { first, rows }))
            }
            Err(source) => {
                self.failed = true;
                Some(Err(Error::io_path(
                    "failed to read",
                    &self.described,
                    source,
                )))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_are_counted_as_they_are_read() {
        for lines in [
            &b""[..],
            b"\n",
            b"a",
            b"a\n",
            b"a\nb",
            b"a\r\nb\r\n",
            b"\na\n\nb\n",
            b"  \na\n \t\n\r\nb",
            b" a\n b\n",
        ] {
            let read = full_lines(lines).count();
            assert_eq!(count_lines(lines), read as i64, "{lines:?}");
        }
    }

    #[test]
    fn a_text_field_borrows_the_line_unless_it_is_escaped() {
        let line = br#"{"properties": {"number": "7", "street": "Caf\u00e9 Row", "city": null}, "geometry": {"coordinates": [1.5, 2.5]}}"#;
        let row = parse_feature(line).expect("row");
        assert!(matches!(
            row.properties.number,
            Some(Text(Cow::Borrowed("7")))
        ));
        assert!(matches!(
            &row.properties.street,
            Some(Text(Cow::Owned(street))) if street == "Caf\u{e9} Row"
        ));
        assert!(row.properties.city.is_none());
        assert_eq!(row.point(), Ok([1.5, 2.5]));
        for line in [
            &br#"{"properties": {"number": 7, "street": "Row"}, "geometry": {"coordinates": [1, 2]}}"#[..],
            b"{",
        ] {
            assert_eq!(parse_feature(line).err(), Some("malformed_row"));
        }
    }
}
