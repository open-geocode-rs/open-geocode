use std::{
    collections::BTreeMap,
    fmt,
    fs::{File, OpenOptions},
    io::{self, BufWriter, Seek, SeekFrom, Write},
    ops::Deref,
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::error::{Error, Result};
use memmap2::{Mmap, MmapOptions};
use serde::{Deserialize, Serialize};
pub use tantivy::directory::OwnedBytes as Bytes;

use rayon::prelude::*;
use xxhash_rust::xxh3::{Xxh3, xxh3_64};

use crate::util::codec::{get_string, get_u32, get_u64, put_str, put_u64, read_u64_le};

const MAGIC: &[u8; 8] = b"OGPACK01";
const TRAILER_MAGIC: &[u8; 8] = b"OGPACKTC";
pub(crate) const CONTAINER_VERSION: u32 = 2;
const HEADER_BYTES: u64 = 16;
const TRAILER_BYTES: usize = 24;
const SECTION_ALIGN: u64 = 64;
const WRITE_BUFFER_BYTES: usize = 4 << 20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SectionInfo {
    pub version: u32,
    pub offset: u64,
    pub len: u64,
    pub checksum: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    pub offset: u64,
    pub sections: BTreeMap<String, SectionInfo>,
}

#[derive(Debug)]
pub struct Writer {
    path: PathBuf,
    file: BufWriter<File>,
    offset: u64,
    sections: BTreeMap<String, SectionInfo>,
    open: Option<OpenSection>,
}

struct OpenSection {
    name: String,
    version: u32,
    start: u64,
    hasher: Xxh3,
}

impl fmt::Debug for OpenSection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenSection")
            .field("name", &self.name)
            .field("version", &self.version)
            .field("start", &self.start)
            .finish_non_exhaustive()
    }
}

impl Writer {
    pub fn create(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file = File::create(&path).map_err(|source| Error::IoPath {
            action: "failed to create",
            path: path.clone(),
            source,
        })?;
        let mut file = BufWriter::with_capacity(WRITE_BUFFER_BYTES, file);
        file.write_all(MAGIC)?;
        file.write_all(&CONTAINER_VERSION.to_le_bytes())?;
        file.write_all(&0u32.to_le_bytes())?;
        Ok(Self {
            path,
            file,
            offset: HEADER_BYTES,
            sections: BTreeMap::new(),
            open: None,
        })
    }

    pub fn append(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let sections = Container::open(&path)?.sections().clone();
        let end = sections
            .values()
            .map(|info| info.offset + info.len)
            .max()
            .unwrap_or(HEADER_BYTES);
        let mut file = OpenOptions::new()
            .write(true)
            .open(&path)
            .map_err(|source| Error::IoPath {
                action: "failed to open",
                path: path.clone(),
                source,
            })?;
        file.set_len(end).map_err(|source| Error::IoPath {
            action: "failed to cut the table of contents of",
            path: path.clone(),
            source,
        })?;
        file.seek(SeekFrom::Start(end))?;
        Ok(Self {
            path,
            file: BufWriter::with_capacity(WRITE_BUFFER_BYTES, file),
            offset: end,
            sections,
            open: None,
        })
    }

    pub fn state(&mut self) -> Result<State> {
        if self.open.is_some() {
            return Err(Error::Inconsistent(
                "Pack checkpoint taken with an open section".into(),
            ));
        }
        self.file.flush()?;
        self.file
            .get_mut()
            .sync_all()
            .map_err(|source| Error::IoPath {
                action: "failed to sync",
                path: self.path.clone(),
                source,
            })?;
        Ok(State {
            offset: self.offset,
            sections: self.sections.clone(),
        })
    }

