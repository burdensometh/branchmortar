use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use crate::disk::{checksum, label, Decoder, Error, Result};
use crate::graph::{View, MAX_DEPTH};
use crate::tables::{Cell, MAX_KEY, MAX_VALUE};

pub(crate) const MAGIC: &[u8] = b"BMARC001";
pub const MAX_FRAME: usize = MAX_KEY + MAX_VALUE + 64;

/// Counters recorded in the archive trailer. They are also used to recognise a
/// re-import of the same archive so that a retried import returns the snapshot
/// produced by the first successful run instead of creating a duplicate.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ArchiveSummary {
    pub rows: u64,
    pub deleted: u64,
    pub payload: u64,
    pub digest: u32,
}

impl ArchiveSummary {
    pub fn start() -> Self {
        Self::default()
    }

    pub fn account(&mut self, row: &ArchiveRow, crc: u32) -> Result<()> {
        self.rows = self
            .rows
            .checked_add(1)
            .ok_or_else(|| Error::limit("archive row count overflows"))?;
        match &row.cell {
            Cell::Deleted { .. } => self.deleted += 1,
            Cell::Value { bytes, .. } => {
                self.payload = self
                    .payload
                    .checked_add(bytes.len() as u64)
                    .ok_or_else(|| Error::limit("archive payload count overflows"))?;
            }
            Cell::Missing => return Err(Error::corrupt("archive row contains unrecorded absence")),
        }
        let mut link = [0; 8];
        link[..4].copy_from_slice(&self.digest.to_le_bytes());
        link[4..].copy_from_slice(&crc.to_le_bytes());
        self.digest = checksum(&link);
        Ok(())
    }

    pub fn trailer(&self) -> Vec<u8> {
        let mut encoder = crate::disk::Encoder::new();
        encoder.u64(self.rows);
        encoder.u64(self.deleted);
        encoder.u64(self.payload);
        encoder.u32(self.digest);
        encoder.finish()
    }
}

/// One visible key of a sealed view as stored in an archive.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArchiveRow {
    pub key: Vec<u8>,
    pub cell: Cell,
}

impl ArchiveRow {
    pub fn encode(&self) -> Result<Vec<u8>> {
        let mut encoder = crate::disk::Encoder::new();
        encoder.bytes(&self.key)?;
        self.cell.encode(&mut encoder)?;
        Ok(encoder.finish())
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let mut decoder = Decoder::new(bytes);
        let key = decoder.bytes(MAX_KEY)?.to_vec();
        let cell = Cell::decode(&mut decoder)?;
        decoder.finish()?;
        Ok(Self { key, cell })
    }

    pub fn validate(&self, view: &View, previous: Option<&[u8]>) -> Result<()> {
        if self.key.is_empty() || previous.is_some_and(|previous| previous >= self.key.as_slice()) {
            return Err(Error::corrupt(
                "archive keys are empty, duplicated or out of order",
            ));
        }
        let stamp = self
            .cell
            .stamp()
            .ok_or_else(|| Error::corrupt("archive row lacks a stored version"))?;
        if !view
            .layers()
            .iter()
            .any(|layer| layer.branch == stamp.branch && stamp.revision <= layer.through)
        {
            return Err(Error::corrupt(
                "archive row version is outside the sealed view",
            ));
        }
        Ok(())
    }
}

/// Header plus trailer information recovered from an archive.
#[derive(Debug)]
pub struct ArchiveScan {
    pub name: String,
    pub view: View,
    pub summary: ArchiveSummary,
}

pub fn check_archive(path: &Path) -> Result<ArchiveScan> {
    walk_archive(path, &mut |_| Ok(()))
}

