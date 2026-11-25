use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use super::{checksum, Error, Kind, Result};

pub struct DirectoryLock {
    _file: File,
}

impl DirectoryLock {
    pub fn acquire(directory: &Path) -> Result<Self> {
        Self::acquire_path(&directory.join("writer.lock"))
    }

    pub fn acquire_path(path: &Path) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(|err| Error::io(format!("open {}", path.display()), err))?;
        match file.try_lock() {
            Ok(()) => Ok(Self { _file: file }),
            Err(TryLockError::WouldBlock) => Err(Error::new(
                Kind::Busy,
                format!("another process holds {}", path.display()),
            )),
            Err(TryLockError::Error(err)) => {
                Err(Error::io(format!("lock {}", path.display()), err))
            }
        }
    }
}

pub fn sync_directory(directory: &Path) -> Result<()> {
    let file = File::open(directory)
        .map_err(|err| Error::io(format!("open directory {}", directory.display()), err))?;
    file.sync_all()
        .map_err(|err| Error::io(format!("sync directory {}", directory.display()), err))
}

pub fn ensure_child_directory(parent: &Path, name: &str) -> Result<PathBuf> {
    let path = parent.join(name);
    match fs::create_dir(&path) {
        Ok(()) => sync_directory(parent)?,
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            let metadata =
                fs::symlink_metadata(&path).map_err(|e| Error::io("inspect child directory", e))?;
            if !metadata.is_dir() {
                return Err(Error::invalid(format!(
                    "{} is not a directory",
                    path.display()
                )));
            }
        }
        Err(err) => {
            return Err(Error::io(
                format!("create directory {}", path.display()),
                err,
            ))
        }
    }
    Ok(path)
}

pub fn create_log(root: &Path, name: &str, header: &[u8]) -> Result<File> {
    let path = root.join(name);
    match OpenOptions::new().read(true).write(true).open(&path) {
        Ok(file) => return Ok(file),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (),
        Err(err) => return Err(Error::io(format!("open {}", path.display()), err)),
    }
    atomic_replace(root, name, header)?;
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .map_err(|err| Error::io(format!("open {}", path.display()), err))
}

pub fn atomic_replace(parent: &Path, name: &str, payload: &[u8]) -> Result<()> {
    let stage = parent.join(format!(".{name}.pending"));
    let final_path = parent.join(name);
    match fs::remove_file(&stage) {
        Ok(()) => (),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (),
        Err(err) => return Err(Error::io("remove stale staging file", err)),
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&stage)
        .map_err(|err| Error::io(format!("create {}", stage.display()), err))?;
    file.write_all(payload)
        .map_err(|err| Error::io(format!("write {}", stage.display()), err))?;
    file.sync_all()
        .map_err(|err| Error::io(format!("sync {}", stage.display()), err))?;
    drop(file);
    fs::rename(&stage, &final_path)
        .map_err(|err| Error::io(format!("publish {}", final_path.display()), err))?;
    sync_directory(parent)
}

pub fn read_checked(path: &Path, limit: usize) -> Result<Vec<u8>> {
    let file =
        File::open(path).map_err(|err| Error::io(format!("open {}", path.display()), err))?;
    let len = file
        .metadata()
        .map_err(|err| Error::io("read file metadata", err))?
        .len();
    if len > limit as u64 || len < 4 {
        return Err(Error::corrupt(format!(
            "{} length {len} outside checked file bounds",
            path.display()
        )));
    }
    let mut bytes = Vec::new();
    file.take(len + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| Error::io(format!("read {}", path.display()), err))?;
    if bytes.len() as u64 != len {
        return Err(Error::corrupt(format!(
            "{} changed size while being read",
            path.display()
        )));
    }
    let mut expected = [0; 4];
    expected.copy_from_slice(&bytes[bytes.len() - 4..]);
    bytes.truncate(bytes.len() - 4);
    if checksum(&bytes) != u32::from_le_bytes(expected) {
        return Err(Error::corrupt(format!(
            "{} checksum mismatch",
            path.display()
        )));
    }
    Ok(bytes)
}
