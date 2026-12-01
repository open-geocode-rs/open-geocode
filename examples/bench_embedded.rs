//! Opens a Pack once and labels one address per input line.
//!
//! Input is `id<TAB>text` per line on stdin. Output is one JSON object per
//! line on stdout with the first reading of `LatticeTagger::parse`, the same
//! reading `open-geocode parse query` prints first.
//!
//! With `--coverage`, input is `id<TAB>street<TAB>town<TAB>region` and the
//! output says whether the Pack's dictionaries hold each name.

use std::{
    io::{BufRead, BufWriter, Write},
    path::PathBuf,
    time::Instant,
};

use anyhow::{Context, Result, bail};
use open_geocode::parse::lattice::{
    LatticeTagger,
    dictionary::{Dictionaries, Field},
    dictionary_key,
    weights::{WEIGHTS_SECTION, WEIGHTS_VERSION, Weights},
};
use serde_json::json;

fn main() -> Result<()> {
    let mut pack = None;
    let mut coverage = false;
    let mut embedded_only = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--pack" => pack = Some(PathBuf::from(args.next().context("--pack needs a path")?)),
            "--coverage" => coverage = true,
            "--embedded-only" => embedded_only = true,
            other => bail!("unknown argument {other}"),
        }
    }
    let pack = pack.context("--pack is required")?;
    let opened = Instant::now();
    let container = open_geocode::container::Container::open(&pack)?;
    let embedded = container.section(WEIGHTS_SECTION, WEIGHTS_VERSION)?;
    let mut tagger = LatticeTagger::open(&pack)?;
    let raw = Weights::from_bytes(embedded.as_slice())?;
    if embedded_only {
        tagger.set_weights(raw.clone());
    }
    anyhow::ensure!(
        tagger.weights().to_bytes() == raw.to_bytes(),
        "runtime weights differ from embedded weights"
    );
    eprintln!(
        "embedded weights: {} bytes, checksum {:016x}",
        embedded.len(),
        xxhash_rust::xxh3::xxh3_64(embedded.as_slice())
    );
    eprintln!(
        "runtime transition profile: {}",
        tagger.weights().transition_profile().unwrap_or("none")
    );
    eprintln!("opened in {:.3}s", opened.elapsed().as_secs_f64());

    let stdin = std::io::stdin().lock();
    let mut out = BufWriter::new(std::io::stdout().lock());
    let started = Instant::now();
    let mut rows = 0usize;
    for line in stdin.lines() {
        let line = line?;
        let mut fields = line.split('\t');
        let id = fields.next().unwrap_or_default();
        let value = if coverage {
            let street = fields.next().unwrap_or_default();
            let town = fields.next().unwrap_or_default();
            let region = fields.next().unwrap_or_default();
            let dictionaries = tagger.dictionaries();
            json!({
                "id": id,
                "street_known": known_street(dictionaries, street),
                "town_known": known(dictionaries, Field::Locality, town),
                "region_known": if region.is_empty() {
                    None
                } else {
                    Some(known(dictionaries, Field::Region, region))
                },
            })
        } else {
            let text = fields.next().unwrap_or_default();
            let parses = tagger.parse(text);
            match parses.first() {
                Some(best) => json!({
                    "id": id,
                    "tokens": best.tokens.iter().map(|t| (t.token.as_str(), t.label.name())).collect::<Vec<_>>(),
                    "pieces": best.pieces.iter().map(|t| (t.token.as_str(), t.label.name())).collect::<Vec<_>>(),
                    "country": best.country.map(|code| code.to_string()),
                }),
                None => json!({ "id": id, "tokens": [], "pieces": [], "country": null }),
            }
        };
        serde_json::to_writer(&mut out, &value)?;
        out.write_all(b"\n")?;
        rows += 1;
    }
    out.flush()?;
    let seconds = started.elapsed().as_secs_f64();
    eprintln!(
        "rows {rows} in {seconds:.3}s, {:.1} rows/s",
        rows as f64 / seconds.max(1e-9)
    );
    Ok(())
}

fn known(dictionaries: &Dictionaries, field: Field, name: &str) -> bool {
    dictionary_key(name).is_some_and(|key| dictionaries.contains(field, &key))
}

fn known_street(dictionaries: &Dictionaries, line: &str) -> bool {
    let words = line
        .split_whitespace()
        .filter(|word| !word.chars().any(|c| c.is_numeric()))
        .collect::<Vec<_>>();
    !words.is_empty() && known(dictionaries, Field::Street, &words.join(" "))
}
