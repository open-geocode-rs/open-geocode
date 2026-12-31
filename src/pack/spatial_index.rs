use std::{
    cmp::{Ordering, Reverse},
    collections::BinaryHeap,
    fs::File,
    io::{BufReader, BufWriter, Read, Write},
    path::PathBuf,
    sync::Arc,
};

use crate::error::{Error, Result};
use geojson::Geometry;
use serde::{Deserialize, Serialize};

use crate::geo::dequantize;
use crate::geo::quantize;
use crate::{
    container::{self, Bytes, Container},
    extsort::{Scratch, ScratchFile},
    pack::RowIndex,
    record::{Layer, Record},
    records::{self, BLOCK_RECORDS},
    util::{
        bits::{self, BitWriter},
        codec::{get_u8, get_u64, put_u64, read_u32_le, read_u64_le},
        geo::{EARTH_RADIUS_M, haversine_m, line_parts},
    },
};

pub const SPATIAL_VERSION: u32 = 4;
const BLOCKS: &str = "spatial/blocks";
const LINES: &str = "spatial/lines";
const CONTEXT: &str = "spatial/context";

const NODE_SIZE: usize = 16;
const BOX_BYTES: usize = 16;
const HEADER_BYTES: usize = 10;
const LOWER_BOUND_SLACK: f64 = 0.99;

