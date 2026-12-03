use std::{
    fs,
    io::{BufWriter, Write},
};

use super::packed::{
    BLOCK, bits_at, decode_ascending, encode_ascending, pack_bits, packed_bytes, width_of,
};
use crate::{
    container::Bytes,
    error::{Error, Result},
    util::codec::{
        Delta, get_bytes, get_front, get_u64, put_bytes, put_front, put_u64, read_u32_le,
        read_u64_le,
    },
};

const BUCKET: usize = 16;
const HEADER: usize = 18;
const FOOTER: usize = 48;

#[derive(Debug)]
pub(super) struct CellStreetsWriter {
    out: BufWriter<fs::File>,
    entry: Vec<u8>,
    delta: Delta,
    names: u64,
    names_bytes: u64,
    buckets: Vec<u8>,
    countries: Vec<u8>,
    country: Option<Vec<u8>>,
    lists_bytes: u64,
    block: Vec<(u32, u64)>,
    headers: Vec<u8>,
    directory: Vec<u8>,
    cells: u64,
}

impl CellStreetsWriter {
    pub(super) fn new(file: fs::File) -> Self {
        Self {
            out: BufWriter::with_capacity(1 << 20, file),
            entry: Vec::new(),
            delta: Delta::default(),
            names: 0,
            names_bytes: 0,
            buckets: Vec::new(),
            countries: Vec::new(),
            country: None,
            lists_bytes: 0,
            block: Vec::with_capacity(BLOCK),
            headers: Vec::new(),
            directory: Vec::new(),
            cells: 0,
        }
    }

    pub(super) fn name(&mut self, country: &[u8], street: &[u8]) -> Result<u32> {
        let ordinal = u32::try_from(self.names)?;
        if self.country.as_deref() != Some(country) {
            put_u64(&mut self.countries, self.names);
            put_bytes(&mut self.countries, country);
            self.country = Some(country.to_vec());
        }
        if self.names.is_multiple_of(BUCKET as u64) {
            self.buckets
                .extend_from_slice(&u32::try_from(self.names_bytes)?.to_le_bytes());
            self.delta = Delta::default();
        }
        self.entry.clear();
        put_front(&mut self.entry, &mut self.delta, street);
        self.out.write_all(&self.entry)?;
        self.names_bytes += self.entry.len() as u64;
        self.names += 1;
        Ok(ordinal)
    }

    pub(super) fn cell(&mut self, cell: u32, names: &[u32]) -> Result<()> {
        if self.block.last().is_some_and(|(last, _)| *last >= cell) {
            return Err(Error::Inconsistent("street cells run backwards".into()));
        }
        self.entry.clear();
        encode_ascending(&mut self.entry, names);
        self.out.write_all(&self.entry)?;
        self.block.push((cell, self.lists_bytes));
        self.lists_bytes += self.entry.len() as u64;
        self.cells += 1;
        if self.block.len() == BLOCK {
            self.seal()?;
        }
        Ok(())
    }

    fn seal(&mut self) -> Result<()> {
        let (Some(&(first, base)), Some(&(last, end))) = (self.block.first(), self.block.last())
        else {
            return Ok(());
        };
        let (cell_width, offset_width) =
            (width_of(last - first), width_of(u32::try_from(end - base)?));
        self.headers.extend_from_slice(&first.to_le_bytes());
        self.headers.extend_from_slice(&base.to_le_bytes());
        self.headers
            .extend_from_slice(&u32::try_from(self.directory.len())?.to_le_bytes());
        self.headers.push(cell_width as u8);
        self.headers.push(offset_width as u8);
        pack_bits(
            &mut self.directory,
            self.block.iter().map(|(cell, _)| cell - first),
            cell_width,
        );
        let offsets = self
            .block
            .iter()
            .map(|(_, offset)| u32::try_from(offset - base))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        pack_bits(&mut self.directory, offsets, offset_width);
        self.block.clear();
        Ok(())
    }

    pub(super) fn finish(mut self) -> Result<()> {
        self.seal()?;
        self.out.write_all(&self.headers)?;
        self.out.write_all(&self.directory)?;
        self.out.write_all(&self.buckets)?;
        self.out.write_all(&self.countries)?;
        for value in [
            self.names,
            self.cells,
            self.names_bytes,
            self.lists_bytes,
            self.directory.len() as u64,
            self.countries.len() as u64,
        ] {
            self.out.write_all(&value.to_le_bytes())?;
        }
        self.out.flush()?;
        Ok(())
    }
}

#[derive(Debug)]
pub(super) struct CellStreets {
    bytes: Bytes,
    names: usize,
    cells: usize,
    lists: usize,
    headers: usize,
    directory: usize,
    buckets: usize,
    countries: Vec<(usize, Box<[u8]>)>,
}

