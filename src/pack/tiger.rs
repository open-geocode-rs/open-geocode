use rayon::prelude::*;

use crate::{
    container::{Bytes, Container},
    error::{Error, Result},
    pack::RowIndex,
    util::{
        bits::{self, BitReader, BitWriter, Code},
        codec::{get_u8, get_u64, put_u64, read_u64_le, unzigzag, zigzag},
    },
};

pub(crate) const SECTION: &str = "tiger/address_ranges";
pub(crate) const VERSION: u32 = 2;
pub(crate) const DATASET: &str = "tiger:2026:addrfeat";
const FRACTION_BITS: u32 = 24;
const FRACTION_SCALE: f32 = 16_777_215.0;
const CHUNK_STREETS: usize = 32;
const CHUNK_CODES: usize = 128;
const CHUNK_CODE_BITS: u32 = 7;
const CHUNKS_PER_TASK: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Range {
    pub street: RowIndex,
    pub from: u32,
    pub to: u32,
    pub start: f32,
    pub end: f32,
    pub zip: Option<u32>,
    pub line: u32,
    pub step: u8,
    pub side: u8,
}

impl Range {
    pub(crate) fn fraction(self, number: u32) -> Option<f64> {
        let (low, high) = self.bounds();
        if !(low..=high).contains(&number)
            || !number
                .abs_diff(self.from)
                .is_multiple_of(u32::from(self.step))
        {
            return None;
        }
        let along = if self.from == self.to {
            0.5
        } else {
            f64::from(number.abs_diff(self.from)) / f64::from(self.from.abs_diff(self.to))
        };
        Some(f64::from(self.start) + along * f64::from(self.end - self.start))
    }

    pub(crate) fn number_at(self, fraction: f64) -> Option<u32> {
        let (start, end) = (f64::from(self.start), f64::from(self.end));
        if !(start.min(end)..=start.max(end)).contains(&fraction) || start == end {
            return None;
        }
        let step = u32::from(self.step);
        let span = self.from.abs_diff(self.to);
        let steps =
            (f64::from(span) * (fraction - start) / (end - start) / f64::from(step)).round();
        let offset = (steps as u32 * step).min(span);
        Some(if self.from <= self.to {
            self.from + offset
        } else {
            self.from - offset
        })
    }

    pub(crate) fn side_key(self, side: u8) -> u64 {
        u64::from(self.line) * 2 + u64::from(side == b'R')
    }

    pub(crate) fn id(self, number: u32) -> String {
        format!(
            "derived:tiger:{}:{}:{number}",
            self.line,
            char::from(self.side)
        )
    }

    pub(crate) fn parity(self) -> char {
        match (self.step, self.from % 2) {
            (2, 0) => 'E',
            (2, _) => 'O',
            _ => 'B',
        }
    }

    pub(crate) fn bounds(self) -> (u32, u32) {
        (self.from.min(self.to), self.from.max(self.to))
    }

    pub(crate) fn postcode(self) -> Option<String> {
        self.zip.map(|zip| format!("{zip:05}"))
    }
}

fn pack_fraction(fraction: f32) -> u64 {
    (fraction * FRACTION_SCALE).round() as u64
}

fn unpack_fraction(packed: u64) -> f32 {
    packed as f32 / FRACTION_SCALE
}

fn corrupt() -> Error {
    Error::Decode("a TIGER section is corrupt")
}