type BoundingBox = [i32; 4];
const LABEL: &str = "pack-spatial";
const EMPTY: BoundingBox = [i32::MAX, i32::MAX, i32::MIN, i32::MIN];

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct PointCandidate {
    pub record_id: RowIndex,
    pub layer: Layer,
    pub lon: f64,
    pub lat: f64,
    pub distance_m: f64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SegmentCandidate {
    pub record_id: RowIndex,
    pub layer: Layer,
    pub closest_lon: f64,
    pub closest_lat: f64,
    pub distance_m: f64,
    pub fraction: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Commit {
    pub point_count: u64,
    pub line_count: u64,
    pub block_count: u64,
    pub context_point_count: u64,
}

fn bbox_bytes(bbox: BoundingBox) -> [u8; BOX_BYTES] {
    let mut bytes = [0; BOX_BYTES];
    for (chunk, value) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(bbox) {
        *chunk = value.to_le_bytes();
    }
    bytes
}

fn bbox_of(bytes: &[u8; BOX_BYTES]) -> BoundingBox {
    let (values, _) = bytes.as_chunks::<4>();
    std::array::from_fn(|at| i32::from_le_bytes(values[at]))
}

fn overlaps(left: BoundingBox, right: BoundingBox) -> bool {
    left[0] <= right[2] && right[0] <= left[2] && left[1] <= right[3] && right[1] <= left[3]
}

fn union(left: BoundingBox, right: BoundingBox) -> BoundingBox {
    [
        left[0].min(right[0]),
        left[1].min(right[1]),
        left[2].max(right[2]),
        left[3].max(right[3]),
    ]
}

#[derive(Debug)]
struct TreeWriter {
    name: String,
    leaves: BufWriter<ScratchFile>,
    ids: Option<BufWriter<ScratchFile>>,
    count: u64,
    parents: Vec<BoundingBox>,
    open: BoundingBox,
    saved: Option<ScratchFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct TreeState {
    leaves: (String, u64),
    ids: Option<(String, u64)>,
    parents: (String, u64),
    count: u64,
    open: BoundingBox,
}

impl TreeWriter {
    fn create(scratch: &Arc<Scratch>, name: &str, with_ids: bool) -> Result<Self> {
        let create = |suffix: &str| -> Result<BufWriter<ScratchFile>> {
            let file =
                ScratchFile::create(scratch, LABEL, &format!("spatial-{name}-{suffix}.bin"))?;
            Ok(BufWriter::with_capacity(1 << 20, file))
        };
        Ok(Self {
            name: name.to_string(),
            leaves: create("leaves")?,
            ids: with_ids.then(|| create("ids")).transpose()?,
            count: 0,
            parents: Vec::new(),
            open: EMPTY,
            saved: None,
        })
    }

    fn state(&mut self, scratch: &Arc<Scratch>) -> Result<TreeState> {
        let flushed = |file: &mut BufWriter<ScratchFile>| -> Result<(String, u64)> {
            file.flush()?;
            Ok((file.get_ref().name(), file.get_ref().bytes()))
        };
        if self.saved.is_none() {
            let mut file = BufWriter::new(ScratchFile::create(
                scratch,
                LABEL,
                &format!("spatial-{}-parents.bin", self.name),
            )?);
            for bbox in &self.parents {
                file.write_all(&bbox_bytes(*bbox))?;
            }
            self.saved = Some(crate::extsort::flushed(file)?);
        }
        let saved = self.saved.as_ref().expect("parents saved");
        Ok(TreeState {
            leaves: flushed(&mut self.leaves)?,
            ids: self.ids.as_mut().map(flushed).transpose()?,
            parents: (saved.name(), saved.bytes()),
            count: self.count,
            open: self.open,
        })
    }

    fn files(&self) -> Vec<PathBuf> {
        std::iter::once(self.leaves.get_ref().path())
            .chain(self.ids.as_ref().map(|ids| ids.get_ref().path()))
            .chain(self.saved.as_ref().map(ScratchFile::path))
            .map(std::path::Path::to_path_buf)
            .collect()
    }

    fn restore(scratch: &Arc<Scratch>, name: &str, state: &TreeState) -> Result<Self> {
        let reopen = |(file, bytes): &(String, u64)| -> Result<BufWriter<ScratchFile>> {
            Ok(BufWriter::with_capacity(
                1 << 20,
                ScratchFile::reopen(scratch, LABEL, file, *bytes)?,
            ))
        };
        let saved = ScratchFile::reopen(scratch, LABEL, &state.parents.0, state.parents.1)?;
        let bytes = std::fs::read(saved.path())?;
        let parents = bytes
            .as_chunks::<BOX_BYTES>()
            .0
            .iter()
            .map(bbox_of)
            .collect();
        Ok(Self {
            name: name.to_string(),
            leaves: reopen(&state.leaves)?,
            ids: state.ids.as_ref().map(reopen).transpose()?,
            count: state.count,
            parents,
            open: state.open,
            saved: Some(saved),
        })
    }

    fn push(&mut self, bbox: BoundingBox, id: u64) -> Result<()> {
        self.leaves.write_all(&bbox_bytes(bbox))?;
        if let Some(ids) = &mut self.ids {
            ids.write_all(&id.to_le_bytes())?;
        }
        self.open = union(self.open, bbox);
        self.count += 1;
        if self.count.is_multiple_of(NODE_SIZE as u64) {
            self.parents.push(std::mem::replace(&mut self.open, EMPTY));
        }
        Ok(())
    }

    fn finish(mut self, pack: &mut container::Writer, name: &str) -> Result<u64> {
        if !self.count.is_multiple_of(NODE_SIZE as u64) {
            self.parents.push(self.open);
        }
        let mut levels = Vec::new();
        if !self.parents.is_empty() {
            levels.push(std::mem::take(&mut self.parents));
            while levels.last().is_some_and(|level| level.len() > 1) {
                let below = levels.last().expect("a level");
                let above = below
                    .chunks(NODE_SIZE)
                    .map(|children| children.iter().copied().fold(EMPTY, union))
                    .collect();
                levels.push(above);
            }
        }
        self.leaves.flush()?;
        if let Some(ids) = &mut self.ids {
            ids.flush()?;
        }
        let nodes = levels.first().map_or(&[][..], Vec::as_slice);
        let mut offsets = Vec::with_capacity(nodes.len());
        let mut data_bytes = 0u64;
        let mut node = Vec::new();
        self.each_node(nodes, |parent, leaves| {
            node.clear();
            encode_node(parent, leaves, self.ids.is_some(), &mut node)?;
            offsets.push(data_bytes);
            data_bytes += u64::try_from(node.len())?;
            Ok(())
        })?;
        let offset_width: u8 = if u32::try_from(data_bytes).is_ok() {
            4
        } else {
            8
        };

        pack.begin(name, SPATIAL_VERSION)?;
        pack.write_all(&self.count.to_le_bytes())?;
        pack.write_all(&[u8::from(self.ids.is_some()), offset_width])?;
        for level in &levels {
            for bbox in level {
                pack.write_all(&bbox_bytes(*bbox))?;
            }
        }
        for offset in offsets {
            pack.write_all(&offset.to_le_bytes()[..usize::from(offset_width)])?;
        }
        let mut written = 0u64;
        self.each_node(nodes, |parent, leaves| {
            node.clear();
            encode_node(parent, leaves, self.ids.is_some(), &mut node)?;
            written += u64::try_from(node.len())?;
            Ok(pack.write_all(&node)?)
        })?;
        if written != data_bytes {
            return Err(Error::Inconsistent(format!(
                "spatial index {name} encoded {written} bytes after sizing {data_bytes}"
            )));
        }
        pack.write_all(&[0; bits::PADDING])?;
        pack.end()?;
        Ok(self.count)
    }

    fn each_node(
        &self,
        parents: &[BoundingBox],
        mut visit: impl FnMut(BoundingBox, &[Leaf]) -> Result<()>,
    ) -> Result<()> {
        let mut leaves = BufReader::new(File::open(self.leaves.get_ref().path())?);
        let mut ids = self
            .ids
            .as_ref()
            .map(|ids| File::open(ids.get_ref().path()).map(BufReader::new))
            .transpose()?;
        let mut node = Vec::with_capacity(NODE_SIZE);
        let mut item = 0u64;
        for &parent in parents {
            node.clear();
            while node.len() < NODE_SIZE && item < self.count {
                let mut bytes = [0; BOX_BYTES];
                leaves.read_exact(&mut bytes)?;
                let bbox = bbox_of(&bytes);
                let id = match &mut ids {
                    Some(ids) => {
                        let mut id = [0; 8];
                        ids.read_exact(&mut id)?;
                        u64::from_le_bytes(id)
                    }
                    None => item,
                };
                node.push((bbox, id));
                item += 1;
            }
            visit(parent, &node)?;
        }
        Ok(())
    }
}

type Leaf = (BoundingBox, u64);

fn span_width(low: i32, high: i32) -> u32 {
    u64::try_from(i64::from(high) - i64::from(low)).map_or(0, bits::width)
}

fn encode_node(
    parent: BoundingBox,
    leaves: &[Leaf],
    with_ids: bool,
    out: &mut Vec<u8>,
) -> Result<()> {
    let empties = leaves.iter().any(|(bbox, _)| *bbox == EMPTY);
    let points = leaves
        .iter()
        .filter(|(bbox, _)| *bbox != EMPTY)
        .all(|(bbox, _)| bbox[0] == bbox[2] && bbox[1] == bbox[3]);
    let (x_width, y_width) = (
        span_width(parent[0], parent[2]),
        span_width(parent[1], parent[3]),
    );
    let min_id = leaves.iter().map(|(_, id)| *id).min().unwrap_or(0);
    let id_width = leaves
        .iter()
        .map(|(_, id)| bits::width(id - min_id))
        .max()
        .unwrap_or(0);
    out.push(u8::from(points) | (u8::from(empties) << 1));
    if with_ids {
        out.push(u8::try_from(id_width)?);
        put_u64(out, min_id);
    }
    let offset = |base: i32, value: i32, width: u32| -> Result<u64> {
        u64::try_from(i64::from(value) - i64::from(base))
            .ok()
            .filter(|offset| bits::width(*offset) <= width)
            .ok_or_else(|| Error::Inconsistent(format!("leaf box {value} lies outside its node")))
    };
    let mut writer = BitWriter::new(out);
    for (bbox, id) in leaves {
        let empty = *bbox == EMPTY;
        if empties {
            writer.put(u64::from(empty), 1);
        }
        if !empty {
            writer.put(offset(parent[0], bbox[0], x_width)?, x_width);
            writer.put(offset(parent[1], bbox[1], y_width)?, y_width);
            if !points {
                writer.put(offset(parent[0], bbox[2], x_width)?, x_width);
                writer.put(offset(parent[1], bbox[3], y_width)?, y_width);
            }
        }
        if with_ids {
            writer.put(id - min_id, id_width);
        }
    }
    writer.finish();
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriterState {
    blocks: TreeState,
    lines: TreeState,
    context: TreeState,
    block: u64,
    block_box: BoundingBox,
    record_count: u64,
    points: u64,
}

#[derive(Debug)]
pub struct Writer {
    blocks: TreeWriter,
    lines: TreeWriter,
    context: TreeWriter,
    block: u64,
    block_box: BoundingBox,
    record_count: u64,
    points: u64,
}

impl Writer {
    pub fn new(scratch: &Arc<Scratch>) -> Result<Self> {
        Ok(Self {
            blocks: TreeWriter::create(scratch, "blocks", false)?,
            lines: TreeWriter::create(scratch, "lines", true)?,
            context: TreeWriter::create(scratch, "context", true)?,
            block: 0,
            block_box: EMPTY,
            record_count: 0,
            points: 0,
        })
    }

    pub fn into_sealing(self) -> Sealing {
        Sealing(self)
    }

    pub fn add(&mut self, record_id: RowIndex, record: &Record) -> Result<()> {
        if record_id < self.record_count {
            return Err(Error::Inconsistent(format!(
                "record {record_id} was indexed after record {}",
                self.record_count - 1
            )));
        }
        self.close_blocks_before(record_id / BLOCK_RECORDS)?;
        self.record_count = record_id + 1;
        match record {
            Record::Street(_) | Record::Interpolation(_) => {
                if let Some(bbox) = line_box(record.geometry())? {
                    self.lines.push(bbox, record_id)?;
                }
            }
            _ => {
                let Some([lon, lat]) = record.display_point() else {
                    return Ok(());
                };
                let (lon, lat) = (quantize(lon)?, quantize(lat)?);
                let bbox = [lon, lat, lon, lat];
                self.block_box = union(self.block_box, bbox);
                if record.layer().is_context() {
                    self.context.push(bbox, record_id)?;
                }
                self.points += 1;
            }
        }
        Ok(())
    }

    fn close_blocks_before(&mut self, block: u64) -> Result<()> {
        while self.block < block {
            self.blocks.push(self.block_box, self.block)?;
            self.block_box = EMPTY;
            self.block += 1;
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct Sealing(Writer);

impl Sealing {
    pub fn state(&mut self, scratch: &Arc<Scratch>) -> Result<WriterState> {
        let writer = &mut self.0;
        Ok(WriterState {
            blocks: writer.blocks.state(scratch)?,
            lines: writer.lines.state(scratch)?,
            context: writer.context.state(scratch)?,
            block: writer.block,
            block_box: writer.block_box,
            record_count: writer.record_count,
            points: writer.points,
        })
    }

    pub fn files(&self) -> Vec<PathBuf> {
        let writer = &self.0;
        [&writer.blocks, &writer.lines, &writer.context]
            .into_iter()
            .flat_map(TreeWriter::files)
            .collect()
    }

    pub fn restore(scratch: &Arc<Scratch>, state: &WriterState) -> Result<Self> {
        Ok(Self(Writer {
            blocks: TreeWriter::restore(scratch, "blocks", &state.blocks)?,
            lines: TreeWriter::restore(scratch, "lines", &state.lines)?,
            context: TreeWriter::restore(scratch, "context", &state.context)?,
            block: state.block,
            block_box: state.block_box,
            record_count: state.record_count,
            points: state.points,
        }))
    }

    pub fn finish(self, pack: &mut container::Writer) -> Result<Commit> {
        let Self(mut writer) = self;
        writer.close_blocks_before(writer.record_count.div_ceil(BLOCK_RECORDS))?;
        Ok(Commit {
            point_count: writer.points,
            block_count: writer.blocks.finish(pack, BLOCKS)?,
            line_count: writer.lines.finish(pack, LINES)?,
            context_point_count: writer.context.finish(pack, CONTEXT)?,
        })
    }
}

fn line_box(geometry: &Geometry) -> Result<Option<BoundingBox>> {
    let Some(parts) = line_parts(geometry) else {
        return Ok(None);
    };
    let mut bbox = EMPTY;
    for position in parts.into_iter().flatten() {
        if let [lon, lat, ..] = position.as_slice()
            && lon.is_finite()
            && lat.is_finite()
        {
            let (lon, lat) = (quantize(*lon)?, quantize(*lat)?);
            bbox = union(bbox, [lon, lat, lon, lat]);
        }
    }
    Ok((bbox[0] <= bbox[2]).then_some(bbox))
}

#[derive(Clone)]
struct Tree {
    name: &'static str,
    bytes: Bytes,
    count: usize,
    with_ids: bool,
    offset_width: usize,
    levels: Vec<(usize, usize)>,
    directory_start: usize,
    data_start: usize,
}

struct LeafNode {
    first: usize,
    len: usize,
    leaves: [Leaf; NODE_SIZE],
}

impl LeafNode {
    fn iter(&self) -> impl DoubleEndedIterator<Item = (usize, &Leaf)> {
        self.leaves
            .iter()
            .take(self.len)
            .enumerate()
            .map(|(at, leaf)| (self.first + at, leaf))
    }
}

impl Tree {
    fn open(container: &Container, name: &'static str) -> Result<Self> {
        let bytes = container.section(name, SPATIAL_VERSION)?;
        let inconsistent = || Error::Inconsistent(format!("spatial index {name} is inconsistent"));
        let count = usize::try_from(read_u64_le(&bytes, 0).ok_or_else(inconsistent)?)?;
        let with_ids = match bytes.get(8) {
            Some(0) => false,
            Some(1) => true,
            _ => return Err(inconsistent()),
        };
        let offset_width = match bytes.get(9) {
            Some(4) => 4,
            Some(8) => 8,
            _ => return Err(inconsistent()),
        };
        let mut levels = Vec::new();
        let mut nodes = 0usize;
        if count > 0 {
            let mut len = count;
            loop {
                levels.push((nodes, len));
                nodes = nodes.checked_add(len).ok_or_else(inconsistent)?;
                if levels.len() > 1 && len == 1 {
                    break;
                }
                len = len.div_ceil(NODE_SIZE);
            }
        }
        let directory_start = (nodes - count)
            .checked_mul(BOX_BYTES)
            .and_then(|parents| parents.checked_add(HEADER_BYTES))
            .ok_or_else(inconsistent)?;
        let data_start = count
            .div_ceil(NODE_SIZE)
            .checked_mul(offset_width)
            .and_then(|directory| directory.checked_add(directory_start))
            .filter(|start| *start <= bytes.len())
            .ok_or_else(inconsistent)?;
        Ok(Self {
            name,
            bytes,
            count,
            with_ids,
            offset_width,
            levels,
            directory_start,
            data_start,
        })
    }

    fn inconsistent(&self) -> Error {
        Error::Inconsistent(format!("spatial index {} is inconsistent", self.name))
    }

    fn bbox(&self, node: usize) -> Result<BoundingBox> {
        let at = node
            .checked_sub(self.count)
            .and_then(|parent| parent.checked_mul(BOX_BYTES))
            .and_then(|offset| offset.checked_add(HEADER_BYTES))
            .filter(|at| at + BOX_BYTES <= self.directory_start)
            .ok_or_else(|| self.inconsistent())?;
        let bytes = self
            .bytes
            .get(at..)
            .and_then(|bytes| bytes.first_chunk())
            .ok_or_else(|| self.inconsistent())?;
        Ok(bbox_of(bytes))
    }

    fn leaves(&self, node: usize) -> Result<LeafNode> {
        let first = node
            .checked_mul(NODE_SIZE)
            .filter(|first| *first < self.count)
            .ok_or_else(|| self.inconsistent())?;
        let parent = self.bbox(self.count + node)?;
        let entry = self.directory_start + node * self.offset_width;
        let offset = if self.offset_width == 4 {
            read_u32_le(&self.bytes, entry).map(u64::from)
        } else {
            read_u64_le(&self.bytes, entry)
        }
        .ok_or_else(|| self.inconsistent())?;
        let data = self
            .bytes
            .get(self.data_start..)
            .ok_or_else(|| self.inconsistent())?;
        let mut input = data
            .get(usize::try_from(offset)?..)
            .ok_or_else(|| self.inconsistent())?;
        let flags = get_u8(&mut input)?;
        let (points, empties) = (flags & 1 == 1, flags & 2 == 2);
        let (id_width, min_id) = if self.with_ids {
            (u32::from(get_u8(&mut input)?), get_u64(&mut input)?)
        } else {
            (0, 0)
        };
        let (x_width, y_width) = (
            span_width(parent[0], parent[2]),
            span_width(parent[1], parent[3]),
        );
        let mut bit = (data.len() - input.len()) * 8;
        let mut take = |width: u32| -> Result<u64> {
            let value = bits::get(data, bit, width).ok_or_else(|| self.inconsistent())?;
            bit += width as usize;
            Ok(value)
        };
        let coordinate = |base: i32, offset: u64| -> Result<i32> {
            i64::try_from(offset)
                .ok()
                .and_then(|offset| offset.checked_add(i64::from(base)))
                .and_then(|value| i32::try_from(value).ok())
                .ok_or_else(|| self.inconsistent())
        };
        let len = NODE_SIZE.min(self.count - first);
        let mut leaves = [(EMPTY, 0); NODE_SIZE];
        for (at, leaf) in leaves.iter_mut().take(len).enumerate() {
            let bbox = if empties && take(1)? == 1 {
                EMPTY
            } else {
                let west = coordinate(parent[0], take(x_width)?)?;
                let south = coordinate(parent[1], take(y_width)?)?;
                if points {
                    [west, south, west, south]
                } else {
                    let east = coordinate(parent[0], take(x_width)?)?;
                    let north = coordinate(parent[1], take(y_width)?)?;
                    [west, south, east, north]
                }
            };
            let id = if self.with_ids {
                min_id
                    .checked_add(take(id_width)?)
                    .ok_or_else(|| self.inconsistent())?
            } else {
                u64::try_from(first + at)?
            };
            *leaf = (bbox, id);
        }
        Ok(LeafNode { first, len, leaves })
    }

    fn intersects_where(
        &self,
        bounds: BoundingBox,
        mut matches: impl FnMut(u64) -> Result<bool>,
    ) -> Result<bool> {
        let Some(root) = self.levels.len().checked_sub(1) else {
            return Ok(false);
        };
        let mut pending = vec![(root, 0)];
        while let Some((level, node)) = pending.pop() {
            let (start, _) = self.levels[level];
            if !overlaps(self.bbox(start + node)?, bounds) {
                continue;
            }
            if level == 1 {
                for (_, (bbox, id)) in self.leaves(node)?.iter().rev() {
                    if overlaps(*bbox, bounds) && matches(*id)? {
                        return Ok(true);
                    }
                }
                continue;
            }
            let (_, count) = self.levels[level - 1];
            let children = node * NODE_SIZE..((node + 1) * NODE_SIZE).min(count);
            pending.extend(children.map(|child| (level - 1, child)));
        }
        Ok(false)
    }

    fn nearest(&self, lon: f64, lat: f64, radius_m: f64) -> Result<Nearest<'_>> {
        let mut pending = BinaryHeap::new();
        if let Some(&(root, _)) = self.levels.last() {
            pending.push(Reverse(Pending {
                distance_m: lower_bound_m(&self.bbox(root)?, lon, lat),
                level: self.levels.len() - 1,
                index: 0,
                id: 0,
            }));
        }
        Ok(Nearest {
            tree: self,
            lon,
            lat,
            radius_m,
            pending,
        })
    }
}

struct Nearest<'a> {
    tree: &'a Tree,
    lon: f64,
    lat: f64,
    radius_m: f64,
    pending: BinaryHeap<Reverse<Pending>>,
}

struct Pending {
    distance_m: f64,
    level: usize,
    index: usize,
    id: u64,
}

impl PartialEq for Pending {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Pending {}

impl PartialOrd for Pending {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Pending {
    fn cmp(&self, other: &Self) -> Ordering {
        self.distance_m
            .total_cmp(&other.distance_m)
            .then_with(|| self.level.cmp(&other.level))
            .then_with(|| self.index.cmp(&other.index))
    }
}

impl Nearest<'_> {
    fn expand(&mut self, node: &Pending) -> Result<()> {
        let level = node.level - 1;
        let mut push = |distance_m: f64, index: usize, id: u64| {
            if distance_m <= self.radius_m {
                self.pending.push(Reverse(Pending {
                    distance_m,
                    level,
                    index,
                    id,
                }));
            }
        };
        if level == 0 {
            for (index, (bbox, id)) in self.tree.leaves(node.index)?.iter() {
                push(lower_bound_m(bbox, self.lon, self.lat), index, *id);
            }
            return Ok(());
        }
        let (first, len) = self.tree.levels[level];
        for child in node.index * NODE_SIZE..((node.index + 1) * NODE_SIZE).min(len) {
            let bbox = self.tree.bbox(first + child)?;
            push(lower_bound_m(&bbox, self.lon, self.lat), child, 0);
        }
        Ok(())
    }
}

impl Iterator for Nearest<'_> {
    type Item = Result<(u64, f64)>;

    fn next(&mut self) -> Option<Self::Item> {
        while let Some(Reverse(node)) = self.pending.pop() {
            if node.distance_m > self.radius_m {
                self.pending.clear();
                return None;
            }
            if node.level == 0 {
                return Some(Ok((node.id, node.distance_m)));
            }
            if let Err(error) = self.expand(&node) {
                self.pending.clear();
                return Some(Err(error));
            }
        }
        None
    }
}

fn lower_bound_m(bbox: &BoundingBox, lon: f64, lat: f64) -> f64 {
    if bbox[0] > bbox[2] {
        return f64::INFINITY;
    }
    let [min_lon, min_lat, max_lon, max_lat] = bbox.map(dequantize);
    let d_lat = (min_lat - lat).max(lat - max_lat).max(0.0);
    let d_lon = if (min_lon..=max_lon).contains(&lon) {
        0.0
    } else {
        (min_lon - lon)
            .rem_euclid(360.0)
            .min((lon - max_lon).rem_euclid(360.0))
    };
    let poleward = lat.abs().max(min_lat.abs()).max(max_lat.abs()).min(90.0);
    let x = d_lon.to_radians() * poleward.to_radians().cos();
    let y = d_lat.to_radians();
    EARTH_RADIUS_M * x.hypot(y) * LOWER_BOUND_SLACK
}

pub(crate) struct Closest {
    limit: usize,
    distances: BinaryHeap<OrderedDistance>,
}

#[derive(PartialEq)]
struct OrderedDistance(f64);

impl Eq for OrderedDistance {}

impl PartialOrd for OrderedDistance {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for OrderedDistance {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.total_cmp(&other.0)
    }
}

impl Closest {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            limit,
            distances: BinaryHeap::new(),
        }
    }

    pub(crate) fn add(&mut self, distance_m: f64) {
        if self.limit == 0 {
            return;
        }
        self.distances.push(OrderedDistance(distance_m));
        if self.distances.len() > self.limit {
            self.distances.pop();
        }
    }

    pub(crate) fn settled(&self, bound: f64) -> bool {
        self.distances.len() >= self.limit
            && self.limit > 0
            && self
                .distances
                .peek()
                .is_some_and(|farthest| bound > farthest.0)
    }
}

#[derive(Clone)]
pub struct Reader {
    blocks: Tree,
    lines: Tree,
    context: Tree,
    records: records::Reader,
}

pub(crate) struct BlocksInBox<'a> {
    records: &'a records::Reader,
    bbox: BoundingBox,
    pub(crate) blocks: Vec<u64>,
}

impl BlocksInBox<'_> {
    pub(crate) fn visit_addresses(
        &self,
        block: u64,
        mut visit: impl FnMut(RowIndex, [f64; 2]),
    ) -> Result<()> {
        self.records.block_points(block, |id, layer, lon, lat, _| {
            if layer == Layer::Address && overlaps([lon, lat, lon, lat], self.bbox) {
                visit(id, [dequantize(lon), dequantize(lat)]);
            }
            Ok(())
        })
    }
}

impl std::fmt::Debug for Reader {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Reader")
            .field("blocks", &self.blocks.count)
            .field("lines", &self.lines.count)
            .field("context", &self.context.count)
            .finish()
    }
}

