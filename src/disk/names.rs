use std::fs;
use std::path::{Path, PathBuf};

use super::{Error, Result};

pub const MAX_LABEL: usize = 64;

pub fn label(value: &str) -> Result<()> {
    if value.is_empty() || value.len() > MAX_LABEL {
        return Err(Error::invalid("labels must contain 1 to 64 characters"));
    }
    let allowed = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
    if !value.bytes().all(allowed) {
        return Err(Error::invalid(
            "labels accept only ASCII letters, digits, '-' and '_'",
        ));
    }
    Ok(())
}

pub fn validate_root(path: &Path) -> Result<PathBuf> {
    fs::create_dir_all(path).map_err(|err| Error::io("create database directory", err))?;
    path.canonicalize()
        .map_err(|err| Error::io("resolve database directory", err))
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct SegmentFile {
    pub generation: u64,
    pub level: u8,
}

pub fn segment_file(id: SegmentFile) -> String {
    format!("L{}-{:020}.sst", id.level, id.generation)
}

impl SegmentFile {
    pub fn parse(name: &str) -> Option<Self> {
        if name.len() != 27 || !name.is_ascii() || !name.ends_with(".sst") {
            return None;
        }
        if !name.starts_with("L0-") && !name.starts_with("L1-") {
            return None;
        }
        let id = Self {
            generation: name[3..23].parse().ok()?,
            level: name.as_bytes()[1] - b'0',
        };
        (id.generation > 0 && segment_file(id) == name).then_some(id)
    }
}
