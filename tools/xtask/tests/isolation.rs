use anyhow::{Result, ensure};
use std::fs;
use std::process::Command;

fn run(command: &mut Command) -> Result<()> {
    let output = command.output()?;
    ensure!(
        output.status.success(),
        "{command:?} failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[test]
fn older_sources_in_a_sibling_checkout_run_their_own_code() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    run(Command::new("git")
        .current_dir(root)
        .args(["init", "--quiet"]))?;
    let executable = format!("xtask{}", std::env::consts::EXE_SUFFIX);
    for name in ["first", "second"] {
        let checkout = root.join(name);
        fs::create_dir_all(checkout.join("src"))?;
        fs::create_dir_all(checkout.join("tools/xtask"))?;
        fs::write(checkout.join("tools/xtask/Cargo.toml"), "")?;
        fs::write(
            checkout.join("Cargo.toml"),
            "[package]\nname='open-geocode'\nversion='0.0.0'\nedition='2024'\n",
        )?;
        fs::write(
            checkout.join("src/lib.rs"),
            format!(
                r#"#[test] fn owner() {{ assert_eq!(std::env::current_dir().unwrap().file_name().unwrap(), "{name}"); }}"#
            ),
        )?;
        fs::copy(env!("CARGO_BIN_EXE_xtask"), checkout.join(&executable))?;
        run(Command::new("cargo")
            .current_dir(&checkout)
            .args(["generate-lockfile", "--offline"]))?;
    }
    for name in ["first", "second", "first"] {
        let checkout = root.join(name);
        run(Command::new(checkout.join(&executable))
            .current_dir(checkout)
            .arg("test")
            .env("CARGO_NET_OFFLINE", "true")
            .env_remove("CARGO_TARGET_DIR"))?;
    }
    Ok(())
}