struct LineCache {
    segments: Vec<LineSegment>,
}

struct LineSegment {
    start: [f64; 2],
    end: [f64; 2],
    start_length: f64,
    end_length: f64,
}

impl LineCache {
    fn total(&self) -> f64 {
        self.segments
            .last()
            .map_or(0.0, |segment| segment.end_length)
    }
}

impl Reader {
    pub fn open(container: &Container, records: records::Reader) -> Result<Self> {
        let blocks = Tree::open(container, BLOCKS)?;
        if blocks.count as u64 != records.block_count() {
            return Err(Error::Inconsistent(
                "spatial index does not match the record blocks".into(),
            ));
        }
        Ok(Self {
            blocks,
            lines: Tree::open(container, LINES)?,
            context: Tree::open(container, CONTEXT)?,
            records,
        })
    }

    pub(crate) fn has_street_or_address(&self, area: &geo::Polygon) -> Result<bool> {
        use geo::{BoundingRect, Intersects};

        let Some(bounds) = area.bounding_rect() else {
            return Ok(false);
        };
        let quantized = [
            quantize(bounds.min().x)?,
            quantize(bounds.min().y)?,
            quantize(bounds.max().x)?,
            quantize(bounds.max().y)?,
        ];
        if self.lines.intersects_where(quantized, |id| {
            let Some(parts) = self.records.line(id)? else {
                return Ok(false);
            };
            Ok(parts.into_iter().any(|part| {
                let line = geo::LineString::from_iter(
                    part.into_iter()
                        .map(|[lon, lat]| (dequantize(lon), dequantize(lat))),
                );
                area.intersects(&line)
            }))
        })? {
            return Ok(true);
        }
        self.blocks.intersects_where(quantized, |block| {
            let mut found = false;
            self.records.block_points(block, |_, layer, lon, lat, _| {
                if !found && layer == Layer::Address {
                    found = area.intersects(&geo::Point::new(dequantize(lon), dequantize(lat)));
                }
                Ok(())
            })?;
            Ok(found)
        })
    }

