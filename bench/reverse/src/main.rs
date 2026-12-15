mod answer;
mod calibrate;
mod engine;
mod levels;
mod report;
#[cfg(test)]
mod test_support;
mod truth;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use clap::Parser;

use answer::Format;
use engine::Engine;

#[derive(Parser)]
#[command(about = "Grade a running geocoder against reverse truth fixtures")]
struct Args {
    #[arg(long, value_enum, default_value = "og")]
    engine: Format,
    #[arg(long)]
    port: Option<u16>,
    #[arg(
        long,
        help = "Repeat for multiple fixtures. Defaults to reverse/fixtures."
    )]
    truth: Vec<PathBuf>,
    #[arg(long)]
    out: Option<PathBuf>,
}

fn main() -> Result<()> {
    let args = Args::parse();
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut engine = Engine::load(args.engine)?;
    if let Some(port) = args.port {
        engine.port = port;
    }
    let paths = if args.truth.is_empty() {
        truth::fixture_paths(&dir.join("fixtures"))?
    } else {
        args.truth
    };
    if paths.is_empty() {
        bail!(
            "no truth fixtures in {}: pass --truth <fixture.json>",
            dir.join("fixtures").display()
        );
    }
    let fixtures = truth::load_all(&paths)?;
    let out = args
        .out
        .unwrap_or_else(|| dir.join("results").join(format!("levels-{}", utc_stamp())));
    std::fs::create_dir_all(&out).with_context(|| format!("creating {}", out.display()))?;
    let http: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(std::time::Duration::from_secs(10)))
        .proxy(None)
        .build()
        .into();
    let mut scores = Vec::new();
    let mut inputs = Vec::new();
    for (path, f) in paths.iter().zip(&fixtures) {
        let outcomes = out.join(format!("reverse-{}-v{}.jsonl", f.meta.name, f.meta.version));
        let score = levels::score(&http, &engine, args.engine, f, &outcomes)?;
        eprintln!(
            "{:?} reverse against {}: {} points, {} failed",
            args.engine,
            score.label(),
            score.points,
            score.failed
        );
        inputs.push(serde_json::json!({
            "fixture": score.label(),
            "path": path,
            "sha256": sha256(path)?,
        }));
        scores.push(score);
    }
    write_pretty_json(
        out.join("levels.json"),
        &serde_json::json!({
            "date_utc": utc_stamp(),
            "command": std::env::args().collect::<Vec<_>>(),
            "engine": args.engine,
            "port": engine.port,
            "fixtures": inputs,
            "scores": scores,
        }),
    )?;
    report::write(&out.join("levels.md"), args.engine, &scores)?;
    println!("{}", out.display());
    ensure!(
        scores.iter().all(|s| s.failed < s.points),
        "a fixture has no valid responses, see {}",
        out.display()
    );
    Ok(())
}

fn sha256(path: &Path) -> Result<String> {
    let out = Command::new("sha256sum").arg(path).output()?;
    ensure!(out.status.success(), "sha256sum {} failed", path.display());
    let text = String::from_utf8_lossy(&out.stdout);
    Ok(text
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_string())
}

fn write_pretty_json(path: impl AsRef<Path>, value: &impl serde::Serialize) -> Result<()> {
    std::fs::write(path, serde_json::to_string_pretty(value)? + "\n")?;
    Ok(())
}

fn utc_stamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let (y, mo, d) = civil_from_days((secs / 86_400) as i64);
    let s = secs % 86_400;
    format!(
        "{y:04}{mo:02}{d:02}T{:02}{:02}{:02}Z",
        s / 3600,
        s / 60 % 60,
        s % 60
    )
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}
