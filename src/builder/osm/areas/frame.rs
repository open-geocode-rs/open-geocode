use std::collections::BTreeSet;

use rayon::prelude::*;

use crate::{
    error::{Error, Result},
    pack::areas::{
        Frame,
        block::{AtomBlock, CoordinateUse, asset_key, decode_list, frame_key, number},
    },
    util::codec::{get_u64, put_u64},
};

use super::super::{boundary::BoundaryCandidate, footprint::Footprint};

const MAGIC: &[u8] = b"OGATOMS3";
const LEVEL: i32 = 19;

pub(super) fn footprint_frames(footprints: &[Footprint]) -> BTreeSet<[u32; 2]> {
    footprints
        .iter()
        .flat_map(Footprint::cells)
        .map(frame_key)
        .collect()
}

fn encode_rows(block: &AtomBlock<BoundaryCandidate>, out: &mut Vec<u8>) -> u64 {
    put_u64(out, block.areas.len() as u64);
    let start = out.len();
    for area in &block.areas {
        area.encode_atom_row(out);
    }
    (out.len() - start) as u64
}

fn decode_rows(mut input: &[u8]) -> Result<Vec<BoundaryCandidate>> {
    let areas = decode_list(&mut input, BoundaryCandidate::decode_atom_row)?;
    if !input.is_empty() {
        return Err(Error::Decode("trailing atom area rows"));
    }
    Ok(areas)
}

fn field<'a>(input: &mut &'a [u8]) -> Result<&'a [u8]> {
    let bytes = size(input)?;
    let (value, rest) = input
        .split_at_checked(bytes)
        .ok_or(Error::Decode("truncated atom block"))?;
    *input = rest;
    Ok(value)
}

fn size(input: &mut &[u8]) -> Result<usize> {
    usize::try_from(get_u64(input)?)
        .map_err(|_| Error::Decode("atom block size exceeds address space"))
}

pub(super) fn decode_frame(bytes: &[u8], decoded: usize) -> Result<Vec<u8>> {
    let data = zstd::bulk::decompress(bytes, decoded)
        .map_err(|_| Error::Decode("invalid atom compression"))?;
    if data.len() != decoded {
        return Err(Error::Decode(
            "an atom frame does not match its decoded size",
        ));
    }
    Ok(data)
}

pub(super) fn stage(block: &AtomBlock<BoundaryCandidate>, out: &mut Vec<u8>) -> Result<()> {
    let mut rows = Vec::new();
    encode_rows(block, &mut rows);
    put_u64(out, rows.len() as u64);
    out.extend_from_slice(&rows);
    block.encode_geometry(out)
}

pub(super) fn unstage(mut bytes: &[u8]) -> Result<AtomBlock<BoundaryCandidate>> {
    let rows = decode_rows(field(&mut bytes)?)?;
    AtomBlock::decode_geometry(bytes, rows, CoordinateUse::Exact)
}

pub(super) struct Asset {
    pub(super) bytes: Vec<u8>,
    pub(super) decoded: u64,
    pub(super) area_row_bytes: u64,
    pub(super) stored_edges: usize,
}

pub(super) fn encode(block: &AtomBlock<BoundaryCandidate>) -> Result<Asset> {
    let mut rows = Vec::new();
    let area_row_bytes = encode_rows(block, &mut rows);
    let compress = |raw: &[u8], level| {
        zstd::bulk::compress(raw, level).map_err(|_| Error::Decode("could not compress atom frame"))
    };
    let frames = block
        .split_frames()?
        .into_iter()
        .collect::<Vec<_>>()
        .into_par_iter()
        .map(|(key, part)| {
            let mut raw = Vec::new();
            part.encode_geometry(&mut raw)?;
            Ok((key, raw.len(), compress(&raw, LEVEL)?, part.edges.len()))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut bytes = Vec::new();
    bytes.extend_from_slice(MAGIC);
    put_u64(&mut bytes, rows.len() as u64);
    let packed = compress(&rows, LEVEL)?;
    put_u64(&mut bytes, packed.len() as u64);
    bytes.extend_from_slice(&packed);
    put_u64(&mut bytes, frames.len() as u64);
    let mut decoded = rows.len() as u64;
    let mut stored_edges = 0;
    for ([row, column], raw, packed, edges) in frames {
        stored_edges += edges;
        put_u64(&mut bytes, u64::from(row));
        put_u64(&mut bytes, u64::from(column));
        put_u64(&mut bytes, raw as u64);
        put_u64(&mut bytes, packed.len() as u64);
        bytes.extend_from_slice(&packed);
        decoded += raw as u64;
    }
    Ok(Asset {
        bytes,
        decoded,
        area_row_bytes,
        stored_edges,
    })
}

pub(super) fn open(
    mut input: &[u8],
    decoded: u64,
) -> Result<(Vec<super::BoundaryCandidate>, Vec<Frame<'_>>)> {
    input = input
        .strip_prefix(MAGIC)
        .ok_or(Error::Decode("invalid atom block signature"))?;
    let rows_bytes = size(&mut input)?;
    let rows_packed = field(&mut input)?;
    let count = size(&mut input)?;
    if count == 0 || count > 64 || rows_bytes as u64 > decoded {
        return Err(Error::Decode("invalid atom frame count or area rows"));
    }
    let mut total = rows_bytes as u64;
    let mut frames = Vec::with_capacity(count);
    for _ in 0..count {
        let key = [number(&mut input)?, number(&mut input)?];
        if key[0] >= 2500 || key[1] >= 1250 {
            return Err(Error::Decode("invalid atom frame key"));
        }
        let raw = size(&mut input)?;
        let bytes = field(&mut input)?;
        total = total
            .checked_add(raw as u64)
            .ok_or(Error::Decode("invalid atom block size"))?;
        frames.push(Frame {
            key,
            decoded: raw,
            bytes,
        });
    }
    if !input.is_empty() || total != decoded || frames.windows(2).any(|p| p[0].key >= p[1].key) {
        return Err(Error::Decode("invalid atom block length or frame order"));
    }
    let rows = decode_rows(&decode_frame(rows_packed, rows_bytes)?)?;
    Ok((rows, frames))
}

pub(super) fn decode(bytes: &[u8], decoded: u64) -> Result<AtomBlock<BoundaryCandidate>> {
    let (rows, frames) = open(bytes, decoded)?;
    decode_geometry(rows, &frames, CoordinateUse::Crossing)
}

pub(super) fn decode_geometry<A>(
    rows: Vec<A>,
    frames: &[Frame<'_>],
    coordinates: CoordinateUse,
) -> Result<AtomBlock<A>> {
    if let [only] = frames {
        let block = AtomBlock::decode_geometry(
            &decode_frame(only.bytes, only.decoded)?,
            rows,
            coordinates,
        )?;
        if block.key() != asset_key(only.key) {
            return Err(Error::Decode("atom frame key mismatch"));
        }
        return Ok(block);
    }
    let shapes = frames
        .iter()
        .map(|frame| {
            let block = AtomBlock::decode_geometry(
                &decode_frame(frame.bytes, frame.decoded)?,
                vec![(); rows.len()],
                coordinates,
            )?;
            if block.key() != asset_key(frame.key) {
                return Err(Error::Decode("atom frame key mismatch"));
            }
            Ok(block)
        })
        .collect::<Result<Vec<_>>>()?;
    AtomBlock::join_frames(rows, shapes)
}