fn encode_chunks<T: Sync>(
    entries: &[T],
    stride: usize,
    key: impl Fn(&T) -> u64 + Sync,
    write: impl Fn(&[T], BitWriter<'_>) + Sync,
) -> Vec<u8> {
    let parts = entries
        .par_chunks(stride * CHUNKS_PER_TASK)
        .map(|entries| {
            let mut directory = Vec::with_capacity(entries.len().div_ceil(stride));
            let mut body = Vec::new();
            for chunk in entries.chunks(stride) {
                directory.push((key(&chunk[0]), body.len() as u64));
                write(chunk, BitWriter::new(&mut body));
            }
            (directory, body)
        })
        .collect::<Vec<_>>();
    let mut directory = Vec::with_capacity(entries.len().div_ceil(stride));
    let mut start = 0;
    for (rows, body) in &parts {
        directory.extend(rows.iter().map(|(key, at)| (*key, start + at)));
        start += body.len() as u64;
    }
    let (last_key, last_start) = directory.last().copied().unwrap_or_default();
    let (key_width, start_width) = (bits::width(last_key), bits::width(last_start));
    let mut head = Vec::new();
    put_u64(&mut head, entries.len() as u64);
    head.push(key_width as u8);
    head.push(start_width as u8);
    let mut rows = BitWriter::new(&mut head);
    for (key, start) in directory {
        rows.put(key, key_width);
        rows.put(start, start_width);
    }
    rows.finish();
    let mut bytes = Vec::with_capacity(8 + head.len() + start as usize);
    bytes.extend((8 + head.len() as u64).to_le_bytes());
    bytes.extend(head);
    for (_, body) in parts {
        bytes.extend(body);
    }
    bytes
}

#[derive(Clone, Copy)]
struct Chunk<'a> {
    first_key: u64,
    len: usize,
    bits: BitReader<'a>,
}

struct Chunks {
    entries: usize,
    stride: usize,
    key_width: u32,
    start_width: u32,
    directory: Bytes,
    body: Bytes,
}

impl Chunks {
    fn open(container: &Container, section: &str, stride: usize) -> Result<Option<Self>> {
        container
            .optional_section(section, VERSION)?
            .map(|bytes| Self::from_bytes(&bytes, stride))
            .transpose()
    }

    fn from_bytes(bytes: &Bytes, stride: usize) -> Result<Self> {
        let end = read_u64_le(bytes, 0)
            .and_then(|end| usize::try_from(end).ok())
            .ok_or_else(corrupt)?;
        let mut head = bytes.get(8..end).ok_or_else(corrupt)?;
        let entries = usize::try_from(get_u64(&mut head)?)?;
        let key_width = u32::from(get_u8(&mut head)?);
        let start_width = u32::from(get_u8(&mut head)?);
        let row_bits = entries
            .div_ceil(stride)
            .checked_mul((key_width + start_width) as usize)
            .ok_or_else(corrupt)?;
        if key_width > u64::BITS || start_width > u64::BITS || head.len() != row_bits.div_ceil(8) {
            return Err(corrupt());
        }
        Ok(Self {
            entries,
            stride,
            key_width,
            start_width,
            directory: bytes.slice(end - head.len()..end),
            body: bytes.slice(end..bytes.len()),
        })
    }

    fn row(&self, chunk: usize) -> Option<(u64, usize)> {
        let bit = chunk * (self.key_width + self.start_width) as usize;
        let key = bits::get(&self.directory, bit, self.key_width)?;
        let start = bits::get(
            &self.directory,
            bit + self.key_width as usize,
            self.start_width,
        )?;
        Some((key, usize::try_from(start).ok()?))
    }

    fn holding(&self, key: u64) -> Option<Chunk<'_>> {
        let count = self.entries.div_ceil(self.stride);
        let (mut low, mut high) = (0, count);
        while low < high {
            let middle = low + (high - low) / 2;
            if self.row(middle)?.0 <= key {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        let chunk = low.checked_sub(1)?;
        let (first_key, start) = self.row(chunk)?;
        let end = if low < count {
            self.row(low)?.1
        } else {
            self.body.len()
        };
        Some(Chunk {
            first_key,
            len: (self.entries - chunk * self.stride).min(self.stride),
            bits: BitReader::new(self.body.get(start..end)?),
        })
    }
}

fn put_column(out: &mut BitWriter<'_>, values: &[u64]) {
    let code = Code::choose(values);
    code.write(out);
    for value in values {
        code.put(out, *value);
    }
}

struct Column(Code);

impl Column {
    fn read(input: &mut BitReader<'_>) -> Result<Self> {
        Code::read(input).map(Self)
    }

