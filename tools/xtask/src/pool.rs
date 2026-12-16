use crate::redirected;
use anyhow::{Context, Result, ensure};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{self, Command};

const WRAPPING: &str = "OG_XTASK_RUSTC";

pub(super) fn compiler() -> Result<()> {
    if env::var_os(WRAPPING).is_some() {
        let mut arguments = env::args_os().skip(1);
        let rustc = arguments.next().context("missing rustc executable")?;
        let status = Command::new(rustc)
            .args(arguments)
            .env_remove(WRAPPING)
            .status()?;
        process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}

pub(super) fn directory() -> Result<PathBuf> {
    let output = Command::new("git")
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output()?;
    ensure!(
        output.status.success(),
        "cannot find shared Git directory: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let common = std::str::from_utf8(&output.stdout)?.trim_end_matches(['\r', '\n']);
    ensure!(
        Path::new(common).is_absolute(),
        "Git returned a relative common directory"
    );
    let path = Path::new(common).join("og-lib-tests");
    if path.try_exists()? {
        let metadata = path.symlink_metadata()?;
        ensure!(
            metadata.is_dir() && !redirected(&metadata),
            "invalid test directory {}",
            path.display()
        );
    }
    Ok(path)
}

fn validate_sources(lock: &str) -> Result<()> {
    let mut local = lock
        .split("[[package]]")
        .skip(1)
        .filter(|package| !package.lines().any(|line| line.starts_with("source = ")));
    ensure!(
        local.next().is_some_and(|package| package
            .lines()
            .any(|line| line == "name = \"open-geocode\""))
            && local.next().is_none(),
        "shared testing requires OG as the only local package. Use cargo test --lib for path dependencies"
    );
    Ok(())
}

pub(super) fn test(filters: &[&str]) -> Result<()> {
    for key in [
        "RUSTC_WORKSPACE_WRAPPER",
        "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
        "CARGO_BUILD_BUILD_DIR",
        "CARGO_TARGET_DIR",
        "CARGO_BUILD_TARGET_DIR",
    ] {
        ensure!(
            env::var_os(key).is_none(),
            "{key} is already configured. Use isolated cargo test --lib"
        );
    }
    validate_sources(&fs::read_to_string("Cargo.lock")?)?;
    let directory = directory()?;
    let mut cargo = Command::new("cargo");
    cargo
        .env("RUSTC_WORKSPACE_WRAPPER", env::current_exe()?)
        .env(WRAPPING, "1")
        .env("CARGO_BUILD_BUILD_DIR", &directory)
        .env("CARGO_PROFILE_TEST_DEBUG", "0")
        .env("CARGO_PROFILE_TEST_INCREMENTAL", "false");
    for (key, _) in env::vars_os() {
        if let Some(name) = key.to_str()
            && (name.starts_with("CARGO_PKG_")
                || matches!(
                    name,
                    "CARGO_MANIFEST_DIR"
                        | "CARGO_MANIFEST_PATH"
                        | "CARGO_CRATE_NAME"
                        | "CARGO_BIN_NAME"
                ))
        {
            cargo.env_remove(key);
        }
    }
    cargo
        .args(["test", "--lib", "--locked", "--target-dir"])
        .arg(&directory)
        .arg("--")
        .args(filters);
    let status = cargo.status()?;
    ensure!(status.success(), "Cargo exited with {status}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_additional_local_packages() {
        let registry = "[[package]]\nname = \"example\"\nsource = \"registry+abc\"\n";
        let og = "[[package]]\nname = \"open-geocode\"\n";
        validate_sources(&format!("{registry}{og}")).expect("registry dependencies are supported");
        assert_eq!(
            validate_sources(&format!("{og}[[package]]\nname = \"local\"\n"))
                .unwrap_err()
                .to_string(),
            "shared testing requires OG as the only local package. Use cargo test --lib for path dependencies"
        );
    }
}
