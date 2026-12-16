#![cfg(feature = "tui")]

use std::process::{Command, Output};

#[cfg(test)]
#[expect(dead_code, reason = "the CLI tests use only TempDir")]
#[path = "../src/test_support.rs"]
mod test_support;

use test_support::TempDir;

fn og(home: &TempDir, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_og"))
        .args(args)
        .env("OG_HOME", home.as_ref())
        .output()
        .expect("run og")
}

fn written(home: &TempDir) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(home.as_ref())
        .expect("read the og home")
        .map(|entry| entry.expect("entry").path())
        .collect()
}

#[test]
fn og_build_refuses_an_empty_region_and_builds_nothing() {
    let home = TempDir::new("og-cli-empty-region");
    let ran = og(&home, &["build", "--region", ""]);
    assert_eq!(ran.status.code(), Some(2), "{ran:?}");
    assert_eq!(
        String::from_utf8_lossy(&ran.stderr),
        "error: a value is required for '--region <REGIONS>' but none was supplied\n\n\
         For more information, try '--help'.\n"
    );
    assert_eq!(written(&home), Vec::<std::path::PathBuf>::new());
}

#[test]
fn og_serve_refuses_an_empty_pack() {
    let home = TempDir::new("og-cli-empty-pack");
    let ran = og(&home, &["serve", "", "--bind", "127.0.0.1:0"]);
    assert_eq!(ran.status.code(), Some(2), "{ran:?}");
    assert_eq!(
        String::from_utf8_lossy(&ran.stderr),
        "error: a value is required for '<PACK>' but none was supplied\n\n\
         For more information, try '--help'.\n"
    );
    assert_eq!(written(&home), Vec::<std::path::PathBuf>::new());
}