    fn values(input: &mut BitReader<'_>, count: usize) -> Result<Vec<u64>> {
        let column = Self::read(input)?;
        (0..count).map(|_| column.0.get(input)).collect()
    }
}

#[derive(Default)]
struct RangeColumns {
    street_gaps: Vec<u64>,
    street_rows: Vec<u64>,
    shapes: Vec<u64>,
    lines: Vec<u64>,
    zips: Vec<u64>,
    line_froms: Vec<u64>,
    line_spans: Vec<u64>,
    side_froms: Vec<u64>,
    side_spans: Vec<u64>,
    fraction_counts: Vec<u64>,
    fraction_gaps: Vec<u64>,
    fraction_refs: Vec<(u64, u32)>,
}

const SHAPE_SAME_LINE: u64 = 1;
const SHAPE_RIGHT: u64 = 2;
const SHAPE_EVERY_NUMBER: u64 = 4;
const SHAPE_WIDTH_BITS: u32 = 2;
const ZIP_REPEATED: u64 = 0;
const ZIP_MISSING: u64 = 1;
const ZIP_CHANGED: u64 = 2;

#[derive(Clone, Copy, Default)]
struct PreviousRange {
    line: u32,
    from: u32,
    to: u32,
    zip: Option<u32>,
}

fn difference(value: u32, from: u32) -> i64 {
    i64::from(value) - i64::from(from)
}

fn moved(from: u32, by: i64) -> Result<u32> {
    i64::from(from)
        .checked_add(by)
        .and_then(|value| u32::try_from(value).ok())
        .ok_or_else(corrupt)
}

impl RangeColumns {
    fn street(&mut self, ranges: &[Range], previous: &mut PreviousRange) {
        self.street_rows.push(ranges.len() as u64 - 1);
        let mut fractions = ranges
            .iter()
            .flat_map(|range| [pack_fraction(range.start), pack_fraction(range.end)])
            .collect::<Vec<_>>();
        fractions.sort_unstable();
        fractions.dedup();
        self.fraction_counts.push(fractions.len() as u64 - 1);
        self.fraction_gaps.push(fractions[0]);
        self.fraction_gaps
            .extend(fractions.windows(2).map(|pair| pair[1] - pair[0] - 1));
        let ref_width = bits::width(fractions.len() as u64 - 1);
        let mut above: Option<&Range> = None;
        for range in ranges {
            let same_line = above.is_some_and(|above| {
                above.line == range.line
                    && pack_fraction(above.start) == pack_fraction(range.start)
                    && pack_fraction(above.end) == pack_fraction(range.end)
            });
            let mut shape = 0;
            if range.side == b'R' {
                shape |= SHAPE_RIGHT;
            }
            if range.step != 2 {
                shape |= SHAPE_EVERY_NUMBER;
            }
            let from = zigzag(difference(range.from, previous.from));
            let span = difference(range.to, range.from);
            if same_line {
                shape |= SHAPE_SAME_LINE;
                self.side_froms.push(from);
                let side_span = span - difference(previous.to, previous.from);
                self.side_spans.push(zigzag(side_span));
            } else {
                self.lines
                    .push(zigzag(difference(range.line, previous.line)));
                self.line_froms.push(from);
                self.line_spans.push(zigzag(span));
                for fraction in [range.start, range.end] {
                    let at = fractions.partition_point(|held| *held < pack_fraction(fraction));
                    self.fraction_refs.push((at as u64, ref_width));
                }
            }
            self.shapes.push(shape);
            self.zips.push(match (range.zip, previous.zip) {
                (zip, held) if zip == held => ZIP_REPEATED,
                (None, _) => ZIP_MISSING,
                (Some(zip), held) => {
                    ZIP_CHANGED + zigzag(difference(zip, held.unwrap_or_default()))
                }
            });
            *previous = PreviousRange {
                line: range.line,
                from: range.from,
                to: range.to,
                zip: range.zip,
            };
            above = Some(range);
        }
    }