    pub(crate) fn address_blocks_in_box(&self, bounds: [f64; 4]) -> Result<BlocksInBox<'_>> {
        let [west, south, east, north] = bounds;
        let bbox = [
            quantize(west)?,
            quantize(south)?,
            quantize(east)?,
            quantize(north)?,
        ];
        let mut blocks = Vec::new();
        let mut pending = Vec::new();
        pending.extend(
            self.blocks
                .levels
                .len()
                .checked_sub(1)
                .map(|root| (root, 0)),
        );
        while let Some((level, node)) = pending.pop() {
            let (start, _) = self.blocks.levels[level];
            if !overlaps(self.blocks.bbox(start + node)?, bbox) {
                continue;
            }
            if level == 1 {
                blocks.extend(
                    self.blocks
                        .leaves(node)?
                        .iter()
                        .filter(|(_, (block_box, _))| overlaps(*block_box, bbox))
                        .map(|(_, (_, block))| *block),
                );
            } else {
                let (_, count) = self.blocks.levels[level - 1];
                let children = node * NODE_SIZE..((node + 1) * NODE_SIZE).min(count);
                pending.extend(children.rev().map(|child| (level - 1, child)));
            }
        }
        Ok(BlocksInBox {
            records: &self.records,
            bbox,
            blocks,
        })
    }

    pub fn point_candidates(
        &self,
        lon: f64,
        lat: f64,
        layer: Layer,
        radius_m: f64,
        limit: usize,
    ) -> Result<Vec<PointCandidate>> {
        let candidates = self.block_points(lon, lat, radius_m, limit, |_, candidate| {
            Ok(candidate == layer)
        })?;
        Ok(closest_candidates(candidates, limit))
    }

    pub fn address_candidates(
        &self,
        lon: f64,
        lat: f64,
        radius_m: f64,
        limit: usize,
    ) -> Result<Vec<PointCandidate>> {
        self.address_candidates_where(lon, lat, radius_m, limit, |_| Ok(true))
    }

    pub(crate) fn house_candidates(
        &self,
        lon: f64,
        lat: f64,
        radius_m: f64,
        limit: usize,
    ) -> Result<Vec<PointCandidate>> {
        if self.records.holds_parcels() {
            let houses = self.address_candidates_where(lon, lat, radius_m, limit, |id| {
                Ok(!self.records.is_parcel(id)?)
            })?;
            if !houses.is_empty() {
                return Ok(houses);
            }
        }
        self.address_candidates(lon, lat, radius_m, limit)
    }

    pub(crate) fn address_candidates_where(
        &self,
        lon: f64,
        lat: f64,
        radius_m: f64,
        limit: usize,
        mut accept: impl FnMut(RowIndex) -> Result<bool>,
    ) -> Result<Vec<PointCandidate>> {
        let candidates = self.block_points(lon, lat, radius_m, limit, |id, layer| {
            if layer == Layer::Address {
                accept(id)
            } else {
                Ok(false)
            }
        })?;
        Ok(closest_candidates(candidates, limit))
    }

    pub fn poi_candidates_where(
        &self,
        lon: f64,
        lat: f64,
        radius_m: f64,
        limit: usize,
        budget: u64,
        accept: impl Fn(RowIndex, f64, f64) -> Result<bool>,
    ) -> Result<Option<Vec<PointCandidate>>> {
        let mut candidates = Vec::new();
        let mut closest = Closest::new(limit);
        let window = DegreeWindow::around(lat, radius_m);
        let mut tested = 0;
        for found in self.blocks.nearest(lon, lat, radius_m)? {
            let (block, bound) = found?;
            if closest.settled(bound) {
                break;
            }
            if tested > budget {
                return Ok(None);
            }
            crate::stop::check()?;
            self.records
                .block_points(block, |record_id, layer, point_lon, point_lat, line| {
                    if line || layer != Layer::Poi {
                        return Ok(());
                    }
                    let (point_lon, point_lat) = (dequantize(point_lon), dequantize(point_lat));
                    if !window.holds(lon, lat, point_lon, point_lat) {
                        return Ok(());
                    }
                    let distance_m = haversine_m(lon, lat, point_lon, point_lat);
                    if distance_m > radius_m {
                        return Ok(());
                    }
                    tested += 1;
                    if accept(record_id, point_lon, point_lat)? {
                        closest.add(distance_m);
                        candidates.push(PointCandidate {
                            record_id,
                            layer,
                            lon: point_lon,
                            lat: point_lat,
                            distance_m,
                        });
                    }
                    Ok(())
                })?;
        }
        Ok(Some(closest_candidates(candidates, limit)))
    }

    pub fn context_candidates(
        &self,
        lon: f64,
        lat: f64,
        radius_m: f64,
        limit: usize,
    ) -> Result<Vec<PointCandidate>> {
        self.nearest_context_points(lon, lat, radius_m, limit, |layer, _| Ok(layer.is_context()))
    }

    pub fn nearest_context_points(
        &self,
        lon: f64,
        lat: f64,
        radius_m: f64,
        limit: usize,
        mut keep: impl FnMut(Layer, RowIndex) -> Result<bool>,
    ) -> Result<Vec<PointCandidate>> {
        let mut candidates = Vec::new();
        let mut closest = Closest::new(limit);
        for found in self.context.nearest(lon, lat, radius_m)? {
            let (record_id, bound) = found?;
            if closest.settled(bound) {
                break;
            }
            let (layer, point_lon, point_lat) = self.records.point(record_id)?;
            let distance_m = haversine_m(lon, lat, point_lon, point_lat);
            if distance_m <= radius_m && keep(layer, record_id)? {
                closest.add(distance_m);
                candidates.push(PointCandidate {
                    record_id,
                    layer,
                    lon: point_lon,
                    lat: point_lat,
                    distance_m,
                });
            }
        }
        Ok(closest_candidates(candidates, limit))
    }

    pub fn any_context_point(
        &self,
        lon: f64,
        lat: f64,
        layer: Layer,
        radius_m: f64,
        mut matches: impl FnMut(RowIndex) -> Result<bool>,
    ) -> Result<Option<bool>> {
        let mut seen = false;
        for found in self.context.nearest(lon, lat, radius_m)? {
            let (record_id, _) = found?;
            let (point_layer, point_lon, point_lat) = self.records.point(record_id)?;
            if point_layer != layer || haversine_m(lon, lat, point_lon, point_lat) > radius_m {
                continue;
            }
            seen = true;
            if matches(record_id)? {
                return Ok(Some(true));
            }
        }
        Ok(seen.then_some(false))
    }

    pub fn segment_candidates(
        &self,
        lon: f64,
        lat: f64,
        layer: Layer,
        radius_m: f64,
        limit: usize,
    ) -> Result<Vec<SegmentCandidate>> {
        let origin = LocalFrame::new(lon, lat);
        let mut candidates = Vec::<SegmentCandidate>::new();
        let mut closest = Closest::new(limit);
        for found in self.lines.nearest(lon, lat, radius_m)? {
            let (record_id, bound) = found?;
            if closest.settled(bound) {
                break;
            }
            if self.records.header(record_id)?.layer != layer {
                continue;
            }
            let Some(parts) = self.records.line(record_id)? else {
                continue;
            };
            if !origin.reaches(&parts, radius_m) {
                continue;
            }
            let line = line_cache(parts);
            let total = line.total();
            let mut nearest: Option<SegmentCandidate> = None;
            for segment in &line.segments {
                if segment.end_length - segment.start_length <= f64::EPSILON {
                    continue;
                }
                let projection = origin.project(segment.start, segment.end);
                if projection.distance_m <= radius_m
                    && nearest
                        .as_ref()
                        .is_none_or(|held| projection.distance_m < held.distance_m)
                {
                    let start_fraction = segment.start_length / total;
                    let end_fraction = segment.end_length / total;
                    nearest = Some(SegmentCandidate {
                        record_id,
                        layer,
                        closest_lon: projection.lon,
                        closest_lat: projection.lat,
                        distance_m: projection.distance_m,
                        fraction: start_fraction + projection.t * (end_fraction - start_fraction),
                    });
                }
            }
            let Some(nearest) = nearest else {
                continue;
            };
            match candidates
                .iter_mut()
                .find(|held| held.record_id == record_id)
            {
                Some(held) if nearest.distance_m < held.distance_m => *held = nearest,
                Some(_) => {}
                None => {
                    closest.add(nearest.distance_m);
                    candidates.push(nearest);
                }
            }
        }
        Ok(closest_candidates(candidates, limit))
    }

    pub(crate) fn project_on_line(
        &self,
        record_id: RowIndex,
        points: &[[f64; 2]],
    ) -> Result<Option<Vec<(f64, f64)>>> {
        let Some(line) = self.records.line(record_id)?.map(line_cache) else {
            return Ok(None);
        };
        let total = line.total();
        if total <= f64::EPSILON {
            return Ok(None);
        }
        Ok(Some(
            points
                .iter()
                .map(|&[lon, lat]| {
                    let origin = LocalFrame::new(lon, lat);
                    line.segments
                        .iter()
                        .map(|segment| {
                            let projected = origin.project(segment.start, segment.end);
                            let along = segment.start_length
                                + projected.t * (segment.end_length - segment.start_length);
                            (along / total, projected.distance_m)
                        })
                        .min_by(|left, right| left.1.total_cmp(&right.1))
                        .expect("nonempty line")
                })
                .collect(),
        ))
    }

    pub(crate) fn left_of_line(
        &self,
        candidate: &SegmentCandidate,
        lon: f64,
        lat: f64,
    ) -> Result<Option<bool>> {
        let Some(line) = self.records.line(candidate.record_id)?.map(line_cache) else {
            return Ok(None);
        };
        let at = candidate.fraction * line.total();
        let Some(segment) = line.segments.iter().find(|segment| {
            segment.start_length <= at
                && at <= segment.end_length
                && segment.end_length > segment.start_length
        }) else {
            return Ok(None);
        };
        let [sx, sy] = segment.start;
        let [ex, ey] = segment.end;
        let cross = (ex - sx) * (lat - sy) - (ey - sy) * (lon - sx);
        Ok((candidate.distance_m >= 0.5 && cross != 0.0).then_some(cross > 0.0))
    }

    pub fn point_along_line(&self, record_id: RowIndex, fraction: f64) -> Result<Option<[f64; 2]>> {
        let Some(parts) = self.records.line(record_id)? else {
            return Ok(None);
        };
        let segments = || {
            parts.iter().flat_map(|part| {
                part.windows(2).map(|pair| {
                    let point = |[lon, lat]: [i32; 2]| [dequantize(lon), dequantize(lat)];
                    (point(pair[0]), point(pair[1]))
                })
            })
        };
        let mut total = 0.0;
        for (start, end) in segments() {
            total += haversine_m(start[0], start[1], end[0], end[1]);
        }
        let target = fraction.clamp(0.0, 1.0) * total;
        let mut found = None;
        let mut start_length = 0.0;
        for (start, end) in segments() {
            let end_length = start_length + haversine_m(start[0], start[1], end[0], end[1]);
            found = Some((start, end, start_length, end_length));
            if target <= end_length {
                break;
            }
            start_length = end_length;
        }
        let Some((start, end, start_length, end_length)) = found else {
            return Ok(None);
        };
        let length = end_length - start_length;
        let t = if length <= f64::EPSILON {
            0.0
        } else {
            (target - start_length) / length
        };
        Ok(Some([
            start[0] + t * (end[0] - start[0]),
            start[1] + t * (end[1] - start[1]),
        ]))
    }

    fn block_points(
        &self,
        lon: f64,
        lat: f64,
        radius_m: f64,
        limit: usize,
        mut accepts: impl FnMut(RowIndex, Layer) -> Result<bool>,
    ) -> Result<Vec<PointCandidate>> {
        let mut candidates = Vec::new();
        let mut closest = Closest::new(limit);
        let window = DegreeWindow::around(lat, radius_m);
        for found in self.blocks.nearest(lon, lat, radius_m)? {
            let (block, bound) = found?;
            if closest.settled(bound) {
                break;
            }
            self.records
                .block_points(block, |record_id, layer, point_lon, point_lat, line| {
                    if line {
                        return Ok(());
                    }
                    let (point_lon, point_lat) = (dequantize(point_lon), dequantize(point_lat));
                    if !window.holds(lon, lat, point_lon, point_lat) {
                        return Ok(());
                    }
                    let distance_m = haversine_m(lon, lat, point_lon, point_lat);
                    if distance_m <= radius_m && accepts(record_id, layer)? {
                        closest.add(distance_m);
                        candidates.push(PointCandidate {
                            record_id,
                            layer,
                            lon: point_lon,
                            lat: point_lat,
                            distance_m,
                        });
                    }
                    Ok(())
                })?;
        }
        Ok(candidates)
    }
}

