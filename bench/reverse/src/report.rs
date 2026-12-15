use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use crate::{answer::Format, levels::FixtureScore};
use anyhow::Result;

const LEVELS_NOTE: &str = "Each level of the first answer is graded against the truth fixture: right, wrong, or not given. Precision is the share of levels given that are right, with its 95% Wilson lower bound. Recall is the share of true levels given and right. Coverage is the share of true levels given. At target, each geographic fold keeps only the answers a monotone fit on the other folds trusts to the precision target, so coverage at target cannot be won by leaving levels out.";

fn percent(value: Option<f64>) -> String {
    value.map_or_else(|| "–".into(), |v| format!("{:.1}%", v * 100.0))
}

pub(crate) fn write(path: &Path, engine: Format, scores: &[FixtureScore]) -> Result<()> {
    let mut out = BufWriter::new(File::create(path)?);
    writeln!(
        out,
        "# Reverse answers level by level, {engine:?}\n\n{LEVELS_NOTE}"
    )?;
    for score in scores {
        writeln!(out, "\n## {}\n", score.label())?;
        writeln!(
            out,
            "{} failed requests out of {}.\n",
            score.failed, score.points
        )?;
        writeln!(
            out,
            "| Level | Group | Precision | 95% low | Recall | Coverage | Precision at target | Coverage at target |"
        )?;
        writeln!(out, "|---|---|---|---|---|---|---|---|")?;
        for row in &score.rows {
            writeln!(
                out,
                "| {} | {} | {} | {} | {} | {} | {} | {} |",
                row.level.name(),
                row.group.name(),
                percent(row.precision),
                percent(row.precision_lower),
                percent(row.recall),
                percent(row.coverage),
                percent(row.precision_at_target),
                percent(row.coverage_at_target)
            )?;
        }
    }
    out.flush()?;
    Ok(())
}