    fn write(&self, mut out: BitWriter<'_>) {
        put_column(&mut out, &self.street_gaps);
        put_column(&mut out, &self.street_rows);
        let widest = self.shapes.iter().copied().max().unwrap_or_default();
        let shape_width = bits::width(widest).max(1);
        out.put(u64::from(shape_width), SHAPE_WIDTH_BITS);
        for shape in &self.shapes {
            out.put(*shape, shape_width);
        }
        for column in [
            &self.zips,
            &self.lines,
            &self.line_froms,
            &self.line_spans,
            &self.side_froms,
            &self.side_spans,
            &self.fraction_counts,
            &self.fraction_gaps,
        ] {
            put_column(&mut out, column);
        }
        for (at, width) in &self.fraction_refs {
            out.put(*at, *width);
        }
        out.finish();
    }
}

fn ranges_in(chunk: Chunk<'_>, street: RowIndex) -> Result<Vec<Range>> {
    let Chunk {
        first_key,
        len,
        bits: mut input,
    } = chunk;
    let input = &mut input;
    let mut wanted = (first_key == street).then_some(0);
    let mut key = first_key;
    for (at, gap) in Column::values(input, len - 1)?.into_iter().enumerate() {
        key = key
            .checked_add(gap)
            .and_then(|key| key.checked_add(1))
            .ok_or_else(corrupt)?;
        if key == street {
            wanted = Some(at + 1);
        }
    }
    let Some(wanted) = wanted else {
        return Ok(Vec::new());
    };
    let street_rows = Column::values(input, len)?;
    let shape_width = input.get(SHAPE_WIDTH_BITS)? as u32;
    let rows = street_rows
        .iter()
        .try_fold(0usize, |total, rows| {
            total
                .checked_add(usize::try_from(*rows).ok()?)?
                .checked_add(1)
        })
        .filter(|rows| shape_width > 0 && *rows as u64 <= input.remaining())
        .ok_or_else(corrupt)?;
    let shapes = (0..rows)
        .map(|_| input.get(shape_width))
        .collect::<Result<Vec<_>>>()?;
    let sides = shapes
        .iter()
        .filter(|shape| **shape & SHAPE_SAME_LINE != 0)
        .count();
    let zips = Column::values(input, rows)?;
    let mut lines = Column::values(input, rows - sides)?.into_iter();
    let mut line_froms = Column::values(input, rows - sides)?.into_iter();
    let mut line_spans = Column::values(input, rows - sides)?.into_iter();
    let mut side_froms = Column::values(input, sides)?.into_iter();
    let mut side_spans = Column::values(input, sides)?.into_iter();
    let fraction_counts = Column::values(input, len)?;
    let distinct = fraction_counts
        .iter()
        .try_fold(0usize, |total, count| {
            total
                .checked_add(usize::try_from(*count).ok()?)?
                .checked_add(1)
        })
        .filter(|distinct| *distinct <= 2 * rows)
        .ok_or_else(corrupt)?;
    let mut fraction_gaps = Column::values(input, distinct)?.into_iter();
    let mut found = Vec::new();
    let mut previous = PreviousRange::default();
    let mut rows = shapes.into_iter().zip(zips);
    for (at, (count, distinct)) in street_rows.into_iter().zip(fraction_counts).enumerate() {
        let mut fraction = 0u64;
        let fractions = (0..=distinct)
            .map(|index| {
                fraction = fraction
                    .checked_add(fraction_gaps.next()?)?
                    .checked_add(u64::from(index > 0))?;
                (fraction >> FRACTION_BITS == 0).then(|| unpack_fraction(fraction))
            })
            .collect::<Option<Vec<_>>>()
            .ok_or_else(corrupt)?;
        let ref_width = bits::width(distinct);
        let mut ends = [0.0; 2];
        for (shape, zip) in rows.by_ref().take(usize::try_from(count)? + 1) {
            let next = |column: &mut std::vec::IntoIter<u64>| {
                column.next().map(unzigzag).ok_or_else(corrupt)
            };
            let held_span = difference(previous.to, previous.from);
            if shape & SHAPE_SAME_LINE != 0 {
                previous.from = moved(previous.from, next(&mut side_froms)?)?;
                let span = held_span.checked_add(next(&mut side_spans)?);
                previous.to = moved(previous.from, span.ok_or_else(corrupt)?)?;
            } else {
                previous.line = moved(previous.line, next(&mut lines)?)?;
                previous.from = moved(previous.from, next(&mut line_froms)?)?;
                previous.to = moved(previous.from, next(&mut line_spans)?)?;
                for end in &mut ends {
                    let at = usize::try_from(input.get(ref_width)?)?;
                    *end = *fractions.get(at).ok_or_else(corrupt)?;
                }
            }
            previous.zip = match zip {
                ZIP_REPEATED => previous.zip,
                ZIP_MISSING => None,
                changed => Some(moved(
                    previous.zip.unwrap_or_default(),
                    unzigzag(changed - ZIP_CHANGED),
                )?),
            };
            if at == wanted {
                found.push(Range {
                    street,
                    from: previous.from,
                    to: previous.to,
                    start: ends[0],
                    end: ends[1],
                    zip: previous.zip,
                    line: previous.line,
                    step: if shape & SHAPE_EVERY_NUMBER != 0 {
                        1
                    } else {
                        2
                    },
                    side: if shape & SHAPE_RIGHT != 0 { b'R' } else { b'L' },
                });
            }
        }
        if at == wanted {
            break;
        }
    }
    Ok(found)
}

pub(crate) fn encode(mut ranges: Vec<Range>) -> Vec<u8> {
    if ranges.is_empty() {
        return Vec::new();
    }
    ranges.par_sort_unstable_by_key(|range| {
        (
            range.street,
            range.line,
            range.side,
            range.from,
            range.to,
            range.zip,
            range.start.to_bits(),
            range.end.to_bits(),
        )
    });
    ranges.dedup();
    let streets = ranges
        .chunk_by(|left, right| left.street == right.street)
        .collect::<Vec<_>>();
    encode_chunks(
        &streets,
        CHUNK_STREETS,
        |ranges| ranges[0].street,
        |streets, out| {
            let mut columns = RangeColumns::default();
            let mut previous = PreviousRange::default();
            columns.street_gaps.extend(
                streets
                    .windows(2)
                    .map(|pair| pair[1][0].street - pair[0][0].street - 1),
            );
            for ranges in streets {
                columns.street(ranges, &mut previous);
            }
            columns.write(out);
        },
    )
}

#[derive(Default)]
pub(crate) struct Ranges(Option<Chunks>);

impl Ranges {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    pub(crate) fn open(container: &Container) -> Result<Self> {
        Chunks::open(container, SECTION, CHUNK_STREETS).map(Self)
    }

