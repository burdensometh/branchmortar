use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::disk::{create_log, Error, Result};
use crate::graph::Revision;

use super::{frame, Event};

const NAME: &str = "journal.wal";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WritePhase {
    BeforeAppend,
    AfterSync,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameInfo {
    pub offset: u64,
    pub size: u64,
    pub revision: Revision,
    pub event: &'static str,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Replay {
    pub revision: Revision,
    pub valid_bytes: u64,
    pub torn_bytes: u64,
    pub frames: u64,
}

pub struct Journal {
    file: File,
    path: PathBuf,
    last: Replay,
}

impl Journal {
    pub fn open(
        root: &Path,
        allow_create: bool,
        verify: impl FnOnce(&Replay) -> Result<()>,
        mut accept: impl FnMut(FrameInfo, Event) -> Result<()>,
    ) -> Result<Self> {
        let path = root.join(NAME);
        if !allow_create
            && !path
                .try_exists()
                .map_err(|err| Error::io("inspect WAL path", err))?
        {
            return Err(Error::corrupt("manifest exists without its WAL"));
        }
        let mut file = create_log(root, NAME, frame::MAGIC)?;
        let last = walk(&file, &mut accept)?;
        verify(&last)?;
        if last.torn_bytes != 0 {
            file.set_len(last.valid_bytes)
                .map_err(|err| Error::io("trim torn WAL suffix", err))?;
            file.sync_all()
                .map_err(|err| Error::io("sync trimmed WAL", err))?;
        }
        file.seek(SeekFrom::Start(last.valid_bytes))
            .map_err(|err| Error::io("seek WAL append head", err))?;
        Ok(Self { file, path, last })
    }

    pub fn state(&self) -> Replay {
        self.last
    }

    pub fn next_revision(&self) -> Result<Revision> {
        self.last
            .revision
            .checked_add(1)
            .ok_or_else(|| Error::limit("WAL revision exhausted"))
    }

    pub fn append(
        &mut self,
        event: &Event,
        phase: impl Fn(WritePhase, Revision, &'static str),
    ) -> Result<Revision> {
        let revision = self.next_revision()?;
        let bytes = frame::encode(revision, event)?;
        let new_len = self
            .last
            .valid_bytes
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| Error::limit("WAL file offset overflow"))?;
        phase(WritePhase::BeforeAppend, revision, event.name());
        self.file
            .write_all(&bytes)
            .map_err(|err| Error::io("append WAL event", err))?;
        self.file
            .sync_data()
            .map_err(|err| Error::io("sync WAL event", err))?;
        phase(WritePhase::AfterSync, revision, event.name());
        self.last.revision = revision;
        self.last.valid_bytes = new_len;
        self.last.frames += 1;
        Ok(revision)
    }

    pub fn inspect(&self, mut accept: impl FnMut(FrameInfo) -> Result<()>) -> Result<Replay> {
        self.visit(|info, _| accept(info))
    }

    pub fn visit(&self, mut accept: impl FnMut(FrameInfo, Event) -> Result<()>) -> Result<Replay> {
        let file =
            File::open(&self.path).map_err(|err| Error::io("open WAL for inspection", err))?;
        walk(&file, &mut accept)
    }
}

fn walk(file: &File, accept: &mut impl FnMut(FrameInfo, Event) -> Result<()>) -> Result<Replay> {
    let size = file
        .metadata()
        .map_err(|err| Error::io("read WAL file size", err))?
        .len();
    let header_size = frame::MAGIC.len();
    let mut reader = BufReader::new(file);
    let mut header = vec![0; header_size];
    if size < header_size as u64 {
        return Err(Error::corrupt("truncated WAL header"));
    }
    reader
        .read_exact(&mut header)
        .map_err(|err| Error::io("read WAL header", err))?;
    if header != frame::MAGIC {
        return Err(Error::corrupt("invalid WAL file header"));
    }
    let mut report = Replay {
        valid_bytes: header_size as u64,
        ..Replay::default()
    };
    while report.valid_bytes < size {
        let offset = report.valid_bytes;
        let remaining = size - offset;
        let next = frame::read(&mut reader, remaining)
            .map_err(|err| err.with_context(format!("WAL at offset {offset}")))?;
        let Some(record) = next else {
            report.torn_bytes = remaining;
            break;
        };
        if report.revision.checked_add(1) != Some(record.revision) {
            return Err(Error::corrupt(format!(
                "non-consecutive WAL revision {} at offset {offset}",
                record.revision
            )));
        }
        let info = FrameInfo {
            offset,
            size: record.bytes,
            revision: record.revision,
            event: record.event.name(),
        };
        accept(info, record.event)
            .map_err(|err| err.with_context(format!("WAL revision {}", info.revision)))?;
        report.revision = record.revision;
        report.valid_bytes += record.bytes;
        report.frames += 1;
    }
    Ok(report)
}
