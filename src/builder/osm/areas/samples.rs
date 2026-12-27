use std::{
    collections::BTreeMap,
    fs::File,
    io::{BufReader, Read, Seek, SeekFrom, Write},
    path::Path,
};

use serde::{Deserialize, Serialize};

use crate::{
    error::{Error, IoPathExt, Result},
    pinned,
    record::{PlaceLayer, chain::name_chain},
};

use super::{
    super::{containment::fixed, locations::degrees},
    FORMAT_VERSION, Index, read_atom_block,
};

#[derive(Deserialize)]
struct Fixture {
    points: Vec<Point>,
}

#[derive(Deserialize)]
struct Point {
    id: String,
    lon: f64,
    lat: f64,
}

#[derive(Serialize)]
struct Sample {
    id: String,
    lon: f64,
    lat: f64,
    truth: BTreeMap<&'static str, Vec<NamedArea>>,
}

#[derive(Serialize)]
struct NamedArea {
    id: String,
    name: String,
    aliases: Vec<String>,
}

pub fn sample_truth(index_path: &Path, fixture_path: &Path, output: impl Write) -> Result<()> {
    let fixture = File::open(fixture_path).at("failed to open", fixture_path)?;
    let fixture: Fixture = serde_json::from_reader(BufReader::new(fixture))?;
    let mut points = Vec::with_capacity(fixture.points.len());
    let mut samples = Vec::with_capacity(fixture.points.len());
    for point in fixture.points {
        if !(-180.0..=180.0).contains(&point.lon) || !(-90.0..=90.0).contains(&point.lat) {
            return Err(Error::BadInput(format!(
                "fixture point {} falls outside longitude or latitude bounds",
                point.id
            )));
        }
        points.push([fixed(point.lon), fixed(point.lat)]);
        samples.push(Sample {
            id: point.id,
            lon: point.lon,
            lat: point.lat,
            truth: BTreeMap::new(),
        });
    }
    let index = File::open(index_path).at("failed to open", index_path)?;
    let index: Index = serde_json::from_reader(BufReader::new(index))?;
    if index.version != FORMAT_VERSION {
        return Err(Error::Decode("unsupported admin areas index version"));
    }
    for block in index.blocks {
        let [west, south, east, north] = [
            block.bounds.west,
            block.bounds.south,
            block.bounds.east,
            block.bounds.north,
        ];
        let matches = points
            .iter()
            .enumerate()
            .filter(|(_, point)| {
                let [lon, lat] = point.map(degrees);
                (west..=east).contains(&lon) && (south..=north).contains(&lat)
            })
            .collect::<Vec<_>>();
        if matches.is_empty() {
            continue;
        }
        let part_path = index_path.with_extension(format!("data.{:03}", block.part));
        let mut part = File::open(&part_path).at("failed to open", &part_path)?;
        let length = part.metadata().at("failed to inspect", &part_path)?.len();
        if index.parts.get(block.part) != Some(&length)
            || block
                .offset
                .checked_add(block.bytes)
                .is_none_or(|end| end > length)
        {
            return Err(Error::Decode("admin areas block exceeds its data part"));
        }
        let bytes = usize::try_from(block.bytes)?;
        let mut compressed = Vec::new();
        compressed.try_reserve_exact(bytes).map_err(|_| {
            Error::OutOfResources(format!(
                "could not allocate {bytes} bytes for an atom block"
            ))
        })?;
        compressed.resize(bytes, 0);
        part.seek(SeekFrom::Start(block.offset))
            .at("failed to seek", &part_path)?;
        part.read_exact(&mut compressed)
            .at("failed to read", &part_path)?;
        let mut hash = super::Sha256::new(&super::SHA256);
        hash.update(&compressed);
        if pinned::hex(hash) != block.sha256 {
            return Err(Error::Decode("admin areas block checksum mismatch"));
        }
        let atom = read_atom_block(&compressed, block.decoded_bytes)?;
        for (sample, &[lon, lat]) in matches {
            let areas = atom.containing_areas(lon, lat).unwrap_or_default();
            let named = name_chain(areas.iter().map(|area| area.chain_area()), None);
            for (tier, key) in PlaceLayer::ALL.into_iter().zip(named) {
                let Some(area) = areas.iter().find(|area| Some(area.chain_area().key) == key)
                else {
                    continue;
                };
                let (name, aliases) = area.atom_names();
                samples[sample].truth.insert(
                    tier.as_str(),
                    vec![NamedArea {
                        id: area.atom_source_name(),
                        name: name.to_string(),
                        aliases: aliases.to_vec(),
                    }],
                );
            }
        }
    }
    serde_json::to_writer(output, &samples)?;
    Ok(())
}