    pub(crate) fn for_street(&self, street: RowIndex) -> Result<Vec<Range>> {
        self.0
            .as_ref()
            .and_then(|chunks| chunks.holding(street))
            .map_or_else(|| Ok(Vec::new()), |chunk| ranges_in(chunk, street))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RANGE: Range = Range {
        street: 18,
        from: 151,
        to: 101,
        start: 0.25,
        end: 0.75,
        zip: Some(2809),
        line: 2_481_480,
        step: 2,
        side: b'R',
    };

    fn ranges(bytes: Vec<u8>) -> Result<Ranges> {
        Chunks::from_bytes(&Bytes::new(bytes), CHUNK_STREETS).map(|chunks| Ranges(Some(chunks)))
    }

    fn blocks(bytes: Vec<u8>) -> Result<Blocks> {
        Chunks::from_bytes(&Bytes::new(bytes), CHUNK_CODES).map(|chunks| Blocks(Some(chunks)))
    }

    fn stored(fraction: f32) -> f32 {
        unpack_fraction(pack_fraction(fraction))
    }

    fn many_ranges() -> Vec<Range> {
        (0..100u32)
            .flat_map(|at| {
                let left = Range {
                    street: u64::from(7 + at * at),
                    from: 2 + at * 100,
                    to: 98 + at * 90,
                    start: stored(at as f32 / 200.0),
                    end: stored(1.0),
                    zip: (at % 5 != 0).then_some(2_800 + at / 9),
                    line: 9_000_000 - at * 77_777,
                    step: 2,
                    side: b'L',
                };
                let right = Range {
                    from: left.from + 1,
                    to: left.to + 3,
                    side: b'R',
                    ..left
                };
                let next_line = Range {
                    from: 0,
                    to: 0,
                    start: left.end,
                    end: left.start,
                    zip: Some(99_999),
                    line: left.line + 1,
                    step: 1,
                    ..left
                };
                [left, right, next_line]
                    .into_iter()
                    .take(1 + at as usize % 3)
            })
            .collect()
    }

    #[test]
    fn a_descending_odd_range_keeps_its_side_zip_and_line_direction() {
        let written = Range {
            start: 0.85,
            end: 0.25,
            ..RANGE
        };
        let held = ranges(encode(vec![written])).unwrap();
        let [decoded] = held.for_street(18).unwrap()[..] else {
            panic!("one range");
        };
        assert_eq!(decoded.postcode().as_deref(), Some("02809"));
        assert_eq!(decoded.side, b'R');
        assert_eq!(decoded.line, 2_481_480);
        assert_eq!(decoded.fraction(130), None);
        assert_eq!(decoded.fraction(153), None);
        assert!((decoded.fraction(125).unwrap() - 0.538).abs() < 0.000001);
    }

    #[test]
    fn every_street_reads_back_its_own_ranges_from_any_chunk() {
        let written = many_ranges();
        let held = ranges(encode(written.clone())).unwrap();
        for street in 0..=written.last().unwrap().street + 1 {
            let expected = written
                .iter()
                .filter(|range| range.street == street)
                .copied()
                .collect::<Vec<_>>();
            assert_eq!(held.for_street(street).unwrap(), expected, "{street}");
        }
    }

    #[test]
    fn a_street_of_identical_ranges_on_consecutive_lines_reads_back() {
        let written = (0..5_000)
            .map(|at| Range {
                start: 0.0,
                end: 1.0,
                line: at,
                ..RANGE
            })
            .collect::<Vec<_>>();
        let held = ranges(encode(written.clone())).unwrap();
        assert_eq!(held.for_street(18).unwrap(), written);
    }

    #[test]
    fn a_block_code_is_found_for_its_record_in_any_index_row_and_for_no_other() {
        let entries = (0..700)
            .map(|at| (10 + 3 * at, 440_070_001_011_000 + at * at % 11))
            .collect::<Vec<_>>();
        let held = blocks(encode_blocks(entries.clone())).unwrap();
        for (record_id, code) in entries {
            assert_eq!(
                held.value(record_id).unwrap(),
                Some(code as i64),
                "{record_id}"
            );
            assert_eq!(held.value(record_id + 1).unwrap(), None, "{record_id}");
        }
        assert_eq!(held.value(9).unwrap(), None);
    }

    #[test]
    fn a_damaged_tiger_section_is_an_error_or_a_wrong_answer_but_never_a_panic() {
        let codes = (0..300).map(|at| (2 * at, at % 7)).collect();
        for (bytes, streets) in [(encode(many_ranges()), true), (encode_blocks(codes), false)] {
            for at in 0..bytes.len() {
                let mut damaged = bytes.clone();
                damaged[at] ^= 0xff;
                for damaged in [damaged, bytes[..at].to_vec()] {
                    for key in [0, 7, 107, 5_000] {
                        if streets {
                            let _ = ranges(damaged.clone()).map(|held| held.for_street(key));
                        } else {
                            let _ = blocks(damaged.clone()).map(|held| held.value(key));
                        }
                    }
                }
            }
        }
        assert!(ranges(encode(many_ranges())[..20].to_vec()).is_err());
    }
}

pub(crate) const BLOCKS_SECTION: &str = "tiger/blocks2020";
pub(crate) const BLOCKS_DATASET: &str = "tiger:2026:tabblock20";
pub(crate) const HISTORICAL_SECTION: &str = "tiger/blocks2010";
pub(crate) const SIDE_BLOCKS_SECTION: &str = "tiger/side_blocks";
pub(crate) const SIDE_ZIPS_SECTION: &str = "tiger/side_zips";
pub(crate) const ZCTA_SECTION: &str = "tiger/zcta";

pub(crate) fn encode_unambiguous(mut entries: Vec<(RowIndex, u64)>) -> Vec<u8> {
    entries.par_sort_unstable();
    entries.dedup();
    let agreed = entries
        .chunk_by(|left, right| left.0 == right.0)
        .filter_map(|chunk| {
            if let [entry] = chunk {
                Some(*entry)
            } else {
                None
            }
        })
        .collect();
    encode_blocks(agreed)
}

pub(crate) fn encode_blocks(mut entries: Vec<(RowIndex, u64)>) -> Vec<u8> {
    if entries.is_empty() {
        return Vec::new();
    }
    entries.par_sort_unstable();
    entries.dedup_by_key(|entry| entry.0);
    encode_chunks(&entries, CHUNK_CODES, |(id, _)| *id, write_codes)
}

fn write_codes(entries: &[(RowIndex, u64)], mut out: BitWriter<'_>) {
    let gaps = entries
        .windows(2)
        .map(|pair| pair[1].0 - pair[0].0 - 1)
        .collect::<Vec<_>>();
    let mut recent = Vec::<u64>::new();
    let mut last_new = 0;
    let mut new_codes = Vec::new();
    let ranks = entries
        .iter()
        .map(|(_, code)| {
            let rank = recent
                .iter()
                .position(|held| held == code)
                .unwrap_or_else(|| {
                    new_codes.push(zigzag((*code as i64).wrapping_sub(last_new)));
                    last_new = *code as i64;
                    recent.push(*code);
                    recent.len() - 1
                });
            recent[..=rank].rotate_right(1);
            rank as u64
        })
        .collect::<Vec<_>>();
    out.put(new_codes.len() as u64 - 1, CHUNK_CODE_BITS);
    put_column(&mut out, &gaps);
    out.put(new_codes[0], u64::BITS);
    put_column(&mut out, &new_codes[1..]);
    put_column(&mut out, &ranks);
    out.finish();
}

#[derive(Default)]
pub(crate) struct Blocks(Option<Chunks>);

impl Blocks {
    pub(crate) fn open(container: &Container, section: &str) -> Result<Self> {
        Chunks::open(container, section, CHUNK_CODES).map(Self)
    }

