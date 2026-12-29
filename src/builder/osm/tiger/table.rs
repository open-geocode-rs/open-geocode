use std::borrow::Cow;

use crate::error::{Error, Result};

const HEADER_BYTES: usize = 32;
const FIELD_BYTES: usize = 32;
const NAME_BYTES: usize = 11;
const FIELD_LENGTH_AT: usize = 16;
const END_OF_FIELDS: u8 = b'\r';

pub(super) struct Table {
    bytes: Vec<u8>,
    first_row: usize,
    row_bytes: usize,
    rows: usize,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Column {
    start: usize,
    len: usize,
}

impl Table {
    pub(super) fn open(bytes: Vec<u8>) -> Result<Self> {
        let Some(&[_, _, _, _, a, b, c, d, e, f, g, h]) = bytes.first_chunk() else {
            return Err(Error::Decode("a DBF table has no header"));
        };
        let table = Self {
            rows: u32::from_le_bytes([a, b, c, d]) as usize,
            first_row: usize::from(u16::from_le_bytes([e, f])),
            row_bytes: usize::from(u16::from_le_bytes([g, h])),
            bytes,
        };
        table
            .rows
            .checked_mul(table.row_bytes)
            .and_then(|rows| rows.checked_add(table.first_row))
            .filter(|end| *end <= table.bytes.len())
            .ok_or(Error::Decode("a DBF table is truncated"))?;
        Ok(table)
    }

    pub(super) fn rows(&self) -> usize {
        self.rows
    }

    pub(super) fn column(&self, name: &str) -> Result<Column> {
        let fields = self
            .bytes
            .get(HEADER_BYTES..self.first_row)
            .unwrap_or_default()
            .as_chunks::<FIELD_BYTES>()
            .0
            .iter()
            .take_while(|field| field[0] != END_OF_FIELDS);
        let mut start = 1;
        for field in fields {
            let len = usize::from(field[FIELD_LENGTH_AT]);
            let stated = field[..NAME_BYTES].split(|byte| *byte == 0).next();
            if stated == Some(name.as_bytes()) && start + len <= self.row_bytes {
                return Ok(Column { start, len });
            }
            start += len;
        }
        Err(Error::BadInput(format!("a DBF table has no {name} column")))
    }

    pub(super) fn text(&self, row: usize, column: Column) -> Cow<'_, str> {
        let at = self.first_row + row * self.row_bytes + column.start;
        let value = &self.bytes[at..at + column.len];
        let end = value
            .iter()
            .rposition(|byte| !matches!(byte, 0 | b' '))
            .map_or(0, |last| last + 1);
        String::from_utf8_lossy(value[..end].trim_ascii_start())
    }

    pub(super) fn number(&self, row: usize, column: Column) -> Option<u64> {
        self.text(row, column).parse().ok()
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use shapefile::dbase::{FieldValue, Record, TableWriterBuilder};

    use super::*;

    fn table(rows: &[(Option<f64>, Option<&str>)]) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut writer = TableWriterBuilder::new()
            .add_numeric_field("TLID".try_into().unwrap(), 10, 0)
            .add_character_field("FULLNAME".try_into().unwrap(), 12)
            .build_with_dest(Cursor::new(&mut bytes));
        for (line, name) in rows {
            let mut row = Record::default();
            row.insert("TLID".into(), FieldValue::Numeric(*line));
            let name = name.map(str::to_string);
            row.insert("FULLNAME".into(), FieldValue::Character(name));
            writer.write_record(&row).unwrap();
        }
        writer.finalize().unwrap();
        drop(writer);
        bytes
    }

    #[test]
    fn a_table_reads_the_columns_asked_for() {
        let bytes = table(&[(Some(123_456_789.0), Some("Cañon Rd")), (None, None)]);
        let table = Table::open(bytes).unwrap();
        let [line, name] = ["TLID", "FULLNAME"].map(|column| table.column(column).unwrap());
        let read = |row| (table.number(row, line), table.text(row, name).into_owned());
        assert_eq!(table.rows(), 2);
        assert_eq!(read(0), (Some(123_456_789), "Cañon Rd".to_string()));
        assert_eq!(read(1), (None, String::new()));
        let missing = table.column("ZIPL").unwrap_err();
        assert_eq!(missing.to_string(), "a DBF table has no ZIPL column");
    }

    #[test]
    fn a_damaged_table_is_an_error_or_a_wrong_value_but_never_a_panic() {
        let bytes = table(&[(Some(7.0), Some("Elm St"))]);
        for len in 0..bytes.len() - 1 {
            assert!(Table::open(bytes[..len].to_vec()).is_err(), "{len}");
        }
        for at in 0..bytes.len() {
            let mut damaged = bytes.clone();
            damaged[at] ^= 0xff;
            let Ok(table) = Table::open(damaged) else {
                continue;
            };
            for column in ["TLID", "FULLNAME"]
                .into_iter()
                .flat_map(|name| table.column(name))
            {
                for row in 0..table.rows() {
                    table.text(row, column);
                }
            }
        }
    }
}
