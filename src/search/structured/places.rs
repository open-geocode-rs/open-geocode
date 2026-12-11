use std::{
    fs,
    io::{BufWriter, Write},
};

use super::packed::{BLOCK, List, bits_at, encode_list, pack_bits, width_of};
use crate::{
    error::{Error, Result},
    util::codec::{read_u32_le, read_u64_le},
};

const EXTENT_BYTES: usize = 16;
const HEADER: usize = 13;
const FOOTER: usize = 16;
const SHORT: usize = 4;

pub(super) fn encode_cells(out: &mut Vec<u8>, cells: &[u32]) -> Result<bool> {
    if cells.len() <= SHORT {
        encode_list(out, cells)?;
        return Ok(false);
    }
    out.extend_from_slice(&u16::try_from(cells.len())?.to_le_bytes());
    encode_list(out, cells)?;
    Ok(true)
}

#[derive(Debug)]
pub(super) struct PlaceTableWriter {
    extents: BufWriter<fs::File>,
    headers: Vec<u8>,
    packed: Vec<u8>,
    block: Vec<(u64, bool)>,
    count: u64,
}

impl PlaceTableWriter {
    pub(super) fn new(file: fs::File) -> Self {
        Self {
            extents: BufWriter::with_capacity(1 << 20, file),
            headers: Vec::new(),
            packed: Vec::new(),
            block: Vec::with_capacity(BLOCK),
            count: 0,
        }
    }

    pub(super) fn push(&mut self, extent: [i32; 4], start: u64, long: bool) -> Result<()> {
        for side in extent {
            self.extents.write_all(&side.to_le_bytes())?;
        }
        self.block.push((start, long));
        self.count += 1;
        if self.block.len() == BLOCK {
            self.seal()?;
        }
        Ok(())
    }

    fn seal(&mut self) -> Result<()> {
        let Some(&(base, _)) = self.block.first() else {
            return Ok(());
        };
        let values = self
            .block
            .iter()
            .map(|&(start, long)| {
                let relative = start
                    .checked_sub(base)
                    .and_then(|relative| relative.checked_mul(2))
                    .ok_or_else(|| Error::Inconsistent("place cells run backwards".into()))?;
                Ok(u32::try_from(relative | u64::from(long))?)
            })
            .collect::<Result<Vec<_>>>()?;
        let width = width_of(values.iter().copied().max().unwrap_or(0));
        self.headers.extend_from_slice(&base.to_le_bytes());
        self.headers
            .extend_from_slice(&u32::try_from(self.packed.len())?.to_le_bytes());
        self.headers.push(width as u8);
        pack_bits(&mut self.packed, values, width);
        self.block.clear();
        Ok(())
    }

