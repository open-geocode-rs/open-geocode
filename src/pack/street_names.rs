use std::{
    io::{BufWriter, Write},
    sync::Arc,
};

use super::{LanguageNames, RowIndex};
use crate::{
    container::{self, Bytes, Container},
    error::{Error, Result},
    extsort::{Scratch, ScratchFile, flushed},
    record::Record,
    util::codec::{get_bytes, get_string, get_u64, put_bytes, put_str, put_u64, read_u64_le},
};

const SECTION: &str = "street_names";
const VERSION: u32 = 1;
const LABEL: &str = "pack-street-names";
const STRIDE: u64 = 64;
const INDEX_WIDTH: usize = 16;

#[derive(Debug)]
pub(super) struct Writer {
    body: BufWriter<ScratchFile>,
    body_bytes: u64,
    index: Vec<u8>,
    streets: u64,
    previous: RowIndex,
}

impl Writer {
    pub(super) fn new(scratch: &Arc<Scratch>) -> Result<Self> {
        Ok(Self {
            body: BufWriter::new(ScratchFile::create(scratch, LABEL, "street-names.bin")?),
            body_bytes: 0,
            index: Vec::new(),
            streets: 0,
            previous: 0,
        })
    }

    pub(super) fn add(&mut self, id: RowIndex, record: &Record) -> Result<()> {
        let Record::Street(street) = record else {
            return Ok(());
        };
        if street.language_names.is_empty() {
            return Ok(());
        }
        if self.streets.is_multiple_of(STRIDE) {
            self.index.extend(id.to_le_bytes());
            self.index.extend(self.body_bytes.to_le_bytes());
            self.previous = id;
        }
        let mut names = Vec::new();
        for (code, name) in &street.language_names {
            put_str(&mut names, code);
            put_str(&mut names, name);
        }
        let mut entry = Vec::with_capacity(names.len() + 4);
        put_u64(&mut entry, id - self.previous);
        put_bytes(&mut entry, &names);
        self.body.write_all(&entry)?;
        self.body_bytes += entry.len() as u64;
        self.previous = id;
        self.streets += 1;
        Ok(())
    }

    pub(super) fn finish(self, pack: &mut container::Writer) -> Result<()> {
        if self.streets == 0 {
            return Ok(());
        }
        let body = flushed(self.body)?;
        pack.begin(SECTION, VERSION)?;
        pack.write_all(&((8 + self.index.len()) as u64).to_le_bytes())?;
        pack.write_all(&self.index)?;
        pack.copy_file(body.path())?;
        pack.end()
    }
}

#[derive(Default)]
pub(super) struct Reader {
    index: Option<Bytes>,
    body: Option<Bytes>,
}

fn truncated() -> Error {
    Error::Decode("street names are truncated")
}

fn index_end(bytes: &[u8]) -> Option<usize> {
    read_u64_le(bytes, 0)
        .and_then(|end| usize::try_from(end).ok())
        .filter(|&end| end >= 8 && end <= bytes.len() && (end - 8).is_multiple_of(INDEX_WIDTH))
}

impl Reader {
    pub(super) fn open(container: &Container) -> Result<Self> {
        container
            .optional_section(SECTION, VERSION)?
            .map_or_else(|| Ok(Self::default()), |bytes| Self::from_bytes(&bytes))
    }

    fn from_bytes(bytes: &Bytes) -> Result<Self> {
        let end = index_end(bytes).ok_or_else(truncated)?;
        let index = bytes.slice(8..end);
        let rows = index.as_chunks::<INDEX_WIDTH>().0;
        if !rows.is_sorted_by(|left, right| super::leading_id(left) < super::leading_id(right)) {
            return Err(Error::Decode("street names are out of order"));
        }
        Ok(Self {
            index: Some(index),
            body: Some(bytes.slice(end..bytes.len())),
        })
    }

    pub(super) fn is_empty(&self) -> bool {
        self.index.as_deref().is_none_or(<[u8]>::is_empty)
    }

    pub(super) fn of(&self, street: RowIndex) -> Result<LanguageNames> {
        let (Some(index), Some(body)) = (self.index.as_deref(), self.body.as_deref()) else {
            return Ok(Vec::new());
        };
        let rows = index.as_chunks::<INDEX_WIDTH>().0;
        let following = rows.partition_point(|row| super::leading_id(row) <= street);
        let Some(row) = following.checked_sub(1) else {
            return Ok(Vec::new());
        };
        let offset = |row: usize| {
            rows.get(row).map_or(Some(body.len()), |row| {
                usize::try_from(read_u64_le(row, 8)?).ok()
            })
        };
        let mut entries = offset(row)
            .zip(offset(following))
            .and_then(|(start, end)| body.get(start..end))
            .ok_or_else(truncated)?;
        let mut id = super::leading_id(&rows[row]);
        while !entries.is_empty() {
            id = id
                .checked_add(get_u64(&mut entries)?)
                .ok_or_else(truncated)?;
            let mut names = get_bytes(&mut entries)?;
            if id < street {
                continue;
            }
            let mut found = Vec::new();
            while id == street && !names.is_empty() {
                found.push((get_string(&mut names)?, get_string(&mut names)?));
            }
            return Ok(found);
        }
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        pack::{Reader as Pack, fixture::PackFixture},
        search::test_corpus::street_record,
        test_support::TempDir,
    };

    #[test]
    fn each_street_reads_back_its_own_names_and_a_damaged_section_is_refused() {
        let dir = TempDir::new("street-names");
        let mut writer = PackFixture::create(&dir).expect("writer");
        let mut written = Vec::new();
        for at in 0..=(3 * STRIDE) {
            let mut street = street_record(&format!("osm:way:{}", at + 1), "Main Street");
            if at % 2 == 0 {
                street.language_names = vec![
                    ("de".to_string(), format!("Hauptstraße {at}")),
                    ("zh-Hant".to_string(), "大街".to_string()),
                ];
            }
            let names = street.language_names.clone();
            written.push((writer.add(&street.into(), None).expect("street"), names));
        }
        writer.finish().expect("finish");
        let pack = Pack::open(&dir).expect("pack");
        for (id, names) in &written {
            assert_eq!(pack.street_names(*id).expect("names"), *names, "{id}");
        }
        let past = written.len() as RowIndex;
        assert_eq!(pack.street_names(past).expect("names"), Vec::new());

        let bytes = pack.container().raw_section(SECTION).expect("section");
        let last = past - 1;
        let refused = |bytes: &[u8]| {
            Reader::from_bytes(&Bytes::new(bytes.to_vec()))
                .and_then(|names| names.of(last))
                .expect_err("refused")
                .to_string()
        };
        assert_eq!(refused(&bytes[..7]), truncated().to_string());
        assert_eq!(
            refused(&bytes[..bytes.len() - 1]),
            Error::Decode("unexpected end of encoded data").to_string()
        );
        let mut swapped = bytes.to_vec();
        swapped[8..8 + 2 * INDEX_WIDTH].rotate_left(INDEX_WIDTH);
        assert_eq!(
            refused(&swapped),
            Error::Decode("street names are out of order").to_string()
        );
        let mut beyond = bytes.to_vec();
        beyond[16..24].copy_from_slice(&u64::MAX.to_le_bytes());
        assert_eq!(
            Reader::from_bytes(&Bytes::new(beyond))
                .and_then(|names| names.of(0))
                .expect_err("refused")
                .to_string(),
            truncated().to_string()
        );
    }
}
