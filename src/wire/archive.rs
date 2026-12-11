use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::disk::{checksum, label, sync_directory, Decoder, Encoder, Error, Kind, Result};
use crate::graph::{Layer, View, MAX_DEPTH, MAX_LAYERS};
use crate::tables::{Cell, Stamp, MAX_KEY, MAX_VALUE};

use super::client::Client;
use super::command::revision;
use super::protocol::{parse_hex, Reply};

const MAGIC: &[u8] = b"BMARC001";
const PAGE: usize = 128;
const MAX_FRAME: usize = MAX_KEY + MAX_VALUE + 64;

#[derive(Debug)]
pub struct ArchiveSummary {
    pub snapshot: String,
    pub head: Layer,
    pub rows: u64,
    pub deleted: u64,
    pub payload: u64,
    pub digest: u32,
}

impl ArchiveSummary {
    fn start(snapshot: String, head: Layer) -> Self {
        Self {
            snapshot,
            head,
            rows: 0,
            deleted: 0,
            payload: 0,
            digest: 0,
        }
    }

    fn account(&mut self, row: &ArchiveRow, crc: u32) -> Result<()> {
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

    fn trailer(&self) -> Vec<u8> {
        let mut encoder = Encoder::new();
        encoder.u64(self.rows);
        encoder.u64(self.deleted);
        encoder.u64(self.payload);
        encoder.u32(self.digest);
        encoder.finish()
    }
}

struct ArchiveRow {
    key: Vec<u8>,
    cell: Cell,
}

impl ArchiveRow {
    fn encode(&self) -> Result<Vec<u8>> {
        let mut encoder = Encoder::new();
        encoder.bytes(&self.key)?;
        self.cell.encode(&mut encoder)?;
        Ok(encoder.finish())
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        let mut decoder = Decoder::new(bytes);
        let key = decoder.bytes(MAX_KEY)?.to_vec();
        let cell = Cell::decode(&mut decoder)?;
        decoder.finish()?;
        Ok(Self { key, cell })
    }

    fn validate(&self, view: &View, previous: Option<&[u8]>) -> Result<()> {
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

pub fn export_snapshot(
    client: &mut Client,
    snapshot: &str,
    destination: &Path,
) -> Result<ArchiveSummary> {
    label(snapshot)?;
    let held = client.request(&format!("HOLD snapshot:{snapshot}"))?;
    let fields = expect_header(&held, "held", 5)?;
    let ticket = revision(fields[2])?;
    let head = Layer {
        branch: revision(fields[3])?,
        through: revision(fields[4])?,
    };
    let exported = export_pinned(client, snapshot, ticket, head, destination);
    let release = client.request(&format!("RELEASE {ticket}"));
    let (summary, stage) = exported?;
    expect_header(&release?, "released", 3)?;
    stage.publish(destination)?;
    Ok(summary)
}

fn export_pinned(
    client: &mut Client,
    name: &str,
    ticket: u64,
    head: Layer,
    destination: &Path,
) -> Result<(ArchiveSummary, Stage)> {
    let view = fetch_view(client, ticket)?;
    if view.head() != head {
        return Err(Error::corrupt("server changed the held archive view"));
    }
    let (stage, file) = Stage::create(destination)?;
    let mut writer = BufWriter::new(file);
    writer
        .write_all(MAGIC)
        .map_err(|err| Error::io("write archive magic", err))?;
    let mut header = Encoder::new();
    header.string(name)?;
    view.encode(&mut header)?;
    save_frame(&mut writer, b'H', &header.finish())?;
    let mut summary = ArchiveSummary::start(name.to_owned(), head);
    let mut previous: Option<Vec<u8>> = None;
    let mut after = "-".to_owned();
    loop {
        let response = client.request(&format!("SCAN pin:{ticket} - - {after} {PAGE} all"))?;
        let columns = expect_header(&response, "scan", 4)?;
        let count = revision(columns[3])?;
        if count != response.rows().len() as u64 || count > PAGE as u64 {
            return Err(Error::corrupt("scan header disagrees with archived rows"));
        }
        for line in response.rows() {
            let row = parse_row(line)?;
            row.validate(&view, previous.as_deref())?;
            let crc = save_frame(&mut writer, b'R', &row.encode()?)?;
            summary.account(&row, crc)?;
            previous = Some(row.key);
        }
        if columns[2] == "-" {
            break;
        }
        let cursor = parse_hex(columns[2], MAX_KEY)?;
        if count == 0 || previous.as_ref() != Some(&cursor) || columns[2] == after {
            return Err(Error::corrupt(
                "archive scan failed to advance from the last key",
            ));
        }
        after = columns[2].to_owned();
    }
    save_frame(&mut writer, b'T', &summary.trailer())?;
    writer
        .flush()
        .map_err(|err| Error::io("flush archive", err))?;
    writer
        .get_ref()
        .sync_all()
        .map_err(|err| Error::io("sync archive", err))?;
    drop(writer);
    Ok((summary, stage))
}

pub fn check_archive(path: &Path) -> Result<ArchiveSummary> {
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
    decoder.finish()?;
    let mut summary = ArchiveSummary::start(name, view.head());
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
                return Ok(summary);
            }
            _ => {
                return Err(Error::corrupt(format!(
                    "unexpected archive tag at {offset}"
                )))
            }
        }
    }
}

