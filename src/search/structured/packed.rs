use crate::{
    error::Result,
    util::{
        bits::{self, BitWriter},
        codec::{get_u8, get_u64, put_u64, read_u32_le},
    },
};

pub(super) const BLOCK: usize = 128;
const SHORT: usize = 4;
const HEADER: usize = 9;

pub(super) fn width_of(range: u32) -> u32 {
    bits::width(u64::from(range))
}

pub(super) fn packed_bytes(count: usize, width: u32) -> Option<usize> {
    let bits = count.checked_mul(usize::try_from(width).ok()?)?;
    Some(bits.div_ceil(8))
}

pub(super) fn pack_bits(out: &mut Vec<u8>, values: impl IntoIterator<Item = u32>, width: u32) {
    let mut writer = BitWriter::new(out);
    for value in values {
        writer.put(u64::from(value), width);
    }
    writer.finish();
}

pub(super) fn bits_at(data: &[u8], bit: usize, width: u32) -> Option<u32> {
    match width <= u32::BITS {
        true => bits::get(data, bit, width).map(|value| value as u32),
        false => None,
    }
}

pub(super) fn encode_list(out: &mut Vec<u8>, values: &[u32]) -> Result<()> {
    if values.len() <= SHORT {
        for value in values {
            out.extend_from_slice(&value.to_le_bytes());
        }
        return Ok(());
    }
    let headers = out.len();
    out.resize(headers + values.len().div_ceil(BLOCK) * HEADER, 0);
    let data = out.len();
    for (index, block) in values.chunks(BLOCK).enumerate() {
        let (min, max) = block.iter().fold((u32::MAX, 0), |(min, max), value| {
            (min.min(*value), max.max(*value))
        });
        let width = width_of(max - min);
        let offset = u32::try_from(out.len() - data)?;
        let at = headers + index * HEADER;
        out[at..at + 4].copy_from_slice(&min.to_le_bytes());
        out[at + 4] = width as u8;
        out[at + 5..at + HEADER].copy_from_slice(&offset.to_le_bytes());
        pack_bits(out, block.iter().map(|value| value - min), width);
    }
    Ok(())
}

fn header(data: &[u8], at: usize) -> Option<(u32, u32, usize)> {
    let min = read_u32_le(data, at)?;
    let width = u32::from(*data.get(at.checked_add(4)?)?);
    let offset = usize::try_from(read_u32_le(data, at.checked_add(5)?)?).ok()?;
    Some((min, width, offset))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct List {
    start: usize,
    len: usize,
}

impl List {
    pub(super) fn open(data: &[u8], start: usize, len: usize) -> Option<Self> {
        if len <= SHORT {
            let end = start.checked_add(len.checked_mul(4)?)?;
            return (end <= data.len()).then_some(Self { start, len });
        }
        let blocks = len.div_ceil(BLOCK);
        let base = start.checked_add(blocks.checked_mul(HEADER)?)?;
        for block in 0..blocks {
            let (_, width, offset) = header(data, start + block * HEADER)?;
            let count = (len - block * BLOCK).min(BLOCK);
            let end = base
                .checked_add(offset)?
                .checked_add(packed_bytes(count, width)?)?;
            if width > u32::BITS || end > data.len() {
                return None;
            }
        }
        Some(Self { start, len })
    }

    pub(super) fn len(self) -> usize {
        self.len
    }

    pub(super) fn get(self, data: &[u8], index: usize) -> u32 {
        if self.len <= SHORT {
            let at = self.start + index * 4;
            return u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]);
        }
        let at = self.start + index / BLOCK * HEADER;
        let min = u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]);
        let width = u32::from(data[at + 4]);
        if width == 0 {
            return min;
        }
        let offset = u32::from_le_bytes([data[at + 5], data[at + 6], data[at + 7], data[at + 8]]);
        let base = self.start + self.len.div_ceil(BLOCK) * HEADER + offset as usize;
        let bit = base * 8 + index % BLOCK * width as usize;
        min.wrapping_add(bits_at(data, bit, width).unwrap_or_default())
    }

    pub(super) fn values(self, data: &[u8]) -> impl Iterator<Item = u32> + '_ {
        (0..self.len).map(move |index| self.get(data, index))
    }
}