impl CellStreets {
    pub(super) fn open(bytes: Bytes) -> Result<Self> {
        let malformed = || Error::Decode("street cells section is malformed");
        let footer = bytes.len().checked_sub(FOOTER).ok_or_else(malformed)?;
        let field = |at: usize| -> Result<usize> {
            let value = read_u64_le(&bytes, footer + at * 8).ok_or_else(malformed)?;
            Ok(usize::try_from(value)?)
        };
        let (names, cells) = (field(0)?, field(1)?);
        let lists = field(2)?;
        let parts = [
            field(3)?,
            cells
                .div_ceil(BLOCK)
                .checked_mul(HEADER)
                .ok_or_else(malformed)?,
            field(4)?,
            names
                .div_ceil(BUCKET)
                .checked_mul(4)
                .ok_or_else(malformed)?,
            field(5)?,
        ];
        let mut starts = [0; 5];
        let mut at = lists;
        for (start, len) in starts.iter_mut().zip(parts) {
            *start = at;
            at = at.checked_add(len).ok_or_else(malformed)?;
        }
        if at != footer || u32::try_from(names).is_err() {
            return Err(malformed());
        }
        let mut input = &bytes[starts[4]..footer];
        let mut countries = Vec::<(usize, Box<[u8]>)>::new();
        while !input.is_empty() {
            let first = usize::try_from(get_u64(&mut input)?)?;
            let country = get_bytes(&mut input)?.into();
            if first > names || countries.last().is_some_and(|(last, _)| *last > first) {
                return Err(malformed());
            }
            countries.push((first, country));
        }
        if names > 0 && countries.first().is_none_or(|(first, _)| *first != 0) {
            return Err(malformed());
        }
        Ok(Self {
            names,
            cells,
            lists,
            headers: starts[1],
            directory: starts[2],
            buckets: starts[3],
            countries,
            bytes,
        })
    }

    pub(super) fn len(&self) -> usize {
        self.cells
    }

    fn header(&self, block: usize) -> Option<(u32, usize, usize, u32, u32)> {
        let at = self.headers.checked_add(block.checked_mul(HEADER)?)?;
        let first = read_u32_le(&self.bytes, at)?;
        let base = usize::try_from(read_u64_le(&self.bytes, at + 4)?).ok()?;
        let data = usize::try_from(read_u32_le(&self.bytes, at + 12)?).ok()?;
        let cell_width = u32::from(*self.bytes.get(at + 16)?);
        let offset_width = u32::from(*self.bytes.get(at + 17)?);
        Some((first, base, data, cell_width, offset_width))
    }

