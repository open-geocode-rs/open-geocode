use std::{io, path::PathBuf};

use clap::Parser;
use open_geocode::builder::osm::areas::sample_truth;

#[derive(Parser)]
struct Args {
    #[arg(long)]
    index: PathBuf,
    #[arg(long)]
    fixture: PathBuf,
}

fn main() -> open_geocode::Result<()> {
    let args = Args::parse();
    sample_truth(&args.index, &args.fixture, io::stdout().lock())
}
