use std::path::Path;

use crate::disk::{
    atomic_replace, checksum, read_checked, segment_file, Decoder, Encoder, Error, Result,
    SegmentFile,
};

use super::{Row, SegmentMeta};

const MAGIC: &[u8] = b"BMSST001";
const MAX_TABLE_BYTES: usize = 128 * 1024 * 1024;
const MAX_ROWS: usize = 524288;

pub fn write(directory: &Path, file: SegmentFile, rows: &[Row]) -> Result<SegmentMeta> {
    if rows.is_empty() {
        return Err(Error::invalid("cannot publish an empty table"));
    }
    if rows.len() > MAX_ROWS {
        return Err(Error::limit("table exceeds 524288 versions"));
    }
    let mut encoder = Encoder::new();
    encoder.raw(MAGIC);
    encoder.u64(file.generation);
    encoder.u8(file.level);
    encoder.count(rows.len())?;
    let mut prepared_bytes = 25usize;
    let mut first = u64::MAX;
    let mut last = 0;
    let mut previous = None;
    for row in rows {
        let order = row.order();
        if previous.is_some_and(|prior| prior >= order) {
            return Err(Error::invalid("table rows must be distinct and sorted"));
        }
        previous = Some(order);
        let value_bytes = row.change.value.as_ref().map_or(0, Vec::len);
        prepared_bytes += 25 + row.change.key.len() + value_bytes;
        if prepared_bytes > MAX_TABLE_BYTES {
            return Err(Error::limit("table exceeds the 128 MiB file budget"));
        }
        row.encode(&mut encoder)?;
        first = first.min(row.stamp.revision);
        last = last.max(row.stamp.revision);
    }
    let mut bytes = encoder.finish();
    let checksum = checksum(&bytes);
    bytes.extend_from_slice(&checksum.to_le_bytes());
    atomic_replace(directory, &segment_file(file), &bytes)?;
    Ok(SegmentMeta {
        file,
        first,
        last,
        rows: rows.len(),
        bytes: bytes.len() as u64,
        checksum,
    })
}

pub fn read(directory: &Path, meta: &SegmentMeta) -> Result<Vec<Row>> {
    let name = segment_file(meta.file);
    let path = directory.join(&name);
    read_inner(&path, meta).map_err(|err| err.with_context(name))
}

fn read_inner(path: &Path, meta: &SegmentMeta) -> Result<Vec<Row>> {
    let bytes = read_checked(path, MAX_TABLE_BYTES)?;
    if bytes.len() as u64 + 4 != meta.bytes || checksum(&bytes) != meta.checksum {
        return Err(Error::corrupt(
            "file does not match the active table descriptor",
        ));
    }
    let mut decoder = Decoder::new(&bytes);
    decoder.expect(MAGIC)?;
    let part = SegmentFile {
        generation: decoder.u64()?,
        level: decoder.u8()?,
    };
    let count = decoder.count(MAX_ROWS)?;
    if part != meta.file || count != meta.rows {
        return Err(Error::corrupt(
            "sorted table header does not match its descriptor",
        ));
    }
    if count > bytes.len() / 22 {
        return Err(Error::corrupt("table row count cannot fit in file"));
    }
    let mut rows: Vec<Row> = Vec::with_capacity(count);
    let mut first = u64::MAX;
    let mut last = 0;
    for index in 0..count {
        let row =
            Row::decode(&mut decoder).map_err(|err| err.with_context(format!("row {index}")))?;
        if rows
            .last()
            .is_some_and(|prior| prior.order() >= row.order())
        {
            return Err(Error::corrupt("table row order is not strictly ascending"));
        }
        first = first.min(row.stamp.revision);
        last = last.max(row.stamp.revision);
        rows.push(row);
    }
    decoder.finish()?;
    if first != meta.first || last != meta.last {
        return Err(Error::corrupt(
            "table row revisions do not match the descriptor",
        ));
    }
    Ok(rows)
}
