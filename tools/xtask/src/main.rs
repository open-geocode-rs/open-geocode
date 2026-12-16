use anyhow::{Context, Result, bail, ensure};
use std::collections::BTreeMap;
use std::env;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Command;

mod pool;

fn main() -> Result<()> {
    pool::compiler()?;
    let arguments: Vec<_> = env::args().skip(1).collect();
    let root = env::current_dir()?;
    ensure!(
        root.join("tools/xtask/Cargo.toml").is_file(),
        "run cargo xtask from the OG root"
    );
    match arguments
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["test", filters @ ..] => pool::test(filters),
        ["storage", "retire"] => preview(&pool::directory()?, Scope::Package),
        ["storage", "reset", "local"] => preview(&root.join("target"), Scope::EntireDirectory),
        ["storage", "reset", "pool"] => preview(&pool::directory()?, Scope::EntireDirectory),
        ["storage"] => report(false),
        ["storage", "audit"] => report(true),
        ["storage", "clean"] => preview(&root.join("target"), Scope::Package),
        _ => bail!(
            "usage: cargo xtask test [filter] or cargo xtask storage [audit|clean|retire|reset local|reset pool]"
        ),
    }
}

enum Scope {
    Package,
    EntireDirectory,
}

fn preview(target: &Path, scope: Scope) -> Result<()> {
    if !target.try_exists()? {
        println!("No target at {}", target.display());
        return Ok(());
    }
    let metadata = target.symlink_metadata()?;
    ensure!(
        metadata.is_dir() && !redirected(&metadata),
        "refusing linked or invalid target {}",
        target.display()
    );
    let tag = target.join("CACHEDIR.TAG");
    ensure!(
        !redirected(&tag.symlink_metadata()?)
            && fs::read_to_string(&tag)?.starts_with("Signature: 8a477f597d28d172789f06886806bc55"),
        "unrecognized Cargo target {}",
        target.display()
    );
    let path = target
        .to_str()
        .context("non UTF-8 target")?
        .replace(std::path::MAIN_SEPARATOR, "/");
    ensure!(
        path.chars()
            .all(|c| c.is_alphanumeric() || "/: ._-()".contains(c)),
        "cannot safely quote target {path}"
    );
    let config = format!("build.build-dir='{path}'");
    let mut args = vec!["clean", "--locked", "--offline"];
    match scope {
        Scope::Package => args.extend(["--package", "open-geocode"]),
        Scope::EntireDirectory => println!(
            "Entire directory including dependencies and any unrelated files. Review every listed path."
        ),
    }
    let status = Command::new("cargo")
        .args(&args)
        .args([
            "--config",
            &config,
            "--target-dir",
            &path,
            "--verbose",
            "--dry-run",
        ])
        .status()?;
    ensure!(status.success(), "Cargo preview failed with {status}");
    println!(
        "Preview only. Confirm every user of {path} is idle and get explicit approval before running from {}:",
        env::current_dir()?.display()
    );
    println!(
        r#"cargo {} --config "{config}" --target-dir "{path}""#,
        args.join(" ")
    );
    Ok(())
}

fn worktrees(data: &str) -> impl Iterator<Item = &Path> {
    data.split("\0\0").filter_map(|record| {
        let mut fields = record.split('\0');
        let path = fields.next()?.strip_prefix("worktree ")?;
        (!fields.any(|field| field == "bare")).then(|| Path::new(path))
    })
}

#[derive(Default)]
struct Audit {
    libraries: BTreeMap<(PathBuf, u64), Vec<PathBuf>>,
    duplicate_bytes: u64,
    missing_manifests: usize,
    skipped_links: usize,
}

fn redirected(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    metadata.is_symlink()
}

fn identical(left: &Path, right: &Path) -> Result<bool> {
    let mut left = BufReader::new(File::open(left)?);
    let mut right = BufReader::new(File::open(right)?);
    loop {
        let a = left.fill_buf()?;
        let b = right.fill_buf()?;
        if a.is_empty() || b.is_empty() {
            return Ok(a.is_empty() && b.is_empty());
        }
        let count = a.len().min(b.len());
        if a[..count] != b[..count] {
            return Ok(false);
        }
        left.consume(count);
        right.consume(count);
    }
}

