use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::archive::{ArchiveRow, ArchiveScan, ArchiveSummary, MAGIC, MAX_FRAME};
use crate::disk::{checksum, label, sync_directory, Encoder, Error, Kind, Result};
use crate::graph::{Layer, View, MAX_DEPTH};
use crate::tables::{Cell, Stamp, MAX_KEY, MAX_VALUE};

use super::client::Client;
use super::command::revision;
use super::protocol::{parse_hex, Reply};

const PAGE: usize = 128;

pub use crate::archive::check_archive;

pub fn export_snapshot(
    client: &mut Client,
    snapshot: &str,
    destination: &Path,
) -> Result<ArchiveScan> {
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
    let (scan, stage) = exported?;
    expect_header(&release?, "released", 3)?;
    stage.publish(destination)?;
    Ok(scan)
}

fn export_pinned(
    client: &mut Client,
    name: &str,
    ticket: u64,
    head: Layer,
    destination: &Path,
) -> Result<(ArchiveScan, Stage)> {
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
    let mut summary = ArchiveSummary::start();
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
    Ok((
        ArchiveScan {
            name: name.to_owned(),
            view,
            summary,
        },
        stage,
    ))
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
    if response.rows().len() > MAX_DEPTH {
        return Err(Error::corrupt("archive service view exceeds depth"));
    }
    let mut encoded = Encoder::new();
    encoded.count(response.rows().len())?;
    for (position, line) in response.rows().iter().enumerate() {
        let fields: Vec<_> = line.split('\t').collect();
        match fields.as_slice() {
            ["layer", depth, branch, through] if revision(depth)? == position as u64 => {
                encoded.u64(revision(branch)?);
                encoded.u64(revision(through)?);
            }
            _ => return Err(Error::corrupt("invalid view layer reply")),
        }
    }
    let bytes = encoded.finish();
    let view = View::decode(&mut crate::disk::Decoder::new(&bytes))?;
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
