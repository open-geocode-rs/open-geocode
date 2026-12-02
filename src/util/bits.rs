use crate::error::{Error, Result};

pub(crate) const PADDING: usize = 16;

pub(crate) fn width(range: u64) -> u32 {
    u64::BITS - range.leading_zeros()
}

pub(crate) struct BitWriter<'a> {
    out: &'a mut Vec<u8>,
    pending: u128,
    bits: u32,
}

impl<'a> BitWriter<'a> {
    pub(crate) fn new(out: &'a mut Vec<u8>) -> Self {
        Self {
            out,
            pending: 0,
            bits: 0,
        }
    }

    pub(crate) fn put(&mut self, value: u64, width: u32) {
        debug_assert!(width <= u64::BITS && (width == u64::BITS || value >> width == 0));
        if width == 0 {
            return;
        }
        self.pending |= u128::from(value) << self.bits;
        self.bits += width;
        while self.bits >= 8 {
            self.out.push(self.pending as u8);
            self.pending >>= 8;
            self.bits -= 8;
        }
    }

    pub(crate) fn finish(self) {
        if self.bits > 0 {
            self.out.push(self.pending as u8);
        }
    }
}

pub(crate) fn get(data: &[u8], bit: usize, width: u32) -> Option<u64> {
    if width == 0 {
        return Some(0);
    }
    if width > u64::BITS || bit.checked_add(width as usize)? > data.len().checked_mul(8)? {
        return None;
    }
    let byte = bit / 8;
    let word = match data.get(byte..byte + PADDING) {
        Some(window) => u128::from_le_bytes(window.try_into().ok()?),
        None => {
            let mut window = [0; PADDING];
            let tail = data.get(byte..)?;
            window[..tail.len()].copy_from_slice(tail);
            u128::from_le_bytes(window)
        }
    };
    let mask = u64::MAX >> (u64::BITS - width);
    Some((word >> (bit % 8)) as u64 & mask)
}

pub(crate) const RICE_QUOTIENT_CAP: u32 = 24;
const ESCAPE_WIDTH_BITS: u32 = 6;
const RICE_K_BITS: u32 = 6;
const PACKED_WIDTH_BITS: u32 = 7;

fn low_bits(value: u64, width: u32) -> u64 {
    if width >= u64::BITS {
        value
    } else {
        value & ((1 << width) - 1)
    }
}

impl BitWriter<'_> {
    pub(crate) fn put_low(&mut self, value: u64, width: u32) {
        self.put(low_bits(value, width), width);
    }

    fn put_ones(&mut self, count: u32) {
        let mut remaining = count;
        while remaining > 0 {
            let take = remaining.min(u64::BITS);
            self.put(low_bits(u64::MAX, take), take);
            remaining -= take;
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct BitReader<'a> {
    data: &'a [u8],
    bit: usize,
}

impl<'a> BitReader<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self { data, bit: 0 }
    }

    pub(crate) fn starting_at(data: &'a [u8], bit: usize) -> Result<Self> {
        if data.len().checked_mul(8).is_none_or(|bits| bit > bits) {
            return Err(truncated());
        }
        Ok(Self { data, bit })
    }

    pub(crate) fn remaining(&self) -> u64 {
        (self.data.len() as u64 * 8).saturating_sub(self.bit as u64)
    }

    pub(crate) fn peek(&self) -> (u64, u32) {
        let byte = self.bit / 8;
        let shift = (self.bit % 8) as u32;
        if let Some(word) = byte
            .checked_add(8)
            .and_then(|end| self.data.get(byte..end))
            .and_then(|word| <[u8; 8]>::try_from(word).ok())
        {
            return (u64::from_le_bytes(word) >> shift, u64::BITS - shift);
        }
        let available = self.remaining().min(u64::from(u64::BITS)) as u32;
        (get(self.data, self.bit, available).unwrap_or(0), available)
    }

    pub(crate) fn get(&mut self, width: u32) -> Result<u64> {
        let (window, available) = self.peek();
        let value = if width <= available {
            low_bits(window, width)
        } else {
            get(self.data, self.bit, width).ok_or_else(truncated)?
        };
        self.bit += width as usize;
        Ok(value)
    }

    pub(crate) fn position(&self) -> usize {
        self.bit
    }

    pub(crate) fn skip(&mut self, bits: u32) {
        self.bit += bits as usize;
    }

    fn ones(&mut self, cap: u32) -> Result<u32> {
        let window = self.remaining().min(u64::from(cap) + 1) as u32;
        let ones = get(self.data, self.bit, window)
            .ok_or_else(truncated)?
            .trailing_ones()
            .min(cap);
        let consumed = ones + u32::from(ones < cap);
        if u64::from(consumed) > self.remaining() {
            return Err(truncated());
        }
        self.bit += consumed as usize;
        Ok(ones)
    }
}

