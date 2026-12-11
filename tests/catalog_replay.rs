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
            "bm-cat-{}-{}",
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
fn snap(input: &str) -> Root {
    Root::Snapshot(input.to_owned())
}
fn value(cell: Cell) -> Vec<u8> {
    match cell {
        Cell::Value { bytes, .. } => bytes,
        other => panic!("expected value, got {other:?}"),
    }
}

// Interleave catalog-only events (seal/fork/drop) AFTER a compaction
// checkpoint so WAL replay crosses the manifest through-boundary with no data
// writes in between, then restart repeatedly.
#[test]
fn catalog_events_straddle_compaction_checkpoint_on_replay() {
    let dir = Space::new();
    let db = dir.open();
    db.write(
        "main",
        vec![Change::put(b"k".to_vec(), b"v0".to_vec())],
    )
    .unwrap();
    db.flush().unwrap();
    db.seal("main", "base").unwrap();
    db.fork("base", "d").unwrap();
    db.drop_snapshot("base").unwrap();

    // compact: manifest through now covers the fork/drop, tables hold the row
    db.compact().unwrap();
    let persisted = db.stats().unwrap().persisted_through;
    println!("persisted_through after compact = {persisted}");

    // catalog-only events after the checkpoint, no flushes
    db.seal("main", "base").unwrap();
    db.fork("base", "d2").unwrap();
    db.seal("d2", "d2-snap").unwrap();
    db.freeze("d").unwrap();
    let head_revision = db.stats().unwrap().revision;
    assert!(head_revision > persisted);

    // restart: replay must apply the post-checkpoint catalog events cleanly
    drop(db);
    let db = dir.open();
    assert_eq!(value(db.get(&branch("d"), b"k").unwrap()), b"v0");
    assert_eq!(value(db.get(&branch("d2"), b"k").unwrap()), b"v0");
    assert_eq!(value(db.get(&snap("base"), b"k").unwrap()), b"v0");
    assert_eq!(value(db.get(&snap("d2-snap"), b"k").unwrap()), b"v0");
    // d was frozen before the restart and stays read-only
    let err = db
        .write("d", vec![Change::put(b"x".to_vec(), b"y".to_vec())])
        .unwrap_err();
    assert_eq!(err.kind(), branchmortar::Kind::ReadOnly);
    // d2 remains writable
    db.write(
        "d2",
        vec![Change::put(b"z".to_vec(), b"w".to_vec())],
    )
    .unwrap();
    db.check().unwrap();
    drop(db);

    // second restart after a fresh post-replay write, then compact again
    let db = dir.open();
    assert_eq!(value(db.get(&branch("d2"), b"z").unwrap()), b"w");
    db.compact().unwrap();
    db.clean().unwrap();
    assert_eq!(value(db.get(&branch("d"), b"k").unwrap()), b"v0");
    assert_eq!(value(db.get(&branch("d2"), b"k").unwrap()), b"v0");
    db.check().unwrap();
}