    fn names_of(&self, cell: u32, out: &mut Vec<u32>) -> Option<()> {
        let (mut low, mut high) = (0, self.cells.div_ceil(BLOCK));
        while low < high {
            let middle = (low + high) / 2;
            if self.header(middle)?.0 <= cell {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        let block = low.checked_sub(1)?;
        let (first, base, data, cell_width, offset_width) = self.header(block)?;
        let count = (self.cells - block * BLOCK).min(BLOCK);
        let bits = self.directory.checked_add(data)?.checked_mul(8)?;
        let (mut low, mut high) = (0, count);
        while low < high {
            let middle = (low + high) / 2;
            let held = first.checked_add(bits_at(
                &self.bytes,
                bits + middle * cell_width as usize,
                cell_width,
            )?)?;
            match held.cmp(&cell) {
                std::cmp::Ordering::Less => low = middle + 1,
                std::cmp::Ordering::Greater => high = middle,
                std::cmp::Ordering::Equal => {
                    let offsets = bits + packed_bytes(count, cell_width)? * 8;
                    let relative = bits_at(
                        &self.bytes,
                        offsets + middle * offset_width as usize,
                        offset_width,
                    )?;
                    let at = self
                        .lists
                        .checked_add(base)?
                        .checked_add(usize::try_from(relative).ok()?)?;
                    return decode_ascending(self.bytes.get(at..)?, self.names, out);
                }
            }
        }
        Some(())
    }

    fn street_names(&self, ordinals: &[u32]) -> Vec<String> {
        let mut found = Vec::with_capacity(ordinals.len());
        let mut cursor: Option<(usize, usize, &[u8], Delta)> = None;
        for ordinal in ordinals {
            let ordinal = *ordinal as usize;
            let (bucket, index) = (ordinal / BUCKET, ordinal % BUCKET);
            if cursor
                .as_ref()
                .is_none_or(|(held, next, _, _)| *held != bucket || *next > index)
            {
                cursor = self
                    .bucket(bucket)
                    .map(|input| (bucket, 0, input, Delta::default()));
            }
            let Some((_, next, input, delta)) = cursor.as_mut() else {
                continue;
            };
            loop {
                let Ok(name) = get_front(input, delta) else {
                    cursor = None;
                    break;
                };
                *next += 1;
                if *next > index {
                    found.push(String::from_utf8_lossy(name).into_owned());
                    break;
                }
            }
        }
        found
    }

    fn bucket(&self, bucket: usize) -> Option<&[u8]> {
        let at = usize::try_from(read_u32_le(
            &self.bytes,
            self.buckets.checked_add(bucket.checked_mul(4)?)?,
        )?)
        .ok()?;
        self.bytes.get(at..self.lists)
    }

    pub(super) fn streets_in(&self, cells: &[u32], wanted: impl Fn(&[u8]) -> bool) -> Vec<String> {
        let mut ordinals = Vec::new();
        for cell in cells {
            let held = ordinals.len();
            if self.names_of(*cell, &mut ordinals).is_none() {
                ordinals.truncate(held);
            }
        }
        ordinals.sort_unstable();
        ordinals.dedup();
        let mut country = None;
        ordinals.retain(|ordinal| {
            let name = *ordinal as usize;
            if name >= self.names {
                return false;
            }
            let after = self.countries.partition_point(|(first, _)| *first <= name);
            if country.is_none_or(|(at, _)| at != after) {
                let keep = after
                    .checked_sub(1)
                    .is_some_and(|at| wanted(&self.countries[at].1));
                country = Some((after, keep));
            }
            country.is_some_and(|(_, keep)| keep)
        });
        let mut found = self.street_names(&ordinals);
        found.sort_unstable();
        found.dedup();
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn build(entries: &[(u32, &str, &str)]) -> CellStreets {
        let mut names = entries
            .iter()
            .map(|(_, street, country)| (country.as_bytes(), street.as_bytes()))
            .collect::<Vec<_>>();
        names.sort_unstable_by(|left, right| {
            let key = |(country, street): &(&[u8], &[u8])| [*country, &[0x1f], *street].concat();
            key(left).cmp(&key(right))
        });
        names.dedup();
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("cells");
        let mut writer = CellStreetsWriter::new(fs::File::create(&path).expect("create"));
        let mut ordinals = BTreeMap::new();
        for (country, street) in &names {
            let ordinal = writer.name(country, street).expect("name");
            ordinals.insert((*country, *street), ordinal);
        }
        let mut by_cell = BTreeMap::<u32, Vec<u32>>::new();
        for (cell, street, country) in entries {
            by_cell
                .entry(*cell)
                .or_default()
                .push(ordinals[&(country.as_bytes(), street.as_bytes())]);
        }
        for (cell, mut names) in by_cell {
            names.sort_unstable();
            names.dedup();
            writer.cell(cell, &names).expect("cell");
        }
        writer.finish().expect("finish");
        CellStreets::open(Bytes::new(fs::read(&path).expect("read"))).expect("opens")
    }

    fn wanted(countries: &[&str]) -> impl Fn(&[u8]) -> bool {
        let countries = countries
            .iter()
            .map(std::string::ToString::to_string)
            .collect::<Vec<_>>();
        move |country| super::super::country_wanted(&countries, country)
    }

    #[test]
    fn streets_in_cells_filter_by_country() {
        let entries = [
            (5, "main st", "us"),
            (5, "main st", "ca"),
            (5, "oak ave", "us"),
            (6, "elm st", "ca"),
            (u32::MAX, "far rd", "dk"),
            (0, "zero vej", "dk"),
        ];
        let index = build(&entries);
        assert_eq!(index.len(), 4);
        assert_eq!(index.streets_in(&[5], wanted(&[])), ["main st", "oak ave"]);
        assert_eq!(
            index.streets_in(&[5, 6], wanted(&["CA"])),
            ["elm st", "main st"]
        );
        assert_eq!(
            index.streets_in(&[5, 6], wanted(&["us"])),
            ["main st", "oak ave"]
        );
        assert_eq!(
            index.streets_in(&[u32::MAX, 0], wanted(&["dk"])),
            ["far rd", "zero vej"]
        );
        assert!(index.streets_in(&[7, 4, 1], wanted(&[])).is_empty());
        assert!(index.streets_in(&[], wanted(&[])).is_empty());
    }

    #[test]
    fn streets_in_many_cells_and_names_read_back() {
        let streets = (0..700)
            .map(|at| format!("street {:04} {}", at, "x".repeat(at % 40)))
            .collect::<Vec<_>>();
        let countries = ["de", "dk", "fr"];
        let mut entries = Vec::new();
        for (at, street) in streets.iter().enumerate() {
            for cell in [at as u32 * 3, at as u32 * 3 + 70_000, 1 << 20] {
                entries.push((cell, street.as_str(), countries[at % 3]));
            }
        }
        let index = build(&entries);
        for (at, street) in streets.iter().enumerate() {
            assert_eq!(
                index.streets_in(&[at as u32 * 3], wanted(&[])),
                std::slice::from_ref(street)
            );
            assert_eq!(
                index.streets_in(&[at as u32 * 3 + 70_000], wanted(&[countries[at % 3]])),
                std::slice::from_ref(street)
            );
            assert!(
                index
                    .streets_in(&[at as u32 * 3], wanted(&[countries[(at + 1) % 3]]))
                    .is_empty()
            );
        }
        let mut all = streets.clone();
        all.sort_unstable();
        assert_eq!(index.streets_in(&[1 << 20], wanted(&[])), all);
        let danish = streets
            .iter()
            .enumerate()
            .filter(|(at, _)| at % 3 == 1)
            .map(|(_, street)| street.clone())
            .collect::<Vec<_>>();
        assert_eq!(index.streets_in(&[1 << 20, 3], wanted(&["DK"])), danish);
    }

    #[test]
    fn an_empty_street_cells_section_opens() {
        let index = build(&[]);
        assert!(index.streets_in(&[0, 1], wanted(&[])).is_empty());
    }
}