struct DegreeWindow {
    lat: f64,
    lon: f64,
}

impl DegreeWindow {
    fn around(lat: f64, radius_m: f64) -> Self {
        let lat_degrees = (radius_m / EARTH_RADIUS_M).to_degrees() / LOWER_BOUND_SLACK;
        let cos = (lat.abs() + lat_degrees).min(90.0).to_radians().cos();
        Self {
            lat: lat_degrees,
            lon: if cos > 0.02 {
                lat_degrees / cos
            } else {
                f64::INFINITY
            },
        }
    }

    fn holds(&self, lon: f64, lat: f64, point_lon: f64, point_lat: f64) -> bool {
        let d_lon = (point_lon - lon).abs();
        (point_lat - lat).abs() <= self.lat && d_lon.min(360.0 - d_lon) <= self.lon
    }
}

fn degrees([lon, lat]: [i32; 2]) -> [f64; 2] {
    [dequantize(lon), dequantize(lat)]
}

fn line_cache(parts: Vec<Vec<[i32; 2]>>) -> LineCache {
    let mut segments = Vec::new();
    let mut total = 0.0;
    for part in parts {
        let points = part.into_iter().map(degrees).collect::<Vec<_>>();
        for pair in points.windows(2) {
            let start_length = total;
            total += haversine_m(pair[0][0], pair[0][1], pair[1][0], pair[1][1]);
            segments.push(LineSegment {
                start: pair[0],
                end: pair[1],
                start_length,
                end_length: total,
            });
        }
    }
    LineCache { segments }
}