    pub fn resume(path: impl AsRef<Path>, state: &State) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let failed = |source| Error::IoPath {
            action: "failed to reopen",
            path: path.clone(),
            source,
        };
        let mut file = OpenOptions::new().write(true).open(&path).map_err(failed)?;
        if file.metadata().map_err(failed)?.len() < state.offset {
            return Err(Error::Truncated);
        }
        file.set_len(state.offset).map_err(failed)?;
        file.seek(SeekFrom::Start(state.offset))?;
        Ok(Self {
            path,
            file: BufWriter::with_capacity(WRITE_BUFFER_BYTES, file),
            offset: state.offset,
            sections: state.sections.clone(),
            open: None,
        })
    }

    pub fn begin(&mut self, name: &str, version: u32) -> Result<()> {
        if self.open.is_some() {
            return Err(Error::Inconsistent(format!(
                "section {name} started while another section is open"
            )));
        }
        if self.sections.contains_key(name) {
            return Err(Error::DuplicateSection {
                section: name.into(),
            });
        }
        let padding = (SECTION_ALIGN - self.offset % SECTION_ALIGN) % SECTION_ALIGN;
        self.file.write_all(&vec![0u8; padding as usize])?;
        self.offset += padding;
        self.open = Some(OpenSection {
            name: name.to_string(),
            version,
            start: self.offset,
            hasher: Xxh3::new(),
        });
        Ok(())
    }

    pub fn end(&mut self) -> Result<()> {
        let section = self
            .open
            .take()
            .ok_or_else(|| Error::Inconsistent("no open Pack section".into()))?;
        self.sections.insert(
            section.name,
            SectionInfo {
                version: section.version,
                offset: section.start,
                len: self.offset - section.start,
                checksum: section.hasher.digest(),
            },
        );
        Ok(())
    }

    pub fn add(&mut self, name: &str, version: u32, bytes: &[u8]) -> Result<()> {
        self.begin(name, version)?;
        self.write_all(bytes)?;
        self.end()
    }

    pub fn add_file(&mut self, name: &str, version: u32, path: &Path) -> Result<()> {
        self.begin(name, version)?;
        let mut source = File::open(path).map_err(|source| Error::IoPath {
            action: "failed to open",
            path: path.to_path_buf(),
            source,
        })?;
        io::copy(&mut source, self).map_err(|source| Error::IoPath {
            action: "failed to copy into the Pack",
            path: path.to_path_buf(),
            source,
        })?;
        self.end()
    }

    pub fn finish(mut self) -> Result<u64> {
        if self.open.is_some() {
            return Err(Error::Inconsistent(
                "Pack finished with an open section".into(),
            ));
        }
        let mut toc = Vec::new();
        put_u64(&mut toc, self.sections.len() as u64);
        for (name, info) in &self.sections {
            put_str(&mut toc, name);
            put_u64(&mut toc, u64::from(info.version));
            put_u64(&mut toc, info.offset);
            put_u64(&mut toc, info.len);
            put_u64(&mut toc, info.checksum);
        }
        let toc_offset = self.offset;
        self.file.write_all(&toc)?;
        self.file.write_all(&toc_offset.to_le_bytes())?;
        self.file.write_all(&(toc.len() as u64).to_le_bytes())?;
        self.file.write_all(TRAILER_MAGIC)?;
        self.file.flush()?;
        let file = self.file.get_mut();
        file.sync_all().map_err(|source| Error::IoPath {
            action: "failed to sync",
            path: self.path.clone(),
            source,
        })?;
        Ok(file.stream_position()?)
    }
}

impl Write for Writer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let Some(section) = &mut self.open else {
            return Err(io::Error::other("Pack bytes written outside a section"));
        };
        let written = self.file.write(bytes)?;
        section.hasher.update(&bytes[..written]);
        self.offset += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

#[derive(Clone)]
pub struct Container {
    bytes: SharedMmap,
    sections: Arc<BTreeMap<String, SectionInfo>>,
}

impl std::fmt::Debug for Container {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Container")
            .field("bytes", &self.bytes.len())
            .field("sections", &self.sections.len())
            .finish()
    }
}

