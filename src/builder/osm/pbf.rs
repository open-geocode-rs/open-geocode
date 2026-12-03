use std::{
    fs::{self, File},
    io::{self, BufReader, Read, Seek, SeekFrom},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    time::Instant,
};

use crate::error::{Error, Result};
use osmpbf::{Blob, BlobDecode, BlobReader, ByteOffset, PrimitiveBlock};
use rayon::prelude::*;

use crate::builder::progress::{BuildStage, InputCounter, Progress};

const READ_BUFFER_BYTES: usize = 4 << 20;
const BLOBS_PER_THREAD: usize = 4;

pub(crate) fn for_each_block<T, M, S>(
    input: &Path,
    progress: &Progress,
    stage: BuildStage,
    offsets: Option<&[u64]>,
    map: M,
    mut sink: S,
) -> Result<u64>
where
    T: Send,
    M: Fn(u64, PrimitiveBlock) -> Result<T> + Sync,
    S: FnMut(T) -> Result<()>,
{
    let batch_size = rayon::current_num_threads() * BLOBS_PER_THREAD;
    let total = match offsets {
        Some(offsets) => offsets.len() as u64,
        None => input_bytes(input)?,
    };
    progress.start(stage, Some(total))?;
    let file = File::open(input).map_err(|source| Error::IoPath {
        action: "failed to open",
        path: input.to_path_buf(),
        source,
    })?;
    let read_bytes = Arc::new(AtomicU64::new(0));
    let reader = Buffered {
        inner: BufReader::with_capacity(
            READ_BUFFER_BYTES,
            ProgressReader {
                inner: file,
                progress: offsets.is_none().then(|| progress.clone()),
                read_bytes: Arc::clone(&read_bytes),
                read: progress.input(input),
            },
        ),
        position: 0,
    };
    let mut blobs = BlobReader::new_seekable(reader)?;

    std::thread::scope(|scope| -> Result<()> {
        let (sender, receiver) = mpsc::sync_channel::<Result<Vec<Blob>>>(2);
        let progress_for_reader = progress.clone();
        scope.spawn(move || {
            let mut batch = Vec::with_capacity(batch_size);
            let mut next = |index: usize| -> Option<osmpbf::Result<Blob>> {
                match offsets {
                    Some(offsets) => {
                        let offset = *offsets.get(index)?;
                        progress_for_reader.advance(1);
                        Some(blobs.blob_from_offset(ByteOffset(offset)))
                    }
                    None => blobs.next(),
                }
            };
            let mut index = 0;
            loop {
                let blob = next(index);
                index += 1;
                match blob {
                    Some(Ok(blob)) => {
                        batch.push(blob);
                        if batch.len() == batch_size
                            && sender.send(Ok(std::mem::take(&mut batch))).is_err()
                        {
                            return;
                        }
                    }
                    Some(Err(error)) => {
                        let _ = sender.send(Err(Error::from(error)));
                        return;
                    }
                    None => {
                        if !batch.is_empty() {
                            let _ = sender.send(Ok(batch));
                        }
                        return;
                    }
                }
            }
        });

        for batch in receiver {
            progress.check()?;
            let outputs = batch?
                .par_iter()
                .map(|blob| {
                    let offset = blob.offset().map_or(0, |offset| offset.0);
                    match blob.decode()? {
                        BlobDecode::OsmData(block) => map(offset, block).map(Some),
                        BlobDecode::OsmHeader(_) | BlobDecode::Unknown(_) => Ok(None),
                    }
                })
                .collect::<Vec<Result<Option<T>>>>();
            for output in outputs {
                if let Some(output) = output? {
                    sink(output)?;
                }
            }
        }
        Ok(())
    })?;
    progress.finish(stage);
    Ok(read_bytes.load(Ordering::Relaxed))
}

pub fn replication_timestamp(input: &Path) -> Result<Option<i64>> {
    let file = File::open(input).map_err(|source| Error::IoPath {
        action: "failed to open",
        path: input.to_path_buf(),
        source,
    })?;
    let mut blobs = BlobReader::new(BufReader::new(file));
    let Some(blob) = blobs.next() else {
        return Ok(None);
    };
    let blob = blob?;
    match blob.decode()? {
        BlobDecode::OsmHeader(header) => Ok(header.osmosis_replication_timestamp()),
        BlobDecode::OsmData(_) | BlobDecode::Unknown(_) => Ok(None),
    }
}

pub(crate) fn header_bbox(input: &Path) -> Result<Option<[f64; 4]>> {
    let file = File::open(input).map_err(|source| Error::IoPath {
        action: "failed to open",
        path: input.to_path_buf(),
        source,
    })?;
    let mut blobs = BlobReader::new(BufReader::new(file));
    let Some(blob) = blobs.next() else {
        return Ok(None);
    };
    match blob?.decode()? {
        BlobDecode::OsmHeader(header) => Ok(header.bbox().map(|bbox| {
            [
                bbox.left,
                bbox.bottom.min(bbox.top),
                bbox.right,
                bbox.bottom.max(bbox.top),
            ]
        })),
        BlobDecode::OsmData(_) | BlobDecode::Unknown(_) => Ok(None),
    }
}

