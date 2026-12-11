use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use branchmortar::engine::Options;
use branchmortar::graph::Root;
use branchmortar::tables::{Cell, Change};
use branchmortar::Database;

struct Space(PathBuf);

impl Space {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "bm-empty-{}-{}",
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

// An explicitly empty value is a LIVE key and must be distinguished from a
// tombstone through fork, snapshot recycle, compaction and restart.
#[test]
fn empty_value_distinct_from_tombstone_through_compaction() {
    let dir = Space::new();
    let db = dir.open();
    // main writes an empty value for "blank" and a normal value for "full"
    db.write(
        "main",
        vec![
            Change::put(b"blank".to_vec(), b"".to_vec()),
            Change::put(b"full".to_vec(), b"data".to_vec()),
        ],
    )
    .unwrap();
    db.seal("main", "base").unwrap();
    db.fork("base", "child").unwrap();
    // child deletes "blank" (tombstone) while main keeps the empty value live
    db.write("child", vec![Change::delete(b"blank".to_vec())])
        .unwrap();
    db.flush().unwrap();
    db.drop_snapshot("base").unwrap();
    db.seal("main", "base").unwrap();
    db.compact().unwrap();
    db.clean().unwrap();

    // main's blank is a live empty Value, not a tombstone
    match db.get(&branch("main"), b"blank").unwrap() {
        Cell::Value { bytes, .. } => assert!(bytes.is_empty()),
        other => panic!("main blank should be empty value, got {other:?}"),
    }
    // child's blank is a tombstone (head wins over ancestor's empty value)
    assert!(matches!(
        db.get(&branch("child"), b"blank").unwrap(),
        Cell::Deleted { .. }
    ));
    // recycled snapshot (main head) still sees the live empty value
    match db
        .get(&Root::Snapshot("base".to_owned()), b"blank")
        .unwrap()
    {
        Cell::Value { bytes, .. } => assert!(bytes.is_empty()),
        other => panic!("snapshot blank should be empty value, got {other:?}"),
    }
    drop(db);

    let db = dir.open();
    match db.get(&branch("main"), b"blank").unwrap() {
        Cell::Value { bytes, .. } => assert!(bytes.is_empty()),
        other => panic!("reopened main blank wrong: {other:?}"),
    }
    assert!(matches!(
        db.get(&branch("child"), b"blank").unwrap(),
        Cell::Deleted { .. }
    ));
    db.check().unwrap();
}