/// Fully validates an archive, handing each row to `sink` after its frame
/// bounds, checksum, ordering and version origin have been verified. Nothing is
/// returned as complete until the trailer matches every preceding row and the
/// file ends exactly there, so a damaged tail can never look like a short but
/// valid snapshot.
pub fn walk_archive(
    path: &Path,
    sink: &mut dyn FnMut(&ArchiveRow) -> Result<()>,
) -> Result<ArchiveScan> {
    let file = File::open(path).map_err(|err| Error::io("open snapshot archive", err))?;
    let mut reader = BufReader::new(file);
    let mut file_id = [0; 8];
    reader
        .read_exact(&mut file_id)
        .map_err(|err| Error::io("read archive magic", err))?;
    if file_id.as_slice() != MAGIC {
        return Err(Error::corrupt("unknown snapshot archive format"));
    }
    let mut frames = ArchiveReader {
        reader,
        offset: MAGIC.len() as u64,
    };
    let (tag, header, _) = frames.next()?;
    if tag != b'H' {
        return Err(Error::corrupt("snapshot archive starts without a header"));
    }
    let mut decoder = Decoder::new(&header);
    let name = decoder.string(64)?;
    label(&name).map_err(|err| Error::corrupt(err.to_string()))?;
    let view = View::decode(&mut decoder)?;
    if view.layers().len() > MAX_DEPTH {
        return Err(Error::corrupt("archive view exceeds the maximum depth"));
    }
    decoder.finish()?;
    let mut summary = ArchiveSummary::start();
    let mut previous: Option<Vec<u8>> = None;
    loop {
        let offset = frames.offset;
        let (tag, body, crc) = frames.next()?;
        match tag {
            b'R' => {
                let row = ArchiveRow::decode(&body)
                    .map_err(|err| err.with_context(format!("row at {offset}")))?;
                row.validate(&view, previous.as_deref())
                    .map_err(|err| err.with_context(format!("row at {offset}")))?;
                summary.account(&row, crc)?;
                sink(&row)?;
                previous = Some(row.key);
            }
            b'T' => {
                if body != summary.trailer() {
                    return Err(Error::corrupt(
                        "snapshot archive trailer does not match preceding rows",
                    ));
                }
                let mut extra = [0];
                if frames
                    .reader
                    .read(&mut extra)
                    .map_err(|err| Error::io("check archive EOF", err))?
                    != 0
                {
                    return Err(Error::corrupt("unexpected data after snapshot trailer"));
                }
                return Ok(ArchiveScan {
                    name,
                    view,
                    summary,
                });
            }
            _ => {
                return Err(Error::corrupt(format!(
                    "unexpected archive tag at {offset}"
                )))
            }
        }
    }
}

/// Reads and validates an archive, returning every row in key order.
pub fn read_archive(path: &Path) -> Result<(ArchiveScan, Vec<ArchiveRow>)> {
    let mut rows = Vec::new();
    let scan = walk_archive(path, &mut |row| {
        rows.push(row.clone());
        Ok(())
    })?;
    Ok((scan, rows))
}

pub(crate) struct ArchiveReader<R> {
    pub reader: R,
    pub offset: u64,
}

impl<R: Read> ArchiveReader<R> {
    pub fn next(&mut self) -> Result<(u8, Vec<u8>, u32)> {
        let position = self.offset;
        let read = self
            .read_frame()
            .map_err(|err| err.with_context(format!("archive frame at {position}")))?;
        self.offset += read.1.len() as u64 + 9;
        Ok(read)
    }

    fn read_frame(&mut self) -> Result<(u8, Vec<u8>, u32)> {
        let mut raw = [0; 4];
        self.reader
            .read_exact(&mut raw)
            .map_err(|err| Error::io("read archive frame size", err))?;
        let size = u32::from_le_bytes(raw) as usize;
        if size == 0 || size > MAX_FRAME {
            return Err(Error::corrupt("invalid archive frame size"));
        }
        let mut payload = vec![0; size];
        self.reader
            .read_exact(&mut payload)
            .map_err(|err| Error::io("read archive body", err))?;
        self.reader
            .read_exact(&mut raw)
            .map_err(|err| Error::io("read archive frame checksum", err))?;
        let crc = u32::from_le_bytes(raw);
        if crc != checksum(&payload) {
            return Err(Error::corrupt("archive frame checksum mismatch"));
        }
        Ok((payload[0], payload.split_off(1), crc))
    }
}

/// Marker used when an archive row carries no stamp: impossible after
/// validation, but keeps the import path total.
#[allow(dead_code)]
pub(crate) fn row_stamp(row: &ArchiveRow) -> crate::tables::Stamp {
    row.cell
        .stamp()
        .expect("validated archive rows always carry a stamp")
}
