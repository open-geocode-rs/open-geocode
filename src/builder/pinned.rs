use std::{
    fmt::Write,
    fs::{self, File, OpenOptions},
    io::{self, Read},
    path::{Path, PathBuf},
    time::Duration,
};

use ring::digest::{Context as Sha256, SHA256};

use crate::error::{Error, Result};

const RELEASES: &str = "https://github.com/open-geocode-rs/open-geocode/releases/download";

#[derive(Debug)]
pub(crate) struct Asset {
    pub release: &'static str,
    pub name: &'static str,
    pub bytes: u64,
    pub sha256: &'static str,
}

pub(crate) fn cached(cache: &Path, asset: &Asset) -> Result<PathBuf> {
    fs::create_dir_all(cache).map_err(|error| io_error("failed to create", cache, error))?;
    let path = cache.join(asset.name);
    if matches(&path, asset)? {
        return Ok(path);
    }
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(15 * 60)))
        .build()
        .into();
    let url = format!("{RELEASES}/{}/{}", asset.release, asset.name);
    eprintln!("Downloading {} to {}", asset.name, cache.display());
    let mut response = agent
        .get(&url)
        .call()
        .map_err(|error| fetch_error(&url, error))?;
    let partial = cache.join(format!(".{}.{}.part", asset.name, uuid::Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&partial)
        .map_err(|error| io_error("failed to create", &partial, error))?;
    // Keep incomplete downloads off the shared cache path.
    let result = (|| -> Result<()> {
        let bytes = io::copy(
            &mut response.body_mut().as_reader().take(asset.bytes + 1),
            &mut file,
        )
        .map_err(|error| fetch_error(&url, error))?;
        drop(file);
        if bytes != asset.bytes || !matches(&partial, asset)? {
            return Err(fetch_error(
                &url,
                "download did not match the pinned checksum",
            ));
        }
        fs::rename(&partial, &path).map_err(|error| io_error("failed to publish", &path, error))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&partial);
    }
    result?;
    Ok(path)
}

pub(crate) fn read(cache: &Path, asset: &Asset) -> Result<Vec<u8>> {
    let path = cached(cache, asset)?;
    let bytes = fs::read(&path).map_err(|error| io_error("failed to read", &path, error))?;
    let mut sha = Sha256::new(&SHA256);
    sha.update(&bytes);
    if bytes.len() as u64 != asset.bytes || hex(sha) != asset.sha256 {
        return Err(Error::BadInput(format!(
            "{} changed after its checksum was checked; delete it to download it again",
            path.display()
        )));
    }
    Ok(bytes)
}

fn hex(sha: Sha256) -> String {
    let mut hex = String::with_capacity(64);
    for byte in sha.finish().as_ref() {
        write!(&mut hex, "{byte:02x}").expect("writing to a String succeeds");
    }
    hex
}

fn matches(path: &Path, asset: &Asset) -> Result<bool> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(io_error("failed to open", path, error));
        }
    };
    let read = |error| io_error("failed to read", path, error);
    if file.metadata().map_err(read)?.len() != asset.bytes {
        return Ok(false);
    }
    let mut sha = Sha256::new(&SHA256);
    let mut buffer = [0; 8192];
    loop {
        let n = file.read(&mut buffer).map_err(read)?;
        if n == 0 {
            break;
        }
        sha.update(&buffer[..n]);
    }
    Ok(hex(sha) == asset.sha256)
}

fn io_error(action: &'static str, path: &Path, source: io::Error) -> Error {
    Error::IoPath {
        action,
        path: path.to_path_buf(),
        source,
    }
}

fn fetch_error(url: &str, message: impl std::fmt::Display) -> Error {
    Error::Fetch {
        url: url.to_string(),
        message: message.to_string(),
    }
}

#[cfg(test)]
mod tests {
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
}
