use std::{
    cell::Cell,
    fmt,
    fs::{self, File},
    io::{BufReader, Read, Seek, SeekFrom},
    marker::PhantomData,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use serde::{
    Deserialize, Deserializer, Serialize,
    de::{self, DeserializeOwned, MapAccess, Visitor},
};
use xxhash_rust::xxh3::xxh3_64;

use crate::{
    error::{Error, IoPathExt, Result},
    extsort::MANIFEST_FILE,
    pack::{self, SCRATCH_POINTER_FILE},
};

pub const FORMAT_VERSION: u32 = 24;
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
    #[serde(default)]
    pub admin_areas: String,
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
            tiger: false,
            overture: None,
            overture_policy: None,
            overture_verified: None,
            overture_boundaries: Vec::new(),
            timezones: None,
            imported: Vec::new(),
            admin_areas: String::new(),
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
        if self.admin_areas != now.admin_areas {
            out.push("the pinned admin areas changed".into());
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
        ("records", crate::pack::records::RECORDS_VERSION),
        (
            "text index",
            crate::pack::text_index::TEXT_INDEX_SCHEMA_VERSION,
        ),
        (
            "build report",
            crate::builder::report::BUILD_REPORT_SCHEMA_VERSION,
        ),
    ]
    .into_iter()
    .map(|(name, version)| (name.to_string(), version))
    .collect()
}

#[derive(Debug, Clone, Serialize)]
pub struct ResumeManifest<S> {
    pub format: u32,
    pub stage: String,
    pub fingerprint: Fingerprint,
    pub elapsed_ms: u64,
    pub files: Vec<String>,
    pub state: S,
}

pub(super) fn read_manifest<S: DeserializeOwned>(found: &Found) -> Result<ResumeManifest<S>> {
    let path = found.manifest();
    let file = File::open(&path).at("failed to read the build checkpoint", &path)?;
    let mut input = serde_json::Deserializer::from_reader(BufReader::new(file));
    let old_format = Cell::new(None);
    let decoded = input.deserialize_map(ManifestReader {
        old_format: &old_format,
        state: PhantomData,
    });
    if let Some(old) = old_format.get() {
        return Err(Error::BadOptions(
            format!(
                "the build that stopped in {} wrote a checkpoint of format {old}, not {FORMAT_VERSION}; pass --fresh to clear it and start over",
                found.scratch.display(),
            )
            .into(),
        ));
    }
    let manifest = decoded?;
    input.end()?;
    Ok(manifest)
}

struct ManifestReader<'a, S> {
    old_format: &'a Cell<Option<u32>>,
    state: PhantomData<S>,
}

impl<'de, S: Deserialize<'de>> Visitor<'de> for ManifestReader<'_, S> {
    type Value = ResumeManifest<S>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a build checkpoint")
    }

    fn visit_map<A: MapAccess<'de>>(
        self,
        mut map: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        let (mut format, mut stage, mut fingerprint, mut elapsed_ms, mut files, mut state) =
            (None, None, None, None, None, None);
        macro_rules! field {
            ($slot:ident) => {{
                if $slot.is_some() {
                    return Err(de::Error::duplicate_field(stringify!($slot)));
                }
                $slot = Some(map.next_value()?);
            }};
        }
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "format" => {
                    field!(format);
                    if let Some(value) = format.filter(|&version| version != FORMAT_VERSION) {
                        self.old_format.set(Some(value));
                        return Err(de::Error::custom("unsupported checkpoint format"));
                    }
                }
                "stage" => field!(stage),
                "fingerprint" => field!(fingerprint),
                "elapsed_ms" => field!(elapsed_ms),
                "files" => field!(files),
                "state" => {
                    if format.is_none() {
                        return Err(de::Error::missing_field("format"));
                    }
                    field!(state);
                }
                _ => {
                    map.next_value::<de::IgnoredAny>()?;
                }
            }
        }
        Ok(ResumeManifest {
            format: format.ok_or_else(|| de::Error::missing_field("format"))?,
            stage: stage.ok_or_else(|| de::Error::missing_field("stage"))?,
            fingerprint: fingerprint.ok_or_else(|| de::Error::missing_field("fingerprint"))?,
            elapsed_ms: elapsed_ms.ok_or_else(|| de::Error::missing_field("elapsed_ms"))?,
            files: files.ok_or_else(|| de::Error::missing_field("files"))?,
            state: state.ok_or_else(|| de::Error::missing_field("state"))?,
        })
    }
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