    pub(super) fn finish(mut self, end: u64) -> Result<()> {
        self.seal()?;
        self.extents.write_all(&self.headers)?;
        self.extents.write_all(&self.packed)?;
        self.extents.write_all(&self.count.to_le_bytes())?;
        self.extents.write_all(&end.to_le_bytes())?;
        self.extents.flush()?;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct PlaceTable {
    count: usize,
    blocks: usize,
    headers: usize,
    packed: usize,
    end: u64,
}

pub(super) struct PlaceEntry {
    pub(super) extent: [i32; 4],
    pub(super) cells: Option<List>,
}

impl PlaceTable {
    pub(super) fn open(table: &[u8]) -> Result<Self> {
        let malformed = || Error::Decode("gazetteer places table is malformed");
        let footer = table.len().checked_sub(FOOTER).ok_or_else(malformed)?;
        let count = read_u64_le(table, footer).ok_or_else(malformed)?;
        let end = read_u64_le(table, footer + 8).ok_or_else(malformed)?;
        let count = usize::try_from(count)?;
        let blocks = count.div_ceil(BLOCK);
        let headers = count.checked_mul(EXTENT_BYTES).ok_or_else(malformed)?;
        let packed = blocks
            .checked_mul(HEADER)
            .and_then(|bytes| bytes.checked_add(headers))
            .filter(|packed| *packed <= footer)
            .ok_or_else(malformed)?;
        Ok(Self {
            count,
            blocks,
            headers,
            packed,
            end,
        })
    }

    fn header(&self, table: &[u8], block: usize) -> Option<(u64, usize, u32)> {
        let at = self.headers.checked_add(block.checked_mul(HEADER)?)?;
        let base = read_u64_le(table, at)?;
        let data = usize::try_from(read_u32_le(table, at + 8)?).ok()?;
        let width = u32::from(*table.get(at + 12)?);
        Some((base, data, width))
    }

    #[inline]
    pub(super) fn get(&self, table: &[u8], cells: &[u8], place: u64) -> Option<PlaceEntry> {
        let place = usize::try_from(place)
            .ok()
            .filter(|place| *place < self.count)?;
        let side =
            |at: usize| read_u32_le(table, place * EXTENT_BYTES + at).map(|side| side as i32);
        let extent = [side(0)?, side(4)?, side(8)?, side(12)?];
        let (block, index) = (place / BLOCK, place % BLOCK);
        let (base, data, width) = self.header(table, block)?;
        let bits = self.packed.checked_add(data)?.checked_mul(8)?;
        let value = |index: usize| bits_at(table, bits.checked_add(index * width as usize)?, width);
        let held = value(index)?;
        let start = base.checked_add(u64::from(held >> 1))?;
        let next = match (
            index + 1 < BLOCK.min(self.count - block * BLOCK),
            block + 1 < self.blocks,
        ) {
            (true, _) => base.checked_add(u64::from(value(index + 1)? >> 1))?,
            (false, true) => self.header(table, block + 1)?.0,
            (false, false) => self.end,
        };
        let bytes = usize::try_from(next.checked_sub(start)?).ok()?;
        let start = usize::try_from(start).ok()?;
        let list = match held & 1 == 1 {
            true => {
                let len =
                    u16::from_le_bytes([*cells.get(start)?, *cells.get(start.checked_add(1)?)?]);
                List::open(cells, start + 2, usize::from(len))?
            }
            false if bytes % 4 == 0 && bytes / 4 <= SHORT => List::open(cells, start, bytes / 4)?,
            false => return None,
        };
        Some(PlaceEntry {
            extent,
            cells: (list.len() > 0).then_some(list),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_place_table_reads_back_every_place() {
        let dir = crate::test_support::TempDir::new("structured-places");
        let path = dir.join("places");
        let mut writer = PlaceTableWriter::new(fs::File::create(&path).expect("create"));
        let mut cells = Vec::new();
        let mut expected = Vec::new();
        for place in 0..300u32 {
            let len = match place % 7 {
                0 => 0,
                1 => 1,
                2 => 4,
                3 => 5,
                4 => 128,
                5 => 129,
                _ => (place as usize * 31) % 4096,
            };
            let list = (0..len)
                .map(|at| {
                    if len > 4 && at + 1 == len {
                        u32::MAX
                    } else {
                        at as u32 * 3 + place
                    }
                })
                .collect::<Vec<_>>();
            let start = cells.len() as u64;
            let long = match len {
                0 => false,
                _ => encode_cells(&mut cells, &list).expect("encodes"),
            };
            let extent = [place as i32, -(place as i32), i32::MAX, i32::MIN];
            writer.push(extent, start, long).expect("push");
            expected.push((extent, list));
        }
        let end = cells.len() as u64;
        writer.finish(end).expect("finish");
        let table = fs::read(&path).expect("read");
        let reader = PlaceTable::open(&table).expect("opens");
        for (place, (extent, list)) in expected.iter().enumerate() {
            let entry = reader.get(&table, &cells, place as u64).expect("place");
            assert_eq!(entry.extent, *extent);
            let held = entry
                .cells
                .map(|cells_of| cells_of.values(&cells).collect::<Vec<_>>())
                .unwrap_or_default();
            assert_eq!(held, *list, "place {place}");
            assert_eq!(entry.cells.is_none(), list.is_empty());
        }
        assert!(reader.get(&table, &cells, expected.len() as u64).is_none());
        assert!(reader.get(&table, &cells[..8], 4).is_none());
        assert!(PlaceTable::open(&table[..table.len() - 1]).is_err());
    }
}
