use std::path::{Path, PathBuf};

use super::{AddressFile, AddressSource, Picked, address_file_meta};
use crate::{
    error::Result,
    pinned::{self, Asset},
};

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
    fn pick(&self) -> Result<Picked> {
        let path = cached_csv(&self.cache)?;
        Ok(Picked {
            files: vec![AddressFile {
                dataset: Self::DATASET.to_string(),
                meta: address_file_meta(&path)?,
                path,
                entry: None,
                area: None,
                excluded: Vec::new(),
                outlines: Vec::new(),
            }],
            left_out: Vec::new(),
        })
    }
}

const CSV: Asset = Asset {
    release: "japan-chiban-2026-11",
    name: "japan-chiban-2026-11.csv.gz",
    bytes: 399_888_912,
    sha256: "d976928758e243052ff1ba38e0b4160a70531ba038398b40bdab144515e45d0e",
};

const META: Asset = Asset {
    release: "japan-chiban-2026-11",
    name: "japan-chiban-2026-11.csv.gz.meta.json",
    bytes: 929,
    sha256: "4b747b8dcbd6a77c0e2aa4b0720e385635f74daaaa1ae3219b7f6f602837f77d",
};

fn cached_csv(cache: &Path) -> Result<PathBuf> {
    pinned::cached(cache, &META)?;
    pinned::cached(cache, &CSV)
}