pub(super) fn overture_bounds(input: &Path) -> Result<Vec<[f64; 4]>> {
    let [west, south, east, north] = header_bbox(input)?.ok_or_else(|| {
        Error::BadInput(format!(
            "--overture needs a bounding box in the OSM header of {}",
            input.display()
        ))
    })?;
    if ![-180.0..=180.0, -90.0..=90.0, -180.0..=180.0, -90.0..=90.0]
        .into_iter()
        .zip([west, south, east, north])
        .all(|(range, value)| range.contains(&value))
    {
        return Err(Error::BadInput(format!(
            "{} has an invalid bounding box",
            input.display()
        )));
    }
    if west <= east {
        Ok(vec![[west, south, east, north]])
    } else {
        Ok(vec![
            [west, south, 180.0, north],
            [-180.0, south, east, north],
        ])
    }
}

pub(crate) fn input_bytes(input: &Path) -> Result<u64> {
    Ok(fs::metadata(input)?.len())
}

struct Buffered<R> {
    inner: BufReader<R>,
    position: u64,
}

impl<R: Read> Read for Buffered<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buffer)?;
        self.position += read as u64;
        Ok(read)
    }
}

impl<R: Seek> Seek for Buffered<R> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        let out_of_range = || io::Error::other("seek offset out of range");
        let delta = match position {
            SeekFrom::Start(target) => i64::try_from(target)
                .ok()
                .zip(i64::try_from(self.position).ok())
                .map(|(target, current)| target - current)
                .ok_or_else(out_of_range)?,
            SeekFrom::Current(delta) => delta,
            SeekFrom::End(_) => {
                self.position = self.inner.seek(position)?;
                return Ok(self.position);
            }
        };
        let target = self
            .position
            .checked_add_signed(delta)
            .ok_or_else(out_of_range)?;
        self.inner.seek_relative(delta)?;
        self.position = target;
        Ok(target)
    }
}

struct ProgressReader<R> {
    inner: R,
    progress: Option<Progress>,
    read_bytes: Arc<AtomicU64>,
    read: Arc<InputCounter>,
}

impl<R: Read> Read for ProgressReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let started = Instant::now();
        let bytes_read = self.inner.read(buffer)?;
        self.read_bytes
            .fetch_add(bytes_read as u64, Ordering::Relaxed);
        self.read.add(bytes_read as u64, started.elapsed());
        if let Some(progress) = &self.progress {
            progress.advance(bytes_read as u64);
        }
        Ok(bytes_read)
    }
}

impl<R: Seek> Seek for ProgressReader<R> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.inner.seek(position)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_seek_within_the_buffer_reads_the_file_once() {
        let data = (0..=255u8).cycle().take(10_000).collect::<Vec<_>>();
        let read_bytes = Arc::new(AtomicU64::new(0));
        let mut reader = Buffered {
            inner: BufReader::with_capacity(
                4_096,
                ProgressReader {
                    inner: io::Cursor::new(data.clone()),
                    progress: None,
                    read_bytes: Arc::clone(&read_bytes),
                    read: Arc::default(),
                },
            ),
            position: 0,
        };
        let mut read_at = |offset: u64| {
            assert_eq!(reader.seek(SeekFrom::Start(offset)).expect("seek"), offset);
            let mut byte = [0];
            reader.read_exact(&mut byte).expect("read");
            byte[0]
        };
        for offset in [0, 10, 100, 4_000, 3_000, 9_999] {
            assert_eq!(read_at(offset), data[offset as usize]);
        }
        assert_eq!(read_bytes.load(Ordering::Relaxed), 4_096 + 1);
        assert_eq!(reader.seek(SeekFrom::Current(-1)).expect("seek"), 9_999);
    }

    #[test]
    fn std_bufreader_drops_its_buffer_on_an_absolute_seek() {
        let read_bytes = Arc::new(AtomicU64::new(0));
        let mut reader = BufReader::with_capacity(
            4_096,
            ProgressReader {
                inner: io::Cursor::new(vec![0u8; 10_000]),
                progress: None,
                read_bytes: Arc::clone(&read_bytes),
                read: Arc::default(),
            },
        );
        let mut byte = [0];
        reader.read_exact(&mut byte).expect("read");
        reader.seek(SeekFrom::Start(1)).expect("seek");
        reader.read_exact(&mut byte).expect("read");
        assert_eq!(read_bytes.load(Ordering::Relaxed), 2 * 4_096);
    }
}
