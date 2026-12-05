use std::path::Path;

use crate::{
    error::{Error, Result},
    pack,
};

pub(super) fn read(path: &Path) -> Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(Error::io_path("failed to read", path, source)),
    }
}

pub(super) fn refit(path: &Path, why: &str) -> Error {
    Error::Inconsistent(format!(
        "{} {why}; run `geocode calibrate` on the Pack again",
        path.display()
    ))
}

pub(super) fn fingerprint(pack: &pack::Reader) -> String {
    format!("{:016x}", pack.container().fingerprint())
}

pub(super) fn write(path: &Path, extension: &str, mut text: Vec<u8>) -> Result<()> {
    text.push(b'\n');
    let pending = path.with_extension(format!("{extension}.{}", uuid::Uuid::new_v4()));
    let failed = |action, source| Error::io_path(action, path, source);
    std::fs::write(&pending, &text).map_err(|source| failed("failed to write", source))?;
    std::fs::rename(&pending, path).map_err(|source| {
        let _ = std::fs::remove_file(&pending);
        failed("failed to replace", source)
    })
}