    pub(crate) fn code(&self, record_id: RowIndex) -> Result<Option<String>> {
        Ok(self.value(record_id)?.map(|code| format!("{code:015}")))
    }

    pub(crate) fn postcode(&self, record_id: RowIndex) -> Result<Option<String>> {
        Ok(self.value(record_id)?.map(|code| format!("{code:05}")))
    }

    pub(crate) fn value(&self, record_id: RowIndex) -> Result<Option<i64>> {
        self.0
            .as_ref()
            .and_then(|chunks| chunks.holding(record_id))
            .map_or(Ok(None), |chunk| code_in(chunk, record_id))
    }
}

fn code_in(chunk: Chunk<'_>, record_id: RowIndex) -> Result<Option<i64>> {
    let Chunk {
        first_key,
        len,
        bits: mut input,
    } = chunk;
    let input = &mut input;
    let distinct = input.get(CHUNK_CODE_BITS)? as usize + 1;
    let gaps = Column::read(input)?;
    let mut wanted = (first_key == record_id).then_some(0);
    let mut key = first_key;
    for at in 1..len {
        key = gaps
            .0
            .get(input)?
            .checked_add(1)
            .and_then(|gap| key.checked_add(gap))
            .ok_or_else(corrupt)?;
        if key == record_id {
            wanted = Some(at);
        }
    }
    let Some(wanted) = wanted else {
        return Ok(None);
    };
    let mut new_codes = [0i64; CHUNK_CODES];
    let mut code = unzigzag(input.get(u64::BITS)?);
    new_codes[0] = code;
    let new_code = Column::read(input)?;
    for held in &mut new_codes[1..distinct] {
        code = code
            .checked_add(unzigzag(new_code.0.get(input)?))
            .ok_or_else(corrupt)?;
        *held = code;
    }
    let ranks = Column::read(input)?;
    let mut recent = [0i64; CHUNK_CODES];
    let mut seen = 0;
    for _ in 0..=wanted {
        let rank = usize::try_from(ranks.0.get(input)?)?;
        if rank > seen || rank >= distinct {
            return Err(corrupt());
        }
        if rank == seen {
            recent[rank] = new_codes[seen];
            seen += 1;
        }
        recent[..=rank].rotate_right(1);
    }
    Ok(Some(recent[0]))
}