impl Container {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let file = File::open(path).map_err(|source| Error::IoPath {
            action: "failed to open",
            path: path.to_path_buf(),
            source,
        })?;
        // SAFETY: Pack files are immutable once published and mapped read-only.
        let mmap = unsafe { MmapOptions::new().map(&file) }.map_err(|source| Error::IoPath {
            action: "failed to mmap",
            path: path.to_path_buf(),
            source,
        })?;
        let sections = parse_toc(&mmap)?;
        Ok(Self {
            bytes: SharedMmap(Arc::new(mmap)),
            sections: Arc::new(sections),
        })
    }

    pub fn file_size(&self) -> u64 {
        self.bytes.len() as u64
    }

    pub fn advise_random_reads(&self, available_memory_bytes: u64) -> bool {
        let fits = self.file_size() <= available_memory_bytes / 2;
        advise(&self.bytes.0, fits);
        fits
    }

    pub fn prefault_sections(&self, prefix: &str, available_memory_bytes: u64) -> u64 {
        let ranges = self
            .sections
            .iter()
            .filter(|(name, _)| name.starts_with(prefix))
            .map(|(_, info)| (info.offset as usize, info.len as usize))
            .collect::<Vec<_>>();
        let bytes = ranges.iter().map(|(_, len)| *len as u64).sum::<u64>();
        if bytes == 0 || bytes > available_memory_bytes / 2 {
            return 0;
        }
        prefault_ranges(&self.bytes.0, &ranges);
        bytes
    }

    pub fn sections(&self) -> &BTreeMap<String, SectionInfo> {
        &self.sections
    }

    pub fn fingerprint(&self) -> u64 {
        let mut hasher = Xxh3::new();
        for (name, info) in self.sections.iter() {
            hasher.update(name.as_bytes());
            hasher.update(&[0]);
            hasher.update(&info.version.to_le_bytes());
            hasher.update(&info.checksum.to_le_bytes());
        }
        hasher.digest()
    }

    pub fn verify(&self) -> Result<()> {
        self.sections.par_iter().try_for_each(|(name, info)| {
            let bytes = self.bytes_of(info);
            if xxh3_64(&bytes) != info.checksum {
                return Err(Error::ChecksumMismatch {
                    section: name.clone(),
                });
            }
            Ok(())
        })
    }

    pub fn section(&self, name: &str, version: u32) -> Result<Bytes> {
        let info = self.info(name)?;
        if info.version != version {
            return Err(Error::UnsupportedFormat {
                part: format!("section {name}"),
                found: info.version,
                expected: version,
            });
        }
        Ok(self.bytes_of(info))
    }

    pub fn raw_section(&self, name: &str) -> Result<Bytes> {
        Ok(self.bytes_of(self.info(name)?))
    }

    fn info(&self, name: &str) -> Result<&SectionInfo> {
        self.sections
            .get(name)
            .ok_or_else(|| Error::Inconsistent(format!("Pack is missing section {name}")))
    }

    fn bytes_of(&self, info: &SectionInfo) -> Bytes {
        Bytes::new(self.bytes.clone())
            .slice(info.offset as usize..(info.offset + info.len) as usize)
    }
}

fn parse_toc(bytes: &[u8]) -> Result<BTreeMap<String, SectionInfo>> {
    if bytes.len() < HEADER_BYTES as usize + TRAILER_BYTES || &bytes[0..8] != MAGIC {
        return Err(Error::NotAPack);
    }
    let version = u32::from_le_bytes(bytes[8..12].try_into().expect("header slice"));
    if version != CONTAINER_VERSION {
        return Err(Error::UnsupportedVersion { found: version });
    }
    let trailer = bytes.len() - TRAILER_BYTES;
    if &bytes[trailer + 16..] != TRAILER_MAGIC {
        return Err(Error::Truncated);
    }
    let toc_offset = read_u64_le(bytes, trailer).expect("trailer slice") as usize;
    let toc_len = read_u64_le(bytes, trailer + 8).expect("trailer slice") as usize;
    let toc_end = toc_offset
        .checked_add(toc_len)
        .filter(|end| *end == trailer)
        .ok_or_else(|| Error::Inconsistent("Pack table of contents is out of bounds".into()))?;
    let mut input = &bytes[toc_offset..toc_end];
    let count = get_u64(&mut input)?;
    let mut sections = BTreeMap::new();
    for _ in 0..count {
        let name = get_string(&mut input)?;
        let info = SectionInfo {
            version: get_u32(&mut input)?,
            offset: get_u64(&mut input)?,
            len: get_u64(&mut input)?,
            checksum: get_u64(&mut input)?,
        };
        let end = info
            .offset
            .checked_add(info.len)
            .ok_or_else(|| Error::Inconsistent("Pack section bounds overflow".into()))?;
        if info.offset < HEADER_BYTES || end > toc_offset as u64 {
            return Err(Error::SectionOutOfBounds { section: name });
        }
        sections.insert(name, info);
    }
    if !input.is_empty() {
        return Err(Error::TrailingBytes);
    }
    Ok(sections)
}