pub(super) fn encode_ascending(out: &mut Vec<u8>, values: &[u32]) {
    put_u64(out, values.len() as u64);
    let mut previous = 0;
    for block in values.chunks(BLOCK) {
        put_u64(out, u64::from(block[0] - previous));
        let gaps = block.windows(2).map(|pair| pair[1] - pair[0]);
        let width = width_of(gaps.clone().max().unwrap_or(0));
        out.push(width as u8);
        pack_bits(out, gaps, width);
        previous = block[block.len() - 1];
    }
}

pub(super) fn decode_ascending(mut input: &[u8], limit: usize, out: &mut Vec<u32>) -> Option<()> {
    let count = usize::try_from(get_u64(&mut input).ok()?).ok()?;
    if count > limit {
        return None;
    }
    let mut previous = 0u32;
    let mut left = count;
    while left > 0 {
        let gaps = left.min(BLOCK) - 1;
        let mut value = previous.checked_add(u32::try_from(get_u64(&mut input).ok()?).ok()?)?;
        let width = u32::from(get_u8(&mut input).ok()?);
        out.push(value);
        for gap in 0..gaps {
            value = value.checked_add(bits_at(input, gap.checked_mul(width as usize)?, width)?)?;
            out.push(value);
        }
        input = input.get(packed_bytes(gaps, width)?..)?;
        previous = value;
        left -= gaps + 1;
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lists() -> Vec<Vec<u32>> {
        let mut lists = vec![
            vec![],
            vec![7],
            vec![1, 2, 3, u32::MAX],
            vec![5, 4, 3, 2, 1],
            vec![u32::MAX; 5],
            vec![0, u32::MAX, 0, u32::MAX, 0],
        ];
        for len in [128, 129, 300] {
            lists.push((0..len).map(|at| at * 7 + 3).collect());
            lists.push((0..len).map(|at| u32::MAX - at * 13).collect());
            lists.push(
                (0..len)
                    .map(|at: u32| at.wrapping_mul(2_654_435_761) >> (at % 32))
                    .collect(),
            );
        }
        lists
    }

    #[test]
    fn a_list_reads_back_every_value_by_index() {
        let mut data = vec![0xAA; 3];
        let mut placed = Vec::new();
        for values in lists() {
            let start = data.len();
            encode_list(&mut data, &values).expect("encodes");
            placed.push((start, values));
        }
        for (start, values) in placed {
            let list = List::open(&data, start, values.len()).expect("valid list");
            assert_eq!(list.len(), values.len());
            assert_eq!(list.values(&data).collect::<Vec<_>>(), values);
        }
    }

    #[test]
    fn a_list_past_its_section_does_not_open() {
        let values = (0..200).map(|at| at * 1000).collect::<Vec<u32>>();
        let mut data = Vec::new();
        encode_list(&mut data, &values).expect("encodes");
        assert!(List::open(&data, 0, values.len()).is_some());
        assert!(List::open(&data[..data.len() - 1], 0, values.len()).is_none());
        assert!(List::open(&data, 0, values.len() + 200).is_none());
        assert!(List::open(&data, data.len() - 4, 2).is_none());
        assert!(List::open(&data, usize::MAX - 2, 3).is_none());
        let mut wide = data.clone();
        wide[4] = 33;
        assert!(List::open(&wide, 0, values.len()).is_none());
        let mut far = data.clone();
        far[9 + 5..9 + 9].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(List::open(&far, 0, values.len()).is_none());
    }

    #[test]
    fn an_ascending_list_reads_back_in_order() {
        for len in [0usize, 1, 4, 5, 128, 129, 257] {
            let values = (0..len as u32)
                .map(|at| at * at + at)
                .chain((len > 0).then_some(u32::MAX))
                .collect::<Vec<_>>();
            let mut data = Vec::new();
            encode_ascending(&mut data, &values);
            let mut out = Vec::new();
            decode_ascending(&data, usize::MAX, &mut out).expect("decodes");
            assert_eq!(out, values);
            if !values.is_empty() {
                assert!(decode_ascending(&data, values.len() - 1, &mut Vec::new()).is_none());
                let cut = &data[..data.len() - 1];
                if values.len() > 1 {
                    assert!(decode_ascending(cut, usize::MAX, &mut Vec::new()).is_none());
                }
            }
        }
    }
}
