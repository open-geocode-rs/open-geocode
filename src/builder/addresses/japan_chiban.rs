use std::{
    fmt::Write,
    fs::{self, File, OpenOptions},
    io::{self, Read},
    path::{Path, PathBuf},
    time::Duration,
};

use ring::digest::{Context as Sha256, SHA256};

use crate::error::{Error, Result};

use super::{AddressFile, AddressSource, Coverage, Picked, address_file_meta};

const BASE_URL: &str =
    "https://github.com/open-geocode-rs/open-geocode/releases/download/japan-chiban-2026-11";

#[derive(Debug)]
pub struct JapanChiban {
    cache: PathBuf,
}

impl JapanChiban {
    pub const DATASET: &str = "moj/registry-map";

    pub fn new(pack: &Path) -> Self {
        Self {
            cache: pack.join("japan-chiban"),
        }
    }
}

impl AddressSource for JapanChiban {
    fn pick(&self, _coverage: &Coverage) -> Result<Picked> {
        let path = cached_csv(&self.cache)?;
        Ok(Picked {
            files: vec![AddressFile {
                dataset: Self::DATASET.to_string(),
                meta: address_file_meta(&path)?,
                path,
                entry: None,
                area: None,
            }],
            left_out: Vec::new(),
        })
    }
}

struct Asset {
    name: &'static str,
    bytes: u64,
    sha256: &'static str,
}

const CSV: Asset = Asset {
    name: "japan-chiban-2026-11.csv.gz",
    bytes: 399_888_912,
    sha256: "d976928758e243052ff1ba38e0b4160a70531ba038398b40bdab144515e45d0e",
};

const META: Asset = Asset {
    name: "japan-chiban-2026-11.csv.gz.meta.json",
    bytes: 929,
    sha256: "4b747b8dcbd6a77c0e2aa4b0720e385635f74daaaa1ae3219b7f6f602837f77d",
};

fn cached_csv(cache: &Path) -> Result<PathBuf> {
    fs::create_dir_all(cache).map_err(|error| io_error("failed to create", cache, error))?;
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(15 * 60)))
        .build()
        .into();
    cached_asset(cache, &agent, &META)?;
    cached_asset(cache, &agent, &CSV)
}

fn cached_asset(cache: &Path, agent: &ureq::Agent, asset: &Asset) -> Result<PathBuf> {
    let path = cache.join(asset.name);
    if matches_asset(&path, asset)? {
        return Ok(path);
    }
    let url = format!("{BASE_URL}/{}", asset.name);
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
        if bytes != asset.bytes || !matches_asset(&partial, asset)? {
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

fn matches_asset(path: &Path, asset: &Asset) -> Result<bool> {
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
    let mut actual = String::with_capacity(64);
    for byte in sha.finish().as_ref() {
        write!(&mut actual, "{byte:02x}").expect("writing to a String succeeds");
    }
    Ok(actual == asset.sha256)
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
        let dir = crate::test_support::TempDir::new("japan-chiban");
        let asset = Asset {
            name: "sample",
            bytes: 3,
            sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        };
        let path = dir.join(asset.name);
        assert!(!matches_asset(&path, &asset).expect("missing"));
        fs::write(&path, b"xyz").expect("wrong content");
        assert!(!matches_asset(&path, &asset).expect("checksum mismatch"));
        fs::write(&path, b"abc").expect("correct content");
        assert!(matches_asset(&path, &asset).expect("checksum"));
    }
}
