use std::{
    fmt::Write,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write as _},
    path::{Path, PathBuf},
    time::Duration,
};

use ring::digest::{Context as Sha256, SHA256};

use crate::error::{Error, IoPathExt, Result};

const RELEASES: &str = "https://github.com/open-geocode-rs/open-geocode/releases/download";
pub(crate) const RANGE_READ_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) fn admin_areas() -> crate::builder::osm::areas::Pin {
    crate::builder::osm::areas::Pin {
        release: "admin-areas-2026-10-26-r4".into(),
        stem: "admin-areas-2026-10-26".into(),
        index_sha: "e4b7c148031907a1f04ccf01dc9f7e62d3139beccdc790bd4ecc27807838d0cc".into(),
        index_bytes: 3_704_140,
        parts: vec![1_073_513_200, 928_418_349],
        release_base: RELEASES.into(),
    }
}

#[derive(Debug)]
pub(crate) struct Asset<'a> {
    pub release: &'a str,
    pub name: &'a str,
    pub bytes: u64,
    pub sha256: &'a str,
}

pub(crate) fn release_url(base: &str, release: &str, name: &str) -> String {
    format!("{base}/{release}/{name}")
}

pub(crate) fn cached(cache: &Path, asset: &Asset<'_>) -> Result<PathBuf> {
    cached_from(
        cache,
        asset,
        &release_url(RELEASES, asset.release, asset.name),
    )
    .map(|(path, _)| path)
}

fn cached_from(cache: &Path, asset: &Asset<'_>, url: &str) -> Result<(PathBuf, u64)> {
    fs::create_dir_all(cache).at("failed to create", cache)?;
    let path = cache.join(asset.name);
    if matches(&path, asset)? {
        return Ok((path, 0));
    }
    let agent = agent(None);
    eprintln!("Downloading {} to {}", asset.name, cache.display());
    let mut response = agent
        .get(url)
        .call()
        .map_err(|error| download_error(url, asset.name, error))?;
    let partial = cache.join(format!(".{}.{}.part", asset.name, uuid::Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&partial)
        .at("failed to create", &partial)?;
    let result = (|| -> Result<()> {
        let bytes = io::copy(
            &mut response.body_mut().as_reader().take(asset.bytes + 1),
            &mut file,
        )
        .map_err(|error| download_error(url, asset.name, error))?;
        drop(file);
        if bytes != asset.bytes || !matches(&partial, asset)? {
            return Err(fetch_error(
                url,
                format!("{} did not match the pinned checksum", asset.name),
            ));
        }
        fs::rename(&partial, &path).at("failed to publish", &path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&partial);
    }
    result?;
    Ok((path, asset.bytes))
}

pub(crate) fn read(cache: &Path, asset: &Asset<'_>) -> Result<Vec<u8>> {
    read_from(
        cache,
        asset,
        &release_url(RELEASES, asset.release, asset.name),
    )
    .map(|(bytes, _)| bytes)
}

pub(crate) fn read_from(cache: &Path, asset: &Asset<'_>, url: &str) -> Result<(Vec<u8>, u64)> {
    let (path, transferred) = cached_from(cache, asset, url)?;
    let bytes = fs::read(&path).at("failed to read", &path)?;
    let mut sha = Sha256::new(&SHA256);
    sha.update(&bytes);
    if bytes.len() as u64 != asset.bytes || hex(sha) != asset.sha256 {
        return Err(Error::BadInput(format!(
            "{} changed after its checksum was checked; delete it to download it again",
            path.display()
        )));
    }
    Ok((bytes, transferred))
}

pub(crate) fn hex(sha: Sha256) -> String {
    let mut hex = String::with_capacity(64);
    for byte in sha.finish().as_ref() {
        write!(&mut hex, "{byte:02x}").expect("writing to a String succeeds");
    }
    hex
}

fn matches(path: &Path, asset: &Asset<'_>) -> Result<bool> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(Error::io_path("failed to open", path, error));
        }
    };
    let read = |error| Error::io_path("failed to read", path, error);
    if file.metadata().map_err(read)?.len() != asset.bytes {
        return Ok(false);
    }
    Ok(digest(&mut file).map_err(read)? == asset.sha256)
}

