use std::{io::Cursor, ops::Range};

use rayon::prelude::*;
use shapefile::ReadableShape;

use crate::error::{Error, Result};

const HEADER_BYTES: usize = 100;
const LENGTH_AT: Range<usize> = 24..28;
const RECORD_HEADER_BYTES: usize = 8;
const CHUNK_BYTES: usize = 1 << 18;

pub(super) struct Shapes {
    bytes: Vec<u8>,
    end: usize,
}

struct Chunk {
    rows: Range<usize>,
    bytes: Range<usize>,
}

impl Shapes {
    pub(super) fn open(bytes: Vec<u8>) -> std::result::Result<Self, shapefile::Error> {
        let reader = shapefile::ShapeReader::new(Cursor::new(&bytes))?;
        let end = usize::try_from(reader.header().file_length)
            .unwrap_or(0)
            .saturating_mul(2);
        Ok(Self { bytes, end })
    }

    fn chunks(&self, rows: usize) -> Result<Vec<Chunk>> {
        let mut chunks = Vec::with_capacity(self.end / CHUNK_BYTES + 1);
        let (mut row, mut at) = (0, HEADER_BYTES);
        while at < self.end {
            let (first_row, start) = (row, at);
            while at < self.end && at - start < CHUNK_BYTES {
                let length = self
                    .bytes
                    .get(at + 4..at + RECORD_HEADER_BYTES)
                    .and_then(|length| length.try_into().ok())
                    .and_then(|length| usize::try_from(i32::from_be_bytes(length)).ok())
                    .ok_or(Error::Decode("a shape record has no length"))?;
                at += RECORD_HEADER_BYTES + length * 2;
                row += 1;
            }
            if at > self.bytes.len() {
                return Err(Error::Decode("a shape record is cut short"));
            }
            chunks.push(Chunk {
                rows: first_row..row,
                bytes: start..at,
            });
        }
        if row != rows {
            return Err(Error::BadInput(format!(
                "a shape file holds {row} shapes for the {rows} rows of its table"
            )));
        }
        Ok(chunks)
    }

    fn read<S: ReadableShape>(
        &self,
        chunk: &Chunk,
        mut visit: impl FnMut(usize, S) -> Result<()>,
    ) -> Result<()> {
        let mut file = Vec::with_capacity(HEADER_BYTES + chunk.bytes.len());
        file.extend_from_slice(&self.bytes[..HEADER_BYTES]);
        file.extend_from_slice(&self.bytes[chunk.bytes.clone()]);
        let length = i32::try_from(file.len() / 2)?;
        file[LENGTH_AT].copy_from_slice(&length.to_be_bytes());
        let damaged = |error: shapefile::Error| Error::BadInput(format!("a shape: {error}"));
        let mut reader = shapefile::ShapeReader::new(Cursor::new(file)).map_err(damaged)?;
        for (row, shape) in chunk.rows.clone().zip(reader.iter_shapes_as::<S>()) {
            visit(row, shape.map_err(damaged)?)?;
        }
        Ok(())
    }

    pub(super) fn map_rows<S: ReadableShape, R: Send>(
        &self,
        rows: usize,
        check: impl Fn() -> Result<()> + Sync,
        work: impl Fn(usize, S, &mut Vec<R>) -> Result<()> + Sync,
    ) -> Result<Vec<R>> {
        let parts = self
            .chunks(rows)?
            .into_par_iter()
            .map(|chunk| {
                check()?;
                let mut found = Vec::new();
                self.read(&chunk, |row, shape| work(row, shape, &mut found))?;
                Ok(found)
            })
            .collect::<Result<Vec<_>>>()?;
        let mut all = Vec::with_capacity(parts.iter().map(Vec::len).sum());
        all.extend(parts.into_iter().flatten());
        Ok(all)
    }
}

#[cfg(test)]
mod tests {
    use shapefile::{Point, Polyline};

    use super::*;

    fn lines(count: usize) -> Vec<u8> {
        let mut file = Cursor::new(Vec::new());
        let mut writer = shapefile::ShapeWriter::new(&mut file);
        for row in 0..count {
            let points = (0..row % 5 + 2).map(|step| Point::new(row as f64, step as f64));
            writer
                .write_shape(&Polyline::new(points.collect()))
                .expect("a line");
        }
        writer.finalize().expect("the file");
        drop(writer);
        file.into_inner()
    }

    fn read(shapes: &Shapes, rows: usize) -> Result<Vec<(usize, f64, usize)>> {
        shapes.map_rows(
            rows,
            || Ok(()),
            |row, line: Polyline, out| {
                let points = &line.parts()[0];
                out.push((row, points[0].x, points.len()));
                Ok(())
            },
        )
    }

    #[test]
    fn every_shape_is_read_once_beside_its_row_across_chunks() {
        let count = 3 * CHUNK_BYTES / 100;
        let shapes = Shapes::open(lines(count)).expect("shapes");
        assert!(shapes.chunks(count).expect("chunks").len() > 2);
        let expected = (0..count)
            .map(|row| (row, row as f64, row % 5 + 2))
            .collect::<Vec<_>>();
        assert_eq!(read(&shapes, count).expect("rows"), expected);
        let none = Shapes::open(lines(0)).expect("an empty file");
        assert_eq!(read(&none, 0).expect("no rows"), []);
    }

    #[test]
    fn a_shape_file_with_more_or_fewer_shapes_than_table_rows_is_an_error() {
        let shapes = Shapes::open(lines(4)).expect("shapes");
        assert_eq!(read(&shapes, 4).expect("rows").len(), 4);
        for rows in [0, 3, 5] {
            assert_eq!(
                read(&shapes, rows).unwrap_err().to_string(),
                format!("a shape file holds 4 shapes for the {rows} rows of its table")
            );
        }
    }

    #[test]
    fn a_cut_or_damaged_shape_file_is_an_error_and_never_a_panic() {
        let bytes = lines(4);
        for len in 0..bytes.len() {
            let read = Shapes::open(bytes[..len].to_vec()).map(|shapes| read(&shapes, 4));
            assert!(!matches!(read, Ok(Ok(_))), "{len}");
        }
        for at in 0..bytes.len() {
            let mut damaged = bytes.clone();
            damaged[at] ^= 0xff;
            if let Ok(shapes) = Shapes::open(damaged) {
                let _ = read(&shapes, 4);
            }
        }
    }
}
