use std::{
    fmt,
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use serde::{Deserialize, Serialize};
use xxhash_rust::xxh3::xxh3_64;

use crate::{
    error::{Error, Result},
    extsort::MANIFEST_FILE,
    pack::{self, SCRATCH_POINTER_FILE},
};

pub const FORMAT_VERSION: u32 = 13;
const STAMP_BYTES: u64 = 1 << 20;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Leftover {
    #[default]
    Refuse,
    Resume,
    Clear,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileStamp {
    pub path: PathBuf,
    pub bytes: u64,
    pub modified_ns: Option<u128>,
    pub head: u64,
    pub tail: u64,
}

impl FileStamp {
    pub fn of(path: &Path) -> Result<Self> {
        let failed = |source| Error::io_path("failed to read", path, source);
        let mut file = File::open(path).map_err(failed)?;
        let metadata = file.metadata().map_err(failed)?;
        let bytes = metadata.len();
        let mut read = |from: u64| -> Result<u64> {
            let mut buffer = Vec::new();
            file.seek(SeekFrom::Start(from)).map_err(failed)?;
            (&mut file)
                .take(STAMP_BYTES)
                .read_to_end(&mut buffer)
                .map_err(failed)?;
            Ok(xxh3_64(&buffer))
        };
        let head = read(0)?;
        let tail = read(bytes.saturating_sub(STAMP_BYTES))?;
        Ok(Self {
            path: path.to_path_buf(),
            bytes,
            modified_ns: metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|since| since.as_nanos()),
            head,
            tail,
        })
    }

    fn differences(&self, now: &Self, what: &str, out: &mut Vec<String>) {
        let name = self.path.display();
        if self.path != now.path {
            out.push(format!("{what} was {name}, is {}", now.path.display()));
        } else if self.bytes != now.bytes {
            out.push(format!(
                "{what} {name} was {} bytes, is {}",
                self.bytes, now.bytes
            ));
        } else if self.modified_ns != now.modified_ns {
            out.push(format!("{what} {name} was modified since"));
        } else if (self.head, self.tail) != (now.head, now.tail) {
            out.push(format!("{what} {name} holds other bytes"));
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fingerprint {
    pub og_version: String,
    pub formats: Vec<(String, u32)>,
    pub inputs: Vec<FileStamp>,
    pub input_sources: Vec<String>,
    pub addresses: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boundary_overpass: Option<String>,
    #[serde(default)]
    pub tiger: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overture: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overture_policy: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overture_verified: Option<FileStamp>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overture_boundaries: Vec<Option<FileStamp>>,
    #[serde(default)]
    pub timezones: Option<FileStamp>,
    pub imported: Vec<FileStamp>,
}

impl Fingerprint {
    pub fn of(
        inputs: &[PathBuf],
        input_sources: &[String],
        addresses: Option<String>,
    ) -> Result<Self> {
        Ok(Self {
            og_version: env!("CARGO_PKG_VERSION").to_string(),
            formats: formats(),
            inputs: inputs
                .iter()
                .map(|input| FileStamp::of(input))
                .collect::<Result<_>>()?,
            input_sources: input_sources.to_vec(),
            addresses,
            boundary_overpass: None,
            tiger: false,
            overture: None,
            overture_policy: None,
            overture_verified: None,
            overture_boundaries: Vec::new(),
            timezones: None,
            imported: Vec::new(),
        })
    }

    pub fn differences(&self, now: &Self) -> Vec<String> {
        let mut out = Vec::new();
        if self.og_version != now.og_version {
            out.push(format!(
                "og was version {}, is {}",
                self.og_version, now.og_version
            ));
        }
        if self.formats != now.formats {
            out.push(format!(
                "the formats written were {:?}, are {:?}",
                self.formats, now.formats
            ));
        }
        if self.inputs.len() != now.inputs.len() {
            out.push(format!(
                "the build read {} inputs, is given {}",
                self.inputs.len(),
                now.inputs.len()
            ));
        }
        for (index, (was, is)) in self.inputs.iter().zip(&now.inputs).enumerate() {
            was.differences(is, &format!("input {}", index + 1), &mut out);
        }
        if self.input_sources != now.input_sources {
            out.push(format!(
                "the inputs were named {:?}, are {:?}",
                self.input_sources, now.input_sources
            ));
        }
        if self.addresses != now.addresses {
            out.push(format!(
                "addresses were added from {}, are from {}",
                self.addresses.as_deref().unwrap_or("nothing"),
                now.addresses.as_deref().unwrap_or("nothing")
            ));
        }
        if self.overture != now.overture {
            out.push(format!(
                "Overture release changed from {:?} to {:?}",
                self.overture, now.overture
            ));
        }
        if self.overture_policy != now.overture_policy {
            out.push("the Overture publication policy changed".into());
        }
        if self.overture_boundaries != now.overture_boundaries {
            out.push("the Overture boundaries changed".into());
        }
        match (&self.overture_verified, &now.overture_verified) {
            (Some(was), Some(is)) => was.differences(is, "Overture verification file", &mut out),
            (None, None) => {}
            _ => out.push("the --overture-verified option changed".into()),
        }
        if self.boundary_overpass != now.boundary_overpass {
            out.push("the --boundary-overpass option changed".into());
        }
        if self.tiger != now.tiger {
            out.push("the --tiger option changed".into());
        }
        match (&self.timezones, &now.timezones) {
            (Some(was), Some(is)) => was.differences(is, "timezone boundary file", &mut out),
            (None, None) => {}
            _ => out.push("the --timezones option changed".into()),
        }
        for file in &self.imported {
            match FileStamp::of(&file.path) {
                Ok(is) => file.differences(&is, "imported address file", &mut out),
                Err(_) => out.push(format!(
                    "imported address file {} is gone",
                    file.path.display()
                )),
            }
        }
        out
    }
}

fn formats() -> Vec<(String, u32)> {
    [
        ("checkpoint", FORMAT_VERSION),
        ("pack", pack::PACK_SCHEMA_VERSION),
        ("records", crate::records::RECORDS_VERSION),
        ("text index", crate::text_index::TEXT_INDEX_SCHEMA_VERSION),
        (
            "build report",
            crate::builder::report::BUILD_REPORT_SCHEMA_VERSION,
        ),
    ]
    .into_iter()
    .map(|(name, version)| (name.to_string(), version))
    .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest<S> {
    pub format: u32,
    pub stage: String,
    pub fingerprint: Fingerprint,
    pub elapsed_ms: u64,
    pub files: Vec<String>,
    pub state: S,
}

#[derive(Debug, Deserialize)]
struct Summary {
    stage: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub generation: PathBuf,
    pub scratch: PathBuf,
    pub stage: Option<String>,
    pub bytes: u64,
}

impl Found {
    pub fn manifest(&self) -> PathBuf {
        self.scratch.join(MANIFEST_FILE)
    }

    pub fn resumable(&self) -> bool {
        self.stage.is_some()
    }
}

impl fmt::Display for Found {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let size = self.bytes as f64 / f64::from(1 << 30);
        match &self.stage {
            Some(stage) => write!(
                formatter,
                "a build that stopped after \"{stage}\", {size:.1} GiB in {}",
                self.scratch.display()
            ),
            None => write!(
                formatter,
                "a build that stopped before its first checkpoint, {size:.1} GiB in {}",
                self.scratch.display()
            ),
        }
    }
}

pub fn find(destination: &Path) -> Result<Vec<Found>> {
    let mut found = Vec::new();
    for generation in pack::unpublished_generations(destination)? {
        let Ok(pointer) = fs::read_to_string(generation.join(SCRATCH_POINTER_FILE)) else {
            continue;
        };
        let scratch = PathBuf::from(pointer.trim());
        let summary = fs::read(scratch.join(MANIFEST_FILE))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Summary>(&bytes).ok());
        let modified = fs::metadata(scratch.join(MANIFEST_FILE))
            .and_then(|metadata| metadata.modified())
            .ok();
        let bytes = if scratch.starts_with(&generation) {
            tree_bytes(&generation)
        } else {
            tree_bytes(&generation) + tree_bytes(&scratch)
        };
        found.push((
            modified,
            Found {
                generation,
                scratch,
                stage: summary.map(|summary| summary.stage),
                bytes,
            },
        ));
    }
    found.sort_by(|(left, _), (right, _)| right.cmp(left));
    Ok(found.into_iter().map(|(_, found)| found).collect())
}

pub fn clear(found: &Found) -> Result<()> {
    for path in [&found.scratch, &found.generation] {
        match fs::remove_dir_all(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(Error::io_path(
                    "failed to clear the stopped build at",
                    path,
                    source,
                ));
            }
        }
    }
    Ok(())
}

pub fn refusal(destination: &Path, found: &[Found]) -> Error {
    let listed = found
        .iter()
        .map(|found| format!("  {found}"))
        .collect::<Vec<_>>()
        .join("\n");
    let resume = if found.iter().any(Found::resumable) {
        "pass --resume to go on from its last checkpoint, or "
    } else {
        ""
    };
    Error::BadOptions(
        format!(
            "{} has {} left by a build that stopped:\n{listed}\n{resume}pass --fresh to clear it and start over",
            destination.display(),
            if found.len() == 1 { "scratch" } else { "scratch directories" },
        )
        .into(),
    )
}

fn tree_bytes(path: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| match entry.file_type() {
            Ok(kind) if kind.is_dir() => tree_bytes(&entry.path()),
            Ok(_) => entry.metadata().map_or(0, |metadata| metadata.len()),
            Err(_) => 0,
        })
        .sum()
}