pub(crate) fn agent(read_timeout: Option<Duration>) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(15 * 60)))
        .timeout_per_read(read_timeout)
        .build()
        .into()
}

fn digest(reader: &mut impl Read) -> io::Result<String> {
    let mut sha = Sha256::new(&SHA256);
    io::copy(reader, &mut DigestWriter(&mut sha))?;
    Ok(hex(sha))
}

struct DigestWriter<'a>(&'a mut Sha256);

impl io::Write for DigestWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) struct Block<'a> {
    pub offset: u64,
    pub bytes: u64,
    pub sha256: &'a str,
}

impl Block<'_> {
    fn end(&self) -> u64 {
        self.offset + self.bytes
    }

    fn checksum_error(&self, url: &str, name: &str, path: &Path) -> Error {
        fetch_error(
            url,
            format!(
                "{name} block at byte {} did not match SHA-256 {}. Delete {} if present and retry, or replace the offline asset with the pinned release",
                self.offset,
                self.sha256,
                path.display(),
            ),
        )
    }
}

pub(crate) fn cache_blocks(
    agent: &ureq::Agent,
    local_data: &Path,
    url: &str,
    name: &str,
    total_bytes: u64,
    blocks: &[Block<'_>],
    check: impl Fn() -> Result<()>,
) -> Result<u64> {
    let cache = local_data
        .parent()
        .ok_or_else(|| fetch_error(url, format!("{name} has no cache directory")))?;
    let mut missing = Vec::new();
    for block in blocks {
        check()?;
        if block.bytes == 0
            || block
                .offset
                .checked_add(block.bytes)
                .is_none_or(|end| end > total_bytes)
            || block.sha256.len() != 64
            || !block.sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(fetch_error(url, format!("invalid {name} block descriptor")));
        }
        let path = cache.join(block.sha256);
        match File::open(&path) {
            Ok(mut file) => {
                if file.metadata().at("failed to read", &path)?.len() != block.bytes
                    || digest(&mut file).at("failed to check", &path)? != block.sha256
                {
                    return Err(block.checksum_error(url, name, &path));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => missing.push(block),
            Err(error) => return Err(Error::io_path("failed to open", &path, error)),
        }
    }
    if missing.is_empty() {
        return Ok(0);
    }
    match File::open(local_data) {
        Ok(mut file) => {
            let size = file.metadata().at("failed to read", local_data)?.len();
            if size != total_bytes {
                return Err(fetch_error(
                    url,
                    format!(
                        "{} has {size} bytes, expected {total_bytes}. Replace it with the pinned release",
                        local_data.display()
                    ),
                ));
            }
            for block in missing {
                check()?;
                file.seek(SeekFrom::Start(block.offset))
                    .at("failed to seek", local_data)?;
                cache_block(&mut file, block, cache, url, name, &check)?;
            }
            return Ok(0);
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(Error::io_path("failed to open", local_data, error)),
    }
    let mut transferred = 0;
    let mut missing = missing.as_slice();
    while let Some((first, rest)) = missing.split_first() {
        let mut count = 1;
        let mut end = first.end();
        for next in rest {
            if next.offset != end {
                break;
            }
            end = next.end();
            count += 1;
        }
        check()?;
        let last = end - 1;
        let start = first.offset;
        let response = agent
            .get(url)
            .header("Accept-Encoding", "identity")
            .header("Range", format!("bytes={start}-{last}"))
            .call();
        check()?;
        let mut response = response.map_err(|error| download_error(url, name, error))?;
        let expected = format!("bytes {start}-{last}/{total_bytes}");
        if response.status().as_u16() != 206
            || response
                .headers()
                .get("Content-Range")
                .and_then(|value| value.to_str().ok())
                != Some(expected.as_str())
        {
            return Err(fetch_error(
                url,
                format!(
                    "expected {name} range {expected}. Retry or install the pinned release in {}",
                    cache.display()
                ),
            ));
        }
        let mut reader = response.body_mut().as_reader();
        for block in &missing[..count] {
            cache_block(&mut reader, block, cache, url, name, &check)?;
        }
        transferred += end - start;
        missing = &missing[count..];
    }
    Ok(transferred)
}

fn cache_block(
    reader: &mut impl Read,
    block: &Block<'_>,
    cache: &Path,
    url: &str,
    name: &str,
    check: &impl Fn() -> Result<()>,
) -> Result<()> {
    check()?;
    let path = cache.join(block.sha256);
    let mut file = tempfile::NamedTempFile::new_in(cache).at("failed to create", cache)?;
    let mut reader = reader.take(block.bytes);
    let mut buffer = [0; 16 * 1024];
    while reader.limit() > 0 {
        check()?;
        let read = reader.read(&mut buffer);
        check()?;
        let bytes = match read {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            other => other.map_err(|error| download_error(url, name, error))?,
        };
        if bytes == 0 {
            break;
        }
        file.write_all(&buffer[..bytes])
            .map_err(|error| download_error(url, name, error))?;
    }
    if reader.limit() != 0
        || digest(&mut file.reopen().at("failed to open", file.path())?)
            .at("failed to verify", file.path())?
            != block.sha256
    {
        return Err(block.checksum_error(url, name, &path));
    }
    check()?;
    file.persist(&path)
        .map_err(|error| Error::io_path("failed to publish", &path, error.error))?;
    Ok(())
}

fn download_error(url: &str, name: &str, error: impl std::fmt::Display) -> Error {
    fetch_error(url, format!("could not download {name}. {error}"))
}

fn fetch_error(url: &str, message: impl std::fmt::Display) -> Error {
    Error::Fetch {
        url: url.to_string(),
        message: message.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::Cell,
        io::{BufRead, BufReader},
        net::TcpListener,
        thread,
        time::Instant,
    };

    use super::*;

    #[test]
    fn rejects_a_same_size_cache_file_with_different_content() {
        let dir = crate::test_support::TempDir::new("pinned");
        let asset = Asset {
            release: "sample",
            name: "sample",
            bytes: 3,
            sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        };
        let path = dir.join(asset.name);
        assert!(!matches(&path, &asset).expect("missing"));
        fs::write(&path, b"xyz").expect("wrong content");
        assert!(!matches(&path, &asset).expect("checksum mismatch"));
        fs::write(&path, b"abc").expect("correct content");
        assert!(matches(&path, &asset).expect("checksum"));
        assert_eq!(read(&dir, &asset).expect("cached"), b"abc");
    }

    #[test]
    fn a_stalled_range_returns_cancellation_and_keeps_complete_blocks() {
        let cache = crate::test_support::TempDir::new("pinned-range");
        let first = Block {
            offset: 0,
            bytes: 3,
            sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        };
        let second_digest = digest(&mut &b"def"[..]).expect("second digest");
        let second = Block {
            offset: 3,
            bytes: 3,
            sha256: &second_digest,
        };
        let complete = cache.join(first.sha256);
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind range server");
        let url = format!(
            "http://{}/part",
            listener.local_addr().expect("listen address")
        );
        let read_timeout = Duration::from_millis(40);
        let agent = agent(Some(read_timeout));
        let range_started = Cell::new(None);
        let check = || {
            if complete.exists() {
                let started = range_started.get().unwrap_or_else(|| {
                    let now = Instant::now();
                    range_started.set(Some(now));
                    now
                });
                if started.elapsed() >= read_timeout / 2 {
                    return Err(Error::Cancelled);
                }
            }
            Ok(())
        };
        thread::scope(|threads| {
            let server = threads.spawn(move || {
                let (mut stream, _) = listener.accept().expect("receive range request");
                stream
                    .set_read_timeout(Some(Duration::from_secs(1)))
                    .expect("bound mock request");
                for line in BufReader::new(&stream).lines() {
                    if line.expect("request header").is_empty() {
                        break;
                    }
                }
                stream
                    .write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Length: 6\r\nContent-Range: bytes 0-5/6\r\n\r\nabcd")
                    .expect("send only part of range");
                let _ = stream.read(&mut [0]);
            });
            let result = cache_blocks(
                &agent,
                &cache.join("part"),
                &url,
                "part",
                6,
                &[first, second],
                check,
            );
            assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
            assert!(
                range_started.get().expect("started second block").elapsed()
                    < Duration::from_secs(1),
                "stalled response body exceeded its read deadline"
            );
            server.join().expect("range server");
        });
        assert_eq!(fs::read(complete).expect("cached first block"), b"abc");
        assert_eq!(fs::read_dir(&*cache).expect("list cache").count(), 1);
    }
}
