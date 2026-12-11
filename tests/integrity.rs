use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use branchmortar::engine::Options;
use branchmortar::graph::Root;
use branchmortar::tables::Change;
use branchmortar::{Database, Kind};

struct Space(PathBuf);

impl Space {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "bm-corrupt-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn open(&self) -> Database {
        Database::open(&self.0, Options::default()).unwrap()
    }
}

impl Drop for Space {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn branch(input: &str) -> Root {
    Root::Branch(input.to_owned())
}

// Removing an ACTIVE table referenced by the manifest must make open fail
// loudly (Corrupt), not silently lose the forked branch's ancestry.
#[test]
fn missing_active_table_is_detected_on_open() {
    let dir = Space::new();
    let db = dir.open();
    db.write(
        "main",
        vec![Change::put(b"k".to_vec(), b"v0".to_vec())],
    )
    .unwrap();
    db.seal("main", "base").unwrap();
    db.fork("base", "d").unwrap();
    db.write(
        "d",
        vec![Change::put(b"k".to_vec(), b"v1".to_vec())],
    )
    .unwrap();
    db.flush().unwrap();
    db.compact().unwrap();
    db.clean().unwrap();
    let active: Vec<_> = fs::read_dir(dir.0.join("tables"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(active.len(), 1);
    drop(db);

    // delete the active L1 table
    fs::remove_file(&active[0]).unwrap();
    let err = Database::open(&dir.0, Options::default()).err().unwrap();
    // open must fail loudly (the missing file surfaces as Io; a descriptor
    // mismatch would surface as Corrupt) — never silently drop ancestry.
    assert!(
        matches!(err.kind(), Kind::Corrupt | Kind::Io),
        "got {err:?}"
    );
}

// A torn WAL suffix after a compacted checkpoint is trimmed on open and the
// confirmed branch still reads its ancestry.
#[test]
fn torn_wal_after_checkpoint_trims_and_recovers() {
    let dir = Space::new();
    let db = dir.open();
    db.write(
        "main",
        vec![Change::put(b"k".to_vec(), b"v0".to_vec())],
    )
    .unwrap();
    db.seal("main", "base").unwrap();
    db.fork("base", "d").unwrap();
    db.write(
        "d",
        vec![Change::put(b"k".to_vec(), b"v1".to_vec())],
    )
    .unwrap();
    db.drop_snapshot("base").unwrap();
    db.compact().unwrap();
    db.clean().unwrap();
    drop(db);

    // append a partial (torn) frame after the valid checkpoint
    let wal = dir.0.join("journal.wal");
    let mut bytes = fs::read(&wal).unwrap();
    let good_len = bytes.len();
    bytes.extend_from_slice(b"BMFR\x10\x00"); // header-like but no body/checksum
    fs::write(&wal, &bytes).unwrap();

    let db = dir.open();
    assert_eq!(db.stats().unwrap().wal.torn_bytes, (bytes.len() - good_len) as u64);
    let cell = db
        .get(&branch("d"), b"k")
        .unwrap();
    match cell {
        branchmortar::tables::Cell::Value { bytes, .. } => assert_eq!(bytes, b"v1"),
        other => panic!("{other:?}"),
    }
    // torn suffix was physically trimmed
    assert_eq!(fs::metadata(&wal).unwrap().len(), good_len as u64);
    db.check().unwrap();
}
