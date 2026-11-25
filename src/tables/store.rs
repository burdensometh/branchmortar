use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::disk::{
    ensure_child_directory, segment_file, sync_directory, Error, Kind, Result, SegmentFile,
};
use crate::graph::{Revision, View};

use super::manifest::MAX_SEGMENTS;
use super::{segments, History, Manifest, Row};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FilePhase {
    TableSynced,
    ManifestSynced,
}

#[derive(Debug)]
pub struct Artifact {
    pub name: String,
    pub bytes: u64,
    pub file: SegmentFile,
    pub active: bool,
}

#[derive(Debug)]
pub struct StoreCheck {
    pub generation: u64,
    pub through: Revision,
    pub tables: usize,
    pub rows: usize,
    pub bytes: u64,
}

pub struct Store {
    root: PathBuf,
    tables: PathBuf,
    manifest: Manifest,
}

impl Store {
    pub fn open(root: &Path) -> Result<(Self, History)> {
        let manifest = Manifest::open(root)?;
        let tables = ensure_child_directory(root, "tables")?;
        let mut history = History::new();
        for meta in &manifest.segments {
            for row in segments::read(&tables, meta)? {
                history.insert(row, false)?;
            }
        }
        Ok((
            Self {
                root: root.to_path_buf(),
                tables,
                manifest,
            },
            history,
        ))
    }

    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    pub fn flush(
        &mut self,
        through: Revision,
        history: &mut History,
        phase: impl Fn(FilePhase),
    ) -> Result<bool> {
        if through < self.manifest.through {
            return Err(Error::corrupt(
                "flush attempted below the persisted watermark",
            ));
        }
        if through == self.manifest.through {
            return Ok(false);
        }
        if !history.pending().is_empty() && self.manifest.segments.len() == MAX_SEGMENTS {
            return Err(Error::limit("active L0 is full; compact before flushing"));
        }
        let mut new_manifest = self.manifest.clone();
        new_manifest.generation = self.manifest.next_generation()?;
        new_manifest.through = through;
        if !history.pending().is_empty() {
            let mut rows = history.pending().to_vec();
            rows.sort_unstable_by(|left, right| left.order().cmp(&right.order()));
            new_manifest
                .segments
                .push(self.write_table(new_manifest.generation, 0, &rows)?);
            phase(FilePhase::TableSynced);
        }
        new_manifest.publish(&self.root)?;
        phase(FilePhase::ManifestSynced);
        self.manifest = new_manifest;
        history.clear_pending();
        Ok(true)
    }

    pub fn compact(
        &mut self,
        through: Revision,
        history: &mut History,
        roots: &BTreeSet<View>,
        phase: impl Fn(FilePhase),
    ) -> Result<usize> {
        if through < self.manifest.through {
            return Err(Error::corrupt(
                "compaction attempted below the persisted watermark",
            ));
        }
        let rows = history.rows_for_roots(roots);
        let discarded = history.row_count() - rows.len();
        let mut new_manifest = Manifest {
            generation: self.manifest.next_generation()?,
            through,
            segments: Vec::new(),
        };
        let mut compacted = History::new();
        if !rows.is_empty() {
            new_manifest
                .segments
                .push(self.write_table(new_manifest.generation, 1, &rows)?);
            phase(FilePhase::TableSynced);
            for row in rows {
                compacted.insert(row, false)?;
            }
        }
        new_manifest.publish(&self.root)?;
        phase(FilePhase::ManifestSynced);
        self.manifest = new_manifest;
        *history = compacted;
        Ok(discarded)
    }

    fn write_table(&self, generation: u64, level: u8, rows: &[Row]) -> Result<super::SegmentMeta> {
        segments::write(&self.tables, SegmentFile { generation, level }, rows)
    }

    pub fn artifacts(&self) -> Result<Vec<Artifact>> {
        let mut artifacts = Vec::new();
        let active = self.manifest.active();
        for entry in
            fs::read_dir(&self.tables).map_err(|err| Error::io("read tables directory", err))?
        {
            let entry = entry.map_err(|err| Error::io("read table directory entry", err))?;
            let Some(name) = entry.file_name().into_string().ok() else {
                continue;
            };
            let Some(file) = SegmentFile::parse(&name) else {
                continue;
            };
            let metadata = entry
                .metadata()
                .map_err(|err| Error::io("read table metadata", err))?;
            if !metadata.is_file() {
                if active.contains(&file) {
                    return Err(Error::new(
                        Kind::Corrupt,
                        format!("table {name} is not a file"),
                    ));
                }
                continue;
            }
            artifacts.push(Artifact {
                name,
                bytes: metadata.len(),
                file,
                active: active.contains(&file),
            });
        }
        artifacts.sort_unstable_by_key(|artifact| artifact.file);
        Ok(artifacts)
    }

    pub fn cleanup(&self) -> Result<Vec<Artifact>> {
        let retired: Vec<_> = self
            .artifacts()?
            .into_iter()
            .filter(|file| !file.active)
            .collect();
        let mut removed = Vec::with_capacity(retired.len());
        for file in retired {
            let path = self.tables.join(segment_file(file.file));
            fs::remove_file(&path)
                .map_err(|err| Error::io(format!("remove {}", path.display()), err))?;
            removed.push(file);
        }
        if !removed.is_empty() {
            sync_directory(&self.tables)?;
        }
        Ok(removed)
    }

    pub fn check(&self) -> Result<StoreCheck> {
        if Manifest::open(&self.root)? != self.manifest {
            return Err(Error::corrupt(
                "disk manifest differs from the active catalog",
            ));
        }
        let mut result = StoreCheck {
            generation: self.manifest.generation,
            through: self.manifest.through,
            tables: self.manifest.segments.len(),
            rows: 0,
            bytes: 0,
        };
        for segment in &self.manifest.segments {
            let rows = segments::read(&self.tables, segment)?;
            result.rows += rows.len();
            result.bytes += segment.bytes;
        }
        Ok(result)
    }
}