fn truncated() -> Error {
    Error::Decode("a bit-packed field is truncated")
}

pub(crate) fn put_rice(out: &mut BitWriter<'_>, value: u64, k: u32) {
    let quotient = value >> k;
    if quotient < u64::from(RICE_QUOTIENT_CAP) {
        out.put_ones(quotient as u32);
        out.put(0, 1);
        out.put_low(value, k);
    } else {
        out.put_ones(RICE_QUOTIENT_CAP);
        let value_width = width(value);
        out.put(u64::from(value_width - 1), ESCAPE_WIDTH_BITS);
        out.put(value, value_width);
    }
}

pub(crate) fn get_rice(input: &mut BitReader<'_>, k: u32) -> Result<u64> {
    let (window, available) = input.peek();
    let quotient = window.trailing_ones();
    let used = quotient + 1 + k;
    if quotient < RICE_QUOTIENT_CAP && used <= available {
        input.bit += used as usize;
        return Ok(u64::from(quotient) << k | low_bits(window >> (quotient + 1), k));
    }
    let quotient = input.ones(RICE_QUOTIENT_CAP)?;
    if quotient < RICE_QUOTIENT_CAP {
        let low = input.get(k)?;
        let high = u64::from(quotient)
            .checked_shl(k)
            .ok_or(Error::Decode("a Rice parameter is out of range"))?;
        Ok(high | low)
    } else {
        let value_width = input.get(ESCAPE_WIDTH_BITS)? as u32 + 1;
        input.get(value_width)
    }
}

fn rice_cost(values: &[u64], k: u32) -> u64 {
    values
        .iter()
        .map(|value| {
            let quotient = value >> k;
            if quotient < u64::from(RICE_QUOTIENT_CAP) {
                quotient + 1 + u64::from(k)
            } else {
                u64::from(RICE_QUOTIENT_CAP + ESCAPE_WIDTH_BITS + width(*value))
            }
        })
        .sum()
}

fn best_rice(values: &[u64]) -> (u32, u64) {
    if values.is_empty() {
        return (0, 0);
    }
    let mean = values.iter().map(|value| u128::from(*value)).sum::<u128>() / values.len() as u128;
    let center = width(u64::try_from(mean).unwrap_or(u64::MAX));
    (center.saturating_sub(3)..=(center + 1).min(63))
        .map(|k| (k, rice_cost(values, k)))
        .min_by_key(|(k, cost)| (*cost, *k))
        .unwrap_or_else(|| (0, rice_cost(values, 0)))
}

pub(crate) fn put_rice_run(out: &mut BitWriter<'_>, values: &[u64]) {
    let (k, _) = best_rice(values);
    out.put(u64::from(k), RICE_K_BITS);
    for value in values {
        put_rice(out, *value, k);
    }
}

pub(crate) fn get_rice_run(input: &mut BitReader<'_>, count: usize) -> Result<Vec<u64>> {
    let k = input.get(RICE_K_BITS)? as u32;
    if count as u64 > input.remaining() {
        return Err(truncated());
    }
    (0..count).map(|_| get_rice(input, k)).collect()
}