#[cfg(unix)]
fn advise(mmap: &Mmap, prefault: bool) {
    use memmap2::Advice;
    if !prefault {
        let _ = mmap.advise(Advice::Random);
        return;
    }
    #[cfg(target_os = "linux")]
    if mmap.advise(Advice::PopulateRead).is_ok() {
        return;
    }
    let _ = mmap.advise(Advice::WillNeed);
}

#[cfg(windows)]
fn advise(mmap: &Mmap, prefault: bool) {
    use windows_sys::Win32::System::{
        Memory::{PrefetchVirtualMemory, WIN32_MEMORY_RANGE_ENTRY},
        Threading::GetCurrentProcess,
    };
    if !prefault || mmap.is_empty() {
        return;
    }
    let range = WIN32_MEMORY_RANGE_ENTRY {
        VirtualAddress: mmap.as_ptr().cast_mut().cast(),
        NumberOfBytes: mmap.len(),
    };
    // SAFETY: the range is the live mapping, which the call only reads in.
    unsafe {
        PrefetchVirtualMemory(GetCurrentProcess(), 1, &raw const range, 0);
    }
}

#[cfg(unix)]
fn prefault_ranges(mmap: &Mmap, ranges: &[(usize, usize)]) {
    use memmap2::Advice;
    for &(offset, len) in ranges {
        #[cfg(target_os = "linux")]
        if mmap.advise_range(Advice::PopulateRead, offset, len).is_ok() {
            continue;
        }
        let _ = mmap.advise_range(Advice::WillNeed, offset, len);
    }
}

#[cfg(windows)]
fn prefault_ranges(mmap: &Mmap, ranges: &[(usize, usize)]) {
    use windows_sys::Win32::System::{
        Memory::{PrefetchVirtualMemory, WIN32_MEMORY_RANGE_ENTRY},
        Threading::GetCurrentProcess,
    };
    let entries = ranges
        .iter()
        .filter(|(offset, len)| *len > 0 && offset + len <= mmap.len())
        .map(|&(offset, len)| WIN32_MEMORY_RANGE_ENTRY {
            VirtualAddress: mmap[offset..].as_ptr().cast_mut().cast(),
            NumberOfBytes: len,
        })
        .collect::<Vec<_>>();
    if entries.is_empty() {
        return;
    }
    // SAFETY: every entry lies inside the live mapping, which the call only
    // reads in.
    unsafe {
        PrefetchVirtualMemory(GetCurrentProcess(), entries.len(), entries.as_ptr(), 0);
    }
}

#[derive(Clone)]
struct SharedMmap(Arc<Mmap>);

impl Deref for SharedMmap {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.0
    }
}

// SAFETY: the bytes live in the mapping owned by the `Arc`, so their address
// does not change when the handle moves or is cloned.
unsafe impl stable_deref_trait::StableDeref for SharedMmap {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    #[test]
    fn round_trips_aligned_sections() {
        let dir = TempDir::new("container-round-trip");
        let path = dir.join("pack");
        let source = dir.join("source");
        std::fs::write(&source, b"from a file").expect("source");
        let mut writer = Writer::create(&path).expect("writer");
        writer.add("alpha", 3, b"abc").expect("alpha");
        writer.begin("beta", 1).expect("begin");
        writer.write_all(b"streamed ").expect("write");
        writer.write_all(b"bytes").expect("write");
        writer.end().expect("end");
        writer.add_file("gamma", 1, &source).expect("gamma");
        writer.add("empty", 1, b"").expect("empty");
        let size = writer.finish().expect("finish");

        let container = Container::open(&path).expect("open");
        assert_eq!(container.file_size(), size);
        assert_eq!(
            container.section("alpha", 3).expect("alpha").as_slice(),
            b"abc"
        );
        assert_eq!(
            container.section("beta", 1).expect("beta").as_slice(),
            b"streamed bytes"
        );
        assert_eq!(
            container.section("gamma", 1).expect("gamma").as_slice(),
            b"from a file"
        );
        assert_eq!(
            container.section("empty", 1).expect("empty").as_slice(),
            b""
        );
        assert_eq!(container.sections()["beta"].offset % SECTION_ALIGN, 0);
        assert_eq!(
            container.raw_section("gamma").expect("raw").as_slice(),
            b"from a file"
        );
        let older = container.section("alpha", 4).unwrap_err().to_string();
        assert!(older.contains("older than this og reads (4)"), "{older}");
        assert!(older.contains("rebuild the Pack"), "{older}");
        let newer = container.section("alpha", 2).unwrap_err().to_string();
        assert!(newer.contains("newer than this og reads (2)"), "{newer}");
        assert!(
            newer.contains("update og from https://opengeocode.com/docs/installation/"),
            "{newer}"
        );
        let container_newer = Error::UnsupportedVersion {
            found: CONTAINER_VERSION + 1,
        }
        .to_string();
        assert!(
            container_newer.contains("update og from"),
            "{container_newer}"
        );
        let container_older = Error::UnsupportedVersion {
            found: CONTAINER_VERSION - 1,
        }
        .to_string();
        assert!(
            container_older.contains("rebuild the Pack"),
            "{container_older}"
        );
        assert!(container.section("missing", 1).is_err());
    }