pub(crate) struct SegmentProjection {
    lon: f64,
    lat: f64,
    distance_m: f64,
    pub(crate) t: f64,
}

pub(crate) fn project_to_segment_m(
    lon: f64,
    lat: f64,
    start: [f64; 2],
    end: [f64; 2],
) -> SegmentProjection {
    LocalFrame::new(lon, lat).project(start, end)
}

struct LocalFrame {
    lon: f64,
    lat: f64,
    cos_lat: f64,
}

impl LocalFrame {
    fn new(lon: f64, lat: f64) -> Self {
        Self {
            lon,
            lat,
            cos_lat: lat.to_radians().cos(),
        }
    }

    fn xy_m(&self, [lon, lat]: [f64; 2]) -> (f64, f64) {
        let x = (lon - self.lon).to_radians() * EARTH_RADIUS_M * self.cos_lat;
        let y = (lat - self.lat).to_radians() * EARTH_RADIUS_M;
        (x, y)
    }

    fn project(&self, start: [f64; 2], end: [f64; 2]) -> SegmentProjection {
        let (sx, sy) = self.xy_m(start);
        let (ex, ey) = self.xy_m(end);
        let vx = ex - sx;
        let vy = ey - sy;
        let length_2 = vx * vx + vy * vy;
        let t = if length_2 <= f64::EPSILON {
            0.0
        } else {
            (-(sx * vx + sy * vy) / length_2).clamp(0.0, 1.0)
        };
        let x = sx + t * vx;
        let y = sy + t * vy;
        SegmentProjection {
            lon: start[0] + t * (end[0] - start[0]),
            lat: start[1] + t * (end[1] - start[1]),
            distance_m: (x * x + y * y).sqrt(),
            t,
        }
    }

    fn reaches(&self, parts: &[Vec<[i32; 2]>], radius_m: f64) -> bool {
        parts
            .iter()
            .flat_map(|part| part.windows(2))
            .any(|pair| self.project(degrees(pair[0]), degrees(pair[1])).distance_m <= radius_m)
    }
}

trait CandidateDistance {
    fn distance_m(&self) -> f64;
}

impl CandidateDistance for PointCandidate {
    fn distance_m(&self) -> f64 {
        self.distance_m
    }
}

impl CandidateDistance for SegmentCandidate {
    fn distance_m(&self) -> f64 {
        self.distance_m
    }
}

fn compare_distance<T: CandidateDistance>(left: &T, right: &T) -> Ordering {
    left.distance_m()
        .partial_cmp(&right.distance_m())
        .unwrap_or(Ordering::Equal)
}