fn packed_cost(values: &[u64], packed_width: u32) -> Option<u64> {
    if packed_width == 0 {
        return values.iter().all(|value| *value == 0).then_some(0);
    }
    let escape = low_bits(u64::MAX, packed_width);
    let escapes: u64 = values
        .iter()
        .filter(|value| packed_width < u64::BITS && **value >= escape)
        .map(|value| u64::from(ESCAPE_WIDTH_BITS + width(*value)))
        .sum();
    Some(values.len() as u64 * u64::from(packed_width) + escapes)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Code {
    Rice(u32),
    Packed(u32),
}

impl Code {
    pub(crate) fn choose(values: &[u64]) -> Self {
        let (k, rice) = best_rice(values);
        let packed = (0..=u64::BITS)
            .filter_map(|packed_width| {
                packed_cost(values, packed_width).map(|cost| (cost, packed_width))
            })
            .min();
        match packed {
            Some((cost, packed_width))
                if cost + u64::from(PACKED_WIDTH_BITS) < rice + u64::from(RICE_K_BITS) =>
            {
                Self::Packed(packed_width)
            }
            _ => Self::Rice(k),
        }
    }

    pub(crate) fn cost(self, values: &[u64]) -> u64 {
        match self {
            Self::Rice(k) => rice_cost(values, k),
            Self::Packed(packed_width) => packed_cost(values, packed_width).unwrap_or(0),
        }
    }

    pub(crate) fn write(self, out: &mut BitWriter<'_>) {
        match self {
            Self::Rice(k) => {
                out.put(0, 1);
                out.put(u64::from(k), RICE_K_BITS);
            }
            Self::Packed(packed_width) => {
                out.put(1, 1);
                out.put(u64::from(packed_width), PACKED_WIDTH_BITS);
            }
        }
    }

    pub(crate) fn read(input: &mut BitReader<'_>) -> Result<Self> {
        if input.get(1)? == 0 {
            return Ok(Self::Rice(input.get(RICE_K_BITS)? as u32));
        }
        let packed_width = input.get(PACKED_WIDTH_BITS)? as u32;
        if packed_width > u64::BITS {
            return Err(Error::Decode("a bit-packed field is too wide"));
        }
        Ok(Self::Packed(packed_width))
    }

    pub(crate) fn put(self, out: &mut BitWriter<'_>, value: u64) {
        match self {
            Self::Rice(k) => put_rice(out, value, k),
            Self::Packed(0) => {}
            Self::Packed(u64::BITS) => out.put(value, u64::BITS),
            Self::Packed(packed_width) => {
                let escape = low_bits(u64::MAX, packed_width);
                if value < escape {
                    out.put(value, packed_width);
                } else {
                    out.put(escape, packed_width);
                    let value_width = width(value);
                    out.put(u64::from(value_width - 1), ESCAPE_WIDTH_BITS);
                    out.put(value, value_width);
                }
            }
        }
    }

    pub(crate) fn take(self, window: u64, available: u32) -> Option<(u64, u32)> {
        match self {
            Self::Rice(k) => {
                let quotient = window.trailing_ones();
                let used = quotient + 1 + k;
                (quotient < RICE_QUOTIENT_CAP && used <= available).then(|| {
                    let low = low_bits(window >> (quotient + 1), k);
                    (u64::from(quotient) << k | low, used)
                })
            }
            Self::Packed(packed_width) => {
                let value = low_bits(window, packed_width);
                (packed_width <= available
                    && (packed_width == 0
                        || packed_width == u64::BITS
                        || value != low_bits(u64::MAX, packed_width)))
                .then_some((value, packed_width))
            }
        }
    }

    pub(crate) fn get(self, input: &mut BitReader<'_>) -> Result<u64> {
        match self {
            Self::Rice(k) => get_rice(input, k),
            Self::Packed(packed_width) => {
                let value = input.get(packed_width)?;
                if packed_width == 0
                    || packed_width == u64::BITS
                    || value != low_bits(u64::MAX, packed_width)
                {
                    return Ok(value);
                }
                let value_width = input.get(ESCAPE_WIDTH_BITS)? as u32 + 1;
                input.get(value_width)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_values_of_every_width() {
        let values = (0..=64u32)
            .map(|width| {
                (
                    width,
                    0xA5C3_5A3C_F00F_0FF1_u64
                        .checked_shr(64 - width)
                        .unwrap_or(0),
                )
            })
            .collect::<Vec<_>>();
        let mut out = Vec::new();
        let mut writer = BitWriter::new(&mut out);
        for &(width, value) in &values {
            writer.put(value, width);
            writer.put(u64::from(width % 2), 1);
        }
        writer.finish();
        let mut bit = 0;
        for &(width, value) in &values {
            assert_eq!(get(&out, bit, width), Some(value), "width {width}");
            bit += width as usize;
            assert_eq!(get(&out, bit, 1), Some(u64::from(width % 2)));
            bit += 1;
        }
        assert_eq!(get(&out, out.len() * 8, 1), None);
        assert_eq!(get(&out, out.len() * 8 - 1, 2), None);
        assert_eq!(get(&out, usize::MAX, 1), None);
        assert_eq!(get(&out, 0, 65), None);
    }

    #[test]
    fn widths_cover_the_range() {
        assert_eq!(width(0), 0);
        assert_eq!(width(1), 1);
        assert_eq!(width(255), 8);
        assert_eq!(width(256), 9);
        assert_eq!(width(u64::MAX), 64);
    }

    fn round_trip_code(values: &[u64]) {
        let code = Code::choose(values);
        let mut out = Vec::new();
        let mut writer = BitWriter::new(&mut out);
        code.write(&mut writer);
        for value in values {
            code.put(&mut writer, *value);
        }
        writer.put(0b101, 3);
        writer.finish();
        let mut input = BitReader::new(&out);
        let read = Code::read(&mut input).expect("code");
        assert_eq!(read, code);
        let start = input.position();
        for value in values {
            let (window, available) = input.peek();
            let before = input.position();
            if let Some((taken, used)) = read.take(window, available) {
                assert_eq!(taken, *value, "{code:?}");
                assert_eq!(read.get(&mut input).expect("value"), *value, "{code:?}");
                assert_eq!(input.position() - before, used as usize);
            } else {
                assert_eq!(read.get(&mut input).expect("value"), *value, "{code:?}");
            }
        }
        assert_eq!((input.position() - start) as u64, code.cost(values));
        assert_eq!(input.get(3).expect("trailer"), 0b101);
    }

    #[test]
    fn rice_round_trips_small_values_and_escaped_outliers() {
        for k in [0, 1, 5, 31, 63] {
            let values = [0, 1, 2, 23, 24, 1 << 20, u64::MAX, u64::MAX >> 1, 7];
            let mut out = Vec::new();
            let mut writer = BitWriter::new(&mut out);
            for value in values {
                put_rice(&mut writer, value, k);
            }
            writer.finish();
            let mut input = BitReader::new(&out);
            for value in values {
                assert_eq!(get_rice(&mut input, k).expect("rice"), value, "k {k}");
            }
        }
    }

    #[test]
    fn rice_runs_pick_a_parameter_and_round_trip() {
        let values: Vec<u64> = (0..500).map(|index| (index * 7919) % 1000).collect();
        let mut out = Vec::new();
        let mut writer = BitWriter::new(&mut out);
        put_rice_run(&mut writer, &values);
        put_rice_run(&mut writer, &[]);
        writer.finish();
        let mut input = BitReader::new(&out);
        assert_eq!(get_rice_run(&mut input, values.len()).expect("run"), values);
        assert_eq!(
            get_rice_run(&mut input, 0).expect("empty"),
            Vec::<u64>::new()
        );
    }

    #[test]
    fn codes_round_trip_in_either_mode() {
        round_trip_code(&[]);
        round_trip_code(&[0]);
        round_trip_code(&[0; 63]);
        round_trip_code(&[3, 3, 3, 4, 3, 3, 3, 2]);
        round_trip_code(&[1, 2, 1, 1, u64::MAX, 2, 1, 1 << 40, 0]);
        round_trip_code(&[u64::MAX; 5]);
        round_trip_code(&[7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7]);
        round_trip_code(&(0..63).map(|index| index * 1_000_003).collect::<Vec<_>>());
        for packed_width in [0, 1, 3, 63, 64] {
            let mut out = Vec::new();
            let mut writer = BitWriter::new(&mut out);
            let code = Code::Packed(packed_width);
            let values: Vec<u64> = if packed_width == 0 {
                vec![0; 4]
            } else {
                vec![0, 1, 2, 7, u64::MAX, 1 << 62]
            };
            for value in &values {
                code.put(&mut writer, *value);
            }
            writer.finish();
            let mut input = BitReader::new(&out);
            for value in &values {
                assert_eq!(code.get(&mut input).expect("value"), *value);
            }
        }
    }

    #[test]
    fn a_truncated_code_is_an_error() {
        let mut out = Vec::new();
        let mut writer = BitWriter::new(&mut out);
        let code = Code::Rice(3);
        code.write(&mut writer);
        code.put(&mut writer, 1 << 50);
        writer.finish();
        for cut in 0..out.len() {
            let mut input = BitReader::new(&out[..cut]);
            if let Ok(code) = Code::read(&mut input) {
                assert!(code.get(&mut input).is_err());
            }
        }
        assert!(BitReader::starting_at(&out, out.len() * 8 + 1).is_err());
    }
}