    #[test]
    fn verify_catches_a_flipped_byte_inside_a_section() {
        let dir = TempDir::new("container-checksum");
        let path = dir.join("pack");
        let mut writer = Writer::create(&path).expect("writer");
        writer.add("alpha", 1, &[7u8; 4096]).expect("alpha");
        writer.add("beta", 1, b"untouched").expect("beta");
        writer.finish().expect("finish");
        Container::open(&path)
            .expect("open")
            .verify()
            .expect("intact");

        let offset = Container::open(&path).expect("open").sections()["alpha"].offset as usize;
        let mut bytes = std::fs::read(&path).expect("read");
        bytes[offset + 2000] ^= 1;
        std::fs::write(&path, &bytes).expect("corrupt");
        let container = Container::open(&path).expect("open");
        let error = container.verify().unwrap_err().to_string();
        assert!(error.contains("alpha"), "{error}");
    }

    #[test]
    fn appends_sections_to_a_finished_file() {
        let dir = TempDir::new("container-append");
        let path = dir.join("pack");
        let mut writer = Writer::create(&path).expect("writer");
        writer.add("alpha", 1, b"first").expect("alpha");
        writer.finish().expect("finish");

        let mut writer = Writer::append(&path).expect("append");
        writer.add("beta", 2, b"added later").expect("beta");
        assert!(writer.add("alpha", 1, b"again").is_err());
        let size = writer.finish().expect("finish");

        let container = Container::open(&path).expect("open");
        assert_eq!(container.file_size(), size);
        container.verify().expect("intact");
        assert_eq!(
            container.section("alpha", 1).expect("alpha").as_slice(),
            b"first"
        );
        assert_eq!(
            container.section("beta", 2).expect("beta").as_slice(),
            b"added later"
        );
        assert_eq!(container.sections()["beta"].offset % SECTION_ALIGN, 0);
    }

    #[test]
    fn reads_in_the_sections_of_a_prefix_only_when_they_fit() {
        let dir = TempDir::new("container-prefault");
        let path = dir.join("pack");
        let mut writer = Writer::create(&path).expect("writer");
        writer.add("parse/street", 1, &[1; 300]).expect("street");
        writer
            .add("parse/locality", 1, &[2; 200])
            .expect("locality");
        writer.add("text/postings", 1, &[3; 5000]).expect("text");
        writer.finish().expect("finish");
        let container = Container::open(&path).expect("open");
        assert_eq!(container.prefault_sections("parse/", 1 << 20), 500);
        assert_eq!(
            container.prefault_sections("parse/", 999),
            0,
            "over half the memory"
        );
        assert_eq!(container.prefault_sections("spatial/", 1 << 20), 0);
    }

    #[test]
    fn rejects_truncated_files() {
        let dir = TempDir::new("container-truncated");
        let path = dir.join("pack");
        let mut writer = Writer::create(&path).expect("writer");
        writer.add("alpha", 1, b"abcdef").expect("alpha");
        writer.finish().expect("finish");
        let bytes = std::fs::read(&path).expect("read");
        std::fs::write(&path, &bytes[..bytes.len() - 3]).expect("truncate");
        assert!(Container::open(&path).is_err());
    }
}