fn closest_candidates<T: CandidateDistance>(mut candidates: Vec<T>, limit: usize) -> Vec<T> {
    if limit > 0 && candidates.len() > limit {
        let mut indices: Vec<usize> = (0..candidates.len()).collect();
        indices.select_nth_unstable_by(limit - 1, |&left, &right| {
            compare_distance(&candidates[left], &candidates[right]).then_with(|| left.cmp(&right))
        });
        let cutoff_index = indices[limit - 1];
        let cutoff_distance = candidates[cutoff_index].distance_m();
        let mut index = 0;
        candidates.retain(|candidate| {
            let keep = candidate
                .distance_m()
                .partial_cmp(&cutoff_distance)
                .unwrap_or(Ordering::Equal)
                .then_with(|| index.cmp(&cutoff_index))
                != Ordering::Greater;
            index += 1;
            keep
        });
    }
    candidates.sort_by(compare_distance);
    candidates
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::geo::point_geometry;
    use crate::{
        record::{
            AddressComponents, AddressRecord, DerivedSourceProvenance, LocationPrecision,
            ObjectType, PostcodeRecord, SourceProvenance, StreetRecord,
        },
        records,
        test_support::TempDir,
    };
    use geojson::GeometryValue;

    #[test]
    fn closest_candidates_matches_stable_full_sort() {
        for count in [0, 1, 8, 1_000] {
            let candidates: Vec<_> = (0..count)
                .map(|id| PointCandidate {
                    record_id: id,
                    layer: Layer::Address,
                    lon: 0.0,
                    lat: 0.0,
                    distance_m: ((id * 37) % 23) as f64,
                })
                .collect();
            for limit in [0, 1, 3, 5, 8, 999, 1_000, 1_001] {
                let mut expected = candidates.clone();
                expected.sort_by(compare_distance);
                if limit > 0 {
                    expected.truncate(limit);
                }
                let actual = closest_candidates(candidates.clone(), limit);
                assert_eq!(
                    actual.iter().map(|hit| hit.record_id).collect::<Vec<_>>(),
                    expected.iter().map(|hit| hit.record_id).collect::<Vec<_>>(),
                    "count={count}, limit={limit}",
                );
            }
        }
    }

    fn address(lon: f64, lat: f64, object_id: i64) -> Record {
        Record::Address(AddressRecord {
            building: None,
            access: Vec::new(),
            disputed: false,
            street_postcodes: Vec::new(),
            address: AddressComponents {
                block_number_len: None,
                areas: Vec::new(),
                number: "10".to_string(),
                street: Some("King Street".to_string()),
                place: None,
                unit: None,
                locality: None,
                region: None,
                postcode: None,
                country: None,
            },
            geometry: point_geometry(lon, lat),
            location_precision: LocationPrecision::Point,
            source: SourceProvenance::osm(ObjectType::Node, object_id),
        })
    }

    fn poi(lon: f64, lat: f64, object_id: i64, category: &str) -> Record {
        Record::from(crate::record::PoiRecord {
            alt_names: Vec::new(),
            name: "Somewhere".to_string(),
            category: category.to_string(),
            address: None,
            geometry: point_geometry(lon, lat),
            location_precision: LocationPrecision::Point,
            source: SourceProvenance::osm(ObjectType::Node, object_id),
            prominence: Default::default(),
            wikidata: None,
            brand: None,
            details: None,
            gers_aliases: Vec::new(),
            aliases: Vec::new(),
        })
    }

    #[test]
    fn walks_to_the_nearest_poi_of_a_category_within_a_budget() {
        let mut records = (0..200)
            .map(|id| poi(-79.0 + id as f64 * 1e-5, 43.0, id, "amenity:cafe"))
            .collect::<Vec<_>>();
        records.push(poi(-79.01, 43.0, 900, "amenity:pharmacy"));
        let (_root, reader, _) = build(&records);
        let pharmacy = |record_id, _, _| {
            reader
                .records
                .poi_is_of(record_id, &["amenity pharmacy".into()])
        };

        let found = reader
            .poi_candidates_where(-79.0, 43.0, 5_000.0, 1, 1_000, pharmacy)
            .expect("walk")
            .expect("within budget");
        assert_eq!(found.len(), 1);
        assert!((found[0].lon + 79.01).abs() < 1e-6);
        assert!(
            reader
                .poi_candidates_where(-79.0, 43.0, 5_000.0, 1, 10, pharmacy)
                .expect("walk")
                .is_none()
        );
    }

    fn build(records: &[Record]) -> (TempDir, Reader, Commit) {
        let root = TempDir::new("spatial");
        let scratch = Scratch::create(root.join("scratch")).expect("scratch");
        let mut writer =
            records::Writer::create(&scratch, &crate::memory::MemoryBudget::unlimited())
                .expect("records");
        let mut spatial = Writer::new(&scratch).expect("spatial");
        for record in records {
            let id = writer.write(record, None).expect("write");
            spatial.add(id, record).expect("add");
        }
        let path = root.join("pack.ogp");
        let mut pack = container::Writer::create(&path).expect("pack");
        writer.finish(&mut pack).expect("records finish");
        let commit = spatial
            .into_sealing()
            .finish(&mut pack)
            .expect("spatial finish");
        pack.finish().expect("pack finish");
        let container = Container::open(&path).expect("open");
        let records = records::Reader::open(&container).expect("records reader");
        let reader = Reader::open(&container, records).expect("spatial reader");
        (root, reader, commit)
    }

    #[test]
    fn county_coverage_checks_points_inside_the_outline() {
        let (_root, reader, _) = build(&[address(-79.0, 43.0, 7)]);
        let triangle = |vertices| geo::Polygon::new(geo::LineString::from_iter(vertices), vec![]);
        assert!(
            reader
                .has_street_or_address(&triangle([(-80.0, 42.0), (-78.0, 43.0), (-80.0, 44.0)]))
                .expect("read county")
        );
        assert!(
            !reader
                .has_street_or_address(&triangle([(-80.0, 42.0), (-78.8, 42.0), (-80.0, 43.5)]))
                .expect("read county")
        );
    }

    #[test]
    fn indexes_and_queries_address_points() {
        let mut records = vec![address(-79.0, 43.0, 7)];
        for id in 8..1_008 {
            records.push(address(
                -79.0,
                43.0 + ((id * 37) % 100) as f64 * 0.000001,
                id,
            ));
        }
        let (_root, reader, commit) = build(&records);
        assert_eq!(commit.point_count, 1_001);
        assert_eq!(commit.block_count, 1_001_u64.div_ceil(BLOCK_RECORDS));

        let hits = reader
            .point_candidates(-79.0, 43.0, Layer::Address, 5.0, 1)
            .expect("hits");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].record_id, 0);

        let all = reader
            .point_candidates(-79.0, 43.0, Layer::Address, 100.0, 0)
            .expect("all");
        let limited = reader
            .point_candidates(-79.0, 43.0, Layer::Address, 100.0, 5)
            .expect("limited");
        assert_eq!(all.len(), 1_001);
        assert_eq!(
            limited.iter().map(|hit| hit.record_id).collect::<Vec<_>>(),
            all.iter()
                .take(5)
                .map(|hit| hit.record_id)
                .collect::<Vec<_>>(),
        );
        assert!(
            reader
                .point_candidates(-79.0, 43.0, Layer::Postcode, 100.0, 0)
                .expect("other layer")
                .is_empty()
        );
    }

    fn scattered(count: usize) -> Vec<[f64; 2]> {
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % 1_000_000) as f64 / 1_000_000.0 - 0.5
        };
        (0..count)
            .map(|index| {
                let spread = if index % 3 == 0 { 0.6 } else { 0.05 };
                [-79.4 + next() * spread, 43.7 + next() * spread]
            })
            .collect()
    }

    #[test]
    fn early_stopping_scan_matches_the_full_scan() {
        let points = scattered(5_000);
        let records = points
            .iter()
            .enumerate()
            .flat_map(|(index, [lon, lat])| {
                [
                    Record::Postcode(PostcodeRecord {
                        postcode: format!("P{index}"),
                        country: None,
                        geometry: point_geometry(*lon, *lat),
                        source: DerivedSourceProvenance::osm_address_records(1),
                    }),
                    address(*lon, *lat, index as i64),
                ]
            })
            .collect::<Vec<_>>();
        let (_root, reader, _) = build(&records);
        let distances =
            |hits: &[PointCandidate]| hits.iter().map(|hit| hit.distance_m).collect::<Vec<_>>();
        for (lon, lat) in [(-79.4, 43.7), (-79.6, 43.9), (-79.1, 43.5), (-78.0, 43.0)] {
            for limit in [1, 16, 100] {
                let early = reader
                    .context_candidates(lon, lat, 50_000.0, limit)
                    .expect("early");
                let mut full = reader
                    .context_candidates(lon, lat, 50_000.0, 0)
                    .expect("full");
                full.truncate(limit);
                assert_eq!(
                    distances(&early),
                    distances(&full),
                    "{lon},{lat} limit {limit}"
                );

                let early = reader
                    .point_candidates(lon, lat, Layer::Address, 50_000.0, limit)
                    .expect("early");
                let mut full = reader
                    .point_candidates(lon, lat, Layer::Address, 50_000.0, 0)
                    .expect("full");
                full.truncate(limit);
                assert_eq!(
                    distances(&early),
                    distances(&full),
                    "{lon},{lat} limit {limit}"
                );
            }
        }
    }

    #[test]
    fn finds_points_across_the_antimeridian() {
        let (_root, reader, _) =
            build(&[address(179.99995, -44.0, 1), address(-179.99995, -44.0, 2)]);
        let hits = reader
            .point_candidates(-179.99999, -44.0, Layer::Address, 50.0, 0)
            .expect("hits");
        assert_eq!(
            hits.iter().map(|hit| hit.record_id).collect::<Vec<_>>(),
            vec![1, 0]
        );
    }

    #[test]
    fn indexes_context_points_apart_from_addresses() {
        let (_root, reader, commit) = build(&[
            address(-79.4, 43.6, 1),
            Record::Postcode(PostcodeRecord {
                postcode: "M5V".to_string(),
                country: None,
                geometry: point_geometry(-79.4, 43.6),
                source: DerivedSourceProvenance::osm_address_records(1),
            }),
        ]);
        assert_eq!(commit.context_point_count, 1);
        let hits = reader
            .context_candidates(-79.39, 43.6, 5_000.0, 5)
            .expect("hits");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].record_id, 1);
        assert_eq!(hits[0].layer, Layer::Postcode);
    }

    #[test]
    fn indexes_line_segments_with_fraction() {
        let street = |object_id: i64, lon: f64| {
            Record::Street(StreetRecord {
                other_ways: Default::default(),
                language_names: Vec::new(),
                road_class: crate::record::RoadClass::Residential,
                alt_names: Vec::new(),
                locality: None,
                name: "King Street".to_string(),
                geometry: Geometry::new(GeometryValue::LineString {
                    coordinates: vec![
                        vec![lon, 43.0].into(),
                        vec![lon, 43.0005].into(),
                        vec![lon, 43.001].into(),
                    ],
                }),
                representative_point: [lon, 43.0005],
                source: SourceProvenance::osm(ObjectType::Way, object_id),
            })
        };
        let (_root, reader, commit) = build(&[street(1, -79.0), street(2, -78.99)]);
        assert_eq!(commit.line_count, 2);
        let hits = reader
            .segment_candidates(-79.00001, 43.00075, Layer::Street, 5.0, 1)
            .expect("hits");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].record_id, 0);
        assert!(
            (hits[0].fraction - 0.75).abs() < 0.01,
            "{}",
            hits[0].fraction
        );
        assert!(
            reader
                .point_candidates(-79.0, 43.0005, Layer::Street, 5.0, 1)
                .expect("lines are not points")
                .is_empty()
        );
        assert!(
            reader
                .segment_candidates(-79.00001, 43.00075, Layer::Interpolation, 5.0, 1)
                .expect("other layer")
                .is_empty()
        );
    }

    #[test]
    fn measures_a_street_of_several_ways_end_to_end() {
        let part = |lon: f64| vec![vec![lon, 43.0].into(), vec![lon, 43.001].into()];
        let street = Record::Street(StreetRecord {
            other_ways: Default::default(),
            language_names: Vec::new(),
            road_class: crate::record::RoadClass::Residential,
            alt_names: Vec::new(),
            locality: None,
            name: "King Street".to_string(),
            geometry: Geometry::new(GeometryValue::MultiLineString {
                coordinates: vec![part(-79.0), part(-78.99)],
            }),
            representative_point: [-79.0, 43.0005],
            source: SourceProvenance::osm(ObjectType::Way, 1),
        });
        let (_root, reader, commit) = build(&[street]);
        assert_eq!(commit.line_count, 1);
        let hits = reader
            .segment_candidates(-78.99001, 43.0005, Layer::Street, 5.0, 1)
            .expect("hits");
        assert_eq!(hits.len(), 1, "the second way is found");
        assert!(
            (hits[0].fraction - 0.75).abs() < 0.01,
            "{}",
            hits[0].fraction
        );
        let [lon, lat] = reader
            .point_along_line(0, 0.25)
            .expect("read")
            .expect("a line");
        assert!((lon + 79.0).abs() < 1e-9 && (lat - 43.0005).abs() < 1e-6);
    }

    fn tree(leaves: &[Leaf], with_ids: bool) -> (TempDir, Tree) {
        let root = TempDir::new("spatial-tree");
        let scratch = Scratch::create(root.join("scratch")).expect("scratch");
        let mut writer = TreeWriter::create(&scratch, "test", with_ids).expect("tree");
        for &(bbox, id) in leaves {
            writer.push(bbox, id).expect("push");
        }
        let path = root.join("pack.ogp");
        let mut pack = container::Writer::create(&path).expect("pack");
        writer.finish(&mut pack, LINES).expect("finish");
        pack.finish().expect("pack finish");
        let tree = Tree::open(&Container::open(&path).expect("open"), LINES).expect("tree");
        (root, tree)
    }

    fn decoded(tree: &Tree) -> Vec<Leaf> {
        (0..tree.count.div_ceil(NODE_SIZE))
            .flat_map(|node| {
                let leaves = tree.leaves(node).expect("node");
                leaves.iter().map(|(_, leaf)| *leaf).collect::<Vec<_>>()
            })
            .collect()
    }

    fn assert_round_trip(leaves: &[Leaf], with_ids: bool) -> (TempDir, Tree) {
        let (root, tree) = tree(leaves, with_ids);
        let expected = leaves
            .iter()
            .enumerate()
            .map(|(item, &(bbox, id))| (bbox, if with_ids { id } else { item as u64 }))
            .collect::<Vec<_>>();
        assert_eq!(tree.count, leaves.len());
        assert_eq!(decoded(&tree), expected);
        for (node, children) in expected.chunks(NODE_SIZE).enumerate() {
            let union = children.iter().map(|(bbox, _)| *bbox).fold(EMPTY, union);
            assert_eq!(tree.bbox(tree.count + node).expect("parent"), union);
        }
        (root, tree)
    }

    fn point(lon: f64, lat: f64) -> BoundingBox {
        let (lon, lat) = (quantize(lon).expect("lon"), quantize(lat).expect("lat"));
        [lon, lat, lon, lat]
    }

    fn spread(count: u64, id: impl Fn(u64) -> u64) -> Vec<Leaf> {
        (0..count)
            .map(|item| {
                let step = item as f64 * 1e-3;
                (point(10.0 + step, 55.0 + step / 2.0), id(item))
            })
            .collect()
    }

    #[test]
    fn an_empty_tree_round_trips() {
        let (_root, tree) = assert_round_trip(&[], true);
        assert!(tree.levels.is_empty());
        assert!(tree.leaves(0).is_err());
        assert_eq!(tree.nearest(10.0, 55.0, 1e9).expect("walk").count(), 0);
        assert!(
            !tree
                .intersects_where([i32::MIN, i32::MIN, i32::MAX, i32::MAX], |_| Ok(true))
                .expect("walk")
        );
    }

    #[test]
    fn a_single_leaf_round_trips() {
        let (_root, tree) = assert_round_trip(&[(point(10.0, 55.0), 7)], true);
        let found = tree
            .nearest(10.0, 55.0, 10.0)
            .expect("walk")
            .collect::<Result<Vec<_>>>()
            .expect("found");
        assert_eq!(found, vec![(7, 0.0)]);
        assert_round_trip(&[(point(10.0, 55.0), 7)], false);
    }

    #[test]
    fn point_leaves_round_trip_with_narrow_and_wide_ids() {
        assert_round_trip(&spread(100, |item| 1_000 + item * 3), true);
        assert_round_trip(
            &spread(100, |item| u64::from(u32::MAX) + item * 1_000),
            true,
        );
        assert_round_trip(
            &spread(40, |item| if item % 2 == 0 { 0 } else { u64::MAX - item }),
            true,
        );
        assert_round_trip(&spread(33, |item| item), false);
    }

    #[test]
    fn mixed_boxes_round_trip() {
        let leaves = (0..50)
            .map(|item| {
                let base = point(10.0 + f64::from(item) * 1e-2, 55.0);
                let bbox = if item % 3 == 0 {
                    base
                } else {
                    [
                        base[0],
                        base[1] - 1_000,
                        base[2] + item * 7_919,
                        base[3] + 1,
                    ]
                };
                (bbox, 500 - u64::try_from(item).expect("item"))
            })
            .collect::<Vec<_>>();
        assert_round_trip(&leaves, true);
    }

    #[test]
    fn empty_leaves_round_trip() {
        let mut leaves = spread(40, |item| item);
        for item in [0, 5, 15, 39] {
            leaves[item].0 = EMPTY;
        }
        for leaf in &mut leaves[16..32] {
            leaf.0 = EMPTY;
        }
        leaves[38].0 = [
            leaves[38].0[0],
            leaves[38].0[1],
            leaves[38].0[2] + 5,
            leaves[38].0[3] + 9,
        ];
        let (_root, tree) = assert_round_trip(&leaves, false);
        assert_eq!(tree.bbox(tree.count + 1).expect("parent"), EMPTY);
        assert_round_trip(&leaves, true);
        assert_round_trip(&[(EMPTY, 3)], true);
    }

    #[test]
    fn boxes_spanning_the_antimeridian_round_trip() {
        let leaves = vec![
            (point(-179.9999999, -89.9), 1),
            (point(179.9999999, 89.9), 2),
            (
                [
                    point(-180.0, -90.0)[0],
                    point(-180.0, -90.0)[1],
                    point(180.0, 90.0)[2],
                    point(180.0, 90.0)[3],
                ],
                3,
            ),
            (point(179.5, 0.0), u64::MAX),
        ];
        let (_root, tree) = assert_round_trip(&leaves, true);
        let found = tree
            .nearest(179.9, 0.0, 200_000.0)
            .expect("walk")
            .map(|found| found.expect("found").0)
            .collect::<Vec<_>>();
        assert_eq!(found, vec![3, u64::MAX]);
    }

    #[test]
    fn nearest_visits_leaves_by_distance() {
        let leaves = spread(300, |item| item * 11);
        let (_root, tree) = assert_round_trip(&leaves, true);
        let found = tree
            .nearest(10.15, 55.075, 5_000.0)
            .expect("walk")
            .collect::<Result<Vec<_>>>()
            .expect("found");
        let mut expected = leaves
            .iter()
            .enumerate()
            .map(|(item, (bbox, id))| (lower_bound_m(bbox, 10.15, 55.075), item, *id))
            .filter(|(distance_m, _, _)| *distance_m <= 5_000.0)
            .collect::<Vec<_>>();
        expected.sort_by(|left, right| left.0.total_cmp(&right.0).then(left.1.cmp(&right.1)));
        assert_eq!(
            found,
            expected
                .iter()
                .map(|&(distance_m, _, id)| (id, distance_m))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_damaged_tree_is_an_error() {
        let (root, tree) = tree(&spread(40, |item| item), true);
        let bytes = tree.bytes.to_vec();
        let open = |bytes: &[u8]| {
            let path = root.join("damaged.ogp");
            let mut pack = container::Writer::create(&path).expect("pack");
            pack.add(LINES, SPATIAL_VERSION, bytes).expect("add");
            pack.finish().expect("pack finish");
            let tree = Tree::open(&Container::open(&path).expect("open"), LINES)?;
            (0..3).try_for_each(|node| tree.leaves(node).map(drop))
        };
        assert!(open(&bytes).is_ok());
        assert!(open(&bytes[..9]).is_err());
        assert!(open(&bytes[..tree.data_start - 1]).is_err());
        assert!(open(&bytes[..tree.data_start + 3]).is_err());
        let mut far = bytes.clone();
        far[tree.directory_start + 4..tree.directory_start + 8]
            .copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(open(&far).is_err());
        let mut wide = bytes.clone();
        wide[tree.data_start + 1] = 200;
        assert!(open(&wide).is_err());
        let mut huge = bytes;
        huge[..8].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(open(&huge).is_err());
    }
}