fn expect_header<'a>(reply: &'a Reply, command: &str, width: usize) -> Result<Vec<&'a str>> {
    if !reply.is_ok() {
        return Err(Error::new(Kind::Invalid, reply.header()));
    }
    let fields: Vec<_> = reply.header().split('\t').collect();
    if fields.len() != width || fields[1] != command {
        return Err(Error::corrupt(format!(
            "unexpected {command} reply while archiving"
        )));
    }
    Ok(fields)
}

fn fetch_view(client: &mut Client, ticket: u64) -> Result<View> {
    let response = client.request(&format!("VIEW pin:{ticket}"))?;
    let fields = expect_header(&response, "view", 4)?;
    if response.rows().len() > MAX_LAYERS + MAX_DEPTH {
        return Err(Error::corrupt("archive service view exceeds its layer budget"));
    }
    let mut layers = Vec::new();
    let mut starts = Vec::new();
    for line in response.rows() {
        let fields: Vec<_> = line.split('\t').collect();
        match fields.as_slice() {
            ["layer", depth, branch, through] => {
                if revision(depth)? != layers.len() as u64 {
                    return Err(Error::corrupt("view layer reply is out of order"));
                }
                layers.push(crate::graph::Layer {
                    branch: revision(branch)?,
                    through: revision(through)?,
                });
            }
            ["segment", start] => {
                if revision(start)? != starts.len() as u64 {
                    return Err(Error::corrupt("view segment reply is out of order"));
                }
                starts.push(revision(start)? as usize);
            }
            _ => return Err(Error::corrupt("invalid view layer reply")),
        }
    }
    if starts.len() > MAX_DEPTH {
        return Err(Error::corrupt("archive service view exceeds depth"));
    }
    let mut encoded = Encoder::new();
    encoded.count(layers.len())?;
    for layer in &layers {
        encoded.u64(layer.branch);
        encoded.u64(layer.through);
    }
    encoded.count(starts.len())?;
    for start in &starts {
        encoded.count(*start)?;
    }
    let bytes = encoded.finish();
    let view = View::decode(&mut Decoder::new(&bytes))?;
    if view.head().branch != revision(fields[2])? || view.head().through != revision(fields[3])? {
        return Err(Error::corrupt("view header differs from its first layer"));
    }
    Ok(view)
}

fn parse_row(line: &str) -> Result<ArchiveRow> {
    let fields: Vec<_> = line.split('\t').collect();
    let ["row", key, kind, branch, seq, data] = fields.as_slice() else {
        return Err(Error::corrupt("malformed scan row in archive source"));
    };
    let key = parse_hex(key, MAX_KEY)?;
    let stamp = Stamp {
        branch: revision(branch)?,
        revision: revision(seq)?,
    };
    if stamp.revision <= stamp.branch {
        return Err(Error::corrupt("invalid version stamp in archive source"));
    }
    let cell = match (*kind, *data) {
        ("deleted", "-") => Cell::Deleted { stamp },
        ("value", raw) => Cell::Value {
            stamp,
            bytes: parse_hex(raw, MAX_VALUE)?,
        },
        _ => {
            return Err(Error::corrupt(
                "archive source returned an unknown cell state",
            ))
        }
    };
    Ok(ArchiveRow { key, cell })
}

fn save_frame(writer: &mut impl Write, tag: u8, body: &[u8]) -> Result<u32> {
    let mut payload = Vec::with_capacity(body.len() + 1);
    payload.push(tag);
    payload.extend_from_slice(body);
    if payload.len() > MAX_FRAME {
        return Err(Error::limit("archive frame exceeds the row budget"));
    }
    let crc = checksum(&payload);
    writer
        .write_all(&(payload.len() as u32).to_le_bytes())
        .and_then(|()| writer.write_all(&payload))
        .and_then(|()| writer.write_all(&crc.to_le_bytes()))
        .map_err(|err| Error::io("write archive frame", err))?;
    Ok(crc)
}

struct ArchiveReader<R> {
    reader: R,
    offset: u64,
}

impl<R: Read> ArchiveReader<R> {
    fn next(&mut self) -> Result<(u8, Vec<u8>, u32)> {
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

struct Stage {
    path: PathBuf,
    directory: PathBuf,
}

impl Stage {
    fn create(destination: &Path) -> Result<(Self, File)> {
        if destination
            .try_exists()
            .map_err(|err| Error::io("inspect archive destination", err))?
        {
            return Err(Error::new(
                Kind::Exists,
                "snapshot archive destination already exists",
            ));
        }
        if destination.file_name().is_none() {
            return Err(Error::invalid(
                "snapshot archive requires a destination filename",
            ));
        }
        let directory = destination
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        static NEXT: AtomicU64 = AtomicU64::new(0);
        for _ in 0..32 {
            let number = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = directory.join(format!(
                ".branchmortar-export-{}-{number}",
                std::process::id()
            ));
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
            {
                Ok(file) => {
                    return Ok((
                        Self {
                            path,
                            directory: directory.to_owned(),
                        },
                        file,
                    ))
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(Error::io("create staging archive", err)),
            }
        }
        Err(Error::new(
            Kind::Busy,
            "could not reserve an archive staging name",
        ))
    }

    fn publish(self, destination: &Path) -> Result<()> {
        fs::hard_link(&self.path, destination)
            .map_err(|err| Error::io("publish completed snapshot archive", err))?;
        fs::remove_file(&self.path).map_err(|err| Error::io("unlink staging archive", err))?;
        sync_directory(&self.directory)
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}