impl Audit {
    fn measure(&mut self, target: &Path, audit: bool) -> Result<u64> {
        let mut bytes = 0;
        let mut pending = vec![target.to_owned()];
        while let Some(path) = pending.pop() {
            let metadata = path
                .symlink_metadata()
                .with_context(|| path.display().to_string())?;
            if redirected(&metadata) {
                self.skipped_links += 1;
            } else if metadata.is_dir() {
                for entry in fs::read_dir(&path)? {
                    pending.push(entry?.path());
                }
            } else if metadata.is_file() {
                bytes += metadata.len();
                if audit && path.extension().is_some_and(|ext| ext == "rlib") {
                    let key = (path.strip_prefix(target)?.to_owned(), metadata.len());
                    let copies = self.libraries.entry(key).or_default();
                    for prior in copies.iter() {
                        if identical(prior, &path)? {
                            self.duplicate_bytes += metadata.len();
                            break;
                        }
                    }
                    copies.push(path);
                }
            }
        }
        Ok(bytes)
    }

    fn inspect(&mut self, root: &Path, audit: bool) -> Result<u64> {
        let target = root.join("target");
        if !root.try_exists()? {
            println!("Unavailable checkout: {}", root.display());
            return Ok(0);
        }
        if !target.try_exists()? {
            return Ok(0);
        }
        let bytes = self.measure(&target, audit)?;
        println!("{bytes} bytes  {}", target.display());
        if audit && !root.join("Cargo.toml").try_exists()? {
            println!("Review target without root manifest: {}", target.display());
            self.missing_manifests += 1;
        }
        Ok(bytes)
    }
}

fn report(audit: bool) -> Result<()> {
    let output = Command::new("git")
        .args(["worktree", "list", "--porcelain", "-z"])
        .output()?;
    ensure!(
        output.status.success(),
        "git worktree list failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut state = Audit::default();
    let mut total = 0;
    for root in worktrees(std::str::from_utf8(&output.stdout)?) {
        total += state
            .inspect(root, audit)
            .with_context(|| root.display().to_string())?;
    }
    println!(
        "Registered default targets: {total} logical bytes. Skipped links: {}",
        state.skipped_links
    );
    let pool = pool::directory()?;
    if pool.try_exists()? {
        let bytes = state.measure(&pool, audit)?;
        println!(
            "Shared library test pool: {bytes} logical bytes at {}",
            pool.display()
        );
    }
    if audit {
        println!(
            "Matching .rlib copies at identical relative paths: {} logical bytes. Targets without root manifests: {}.",
            state.duplicate_bytes, state.missing_manifests
        );
        println!(
            "No deletion authorized. Git cannot establish which builds are idle. Custom targets and unregistered checkouts are outside this scan."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_paths_keep_spaces_and_newlines() {
        let data = "worktree /bare\0bare\0\0worktree /path with spaces\0HEAD abc\0\0worktree /line\nbreak\0locked\0\0";
        assert_eq!(
            worktrees(data).collect::<Vec<_>>(),
            [Path::new("/path with spaces"), Path::new("/line\nbreak")]
        );
    }

    #[test]
    fn only_identical_libraries_count_and_missing_manifests_are_flagged() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut audit = Audit::default();
        for (name, contents) in [("a", "abc"), ("b", "xyz"), ("c", "abc")] {
            let root = temp.path().join(name);
            let deps = root.join("target/debug/deps");
            fs::create_dir_all(&deps)?;
            fs::write(deps.join("libfoo.rlib"), contents)?;
            fs::write(deps.join("note.txt"), "abc")?;
            if name != "b" {
                fs::write(root.join("Cargo.toml"), "")?;
            }
            assert_eq!(audit.inspect(&root, true)?, 6);
        }
        assert_eq!(audit.duplicate_bytes, 3);
        assert_eq!(audit.missing_manifests, 1);
        assert_eq!(
            fs::read(temp.path().join("b/target/debug/deps/libfoo.rlib"))?,
            b"xyz"
        );
        Ok(())
    }

    #[test]
    fn cargo_build_output_directories_count_matching_libraries() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut audit = Audit::default();
        for name in ["first", "second"] {
            let target = temp.path().join(name);
            let out = target.join("debug/build/example/abc/out");
            fs::create_dir_all(&out)?;
            fs::write(out.join("libexample-abc.rlib"), b"example")?;
            audit.measure(&target, true)?;
        }
        assert_eq!(audit.duplicate_bytes, 7);
        Ok(())
    }
}
