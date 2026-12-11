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
            "bm-batch-{}-{}",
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
fn value(cell: Cell) -> Vec<u8> {
    match cell {
        Cell::Value { bytes, .. } => bytes,
        other => panic!("expected value, got {other:?}"),
    }
}

// A large batch (up to the 256-key limit) committed on a forked branch after
// the snapshot name is recycled, then compacted and restarted, must land as one
// revision while the inherited ancestry stays readable.
#[test]
fn full_size_batch_on_fork_after_recycle() {
    let dir = Space::new();
    let db = dir.open();
    db.write(
        "main",
        vec![Change::put(b"anchor".to_vec(), b"base".to_vec())],
    )
    .unwrap();
    db.seal("main", "base").unwrap();
    db.fork("base", "worker").unwrap();
    db.drop_snapshot("base").unwrap();
    db.seal("main", "base").unwrap();

    let changes: Vec<Change> = (0..256u64)
        .map(|i| Change::put(format!("bulk-{i:03}").into_bytes(), b"x".to_vec()))
        .collect();
    let revision = db.write("worker", changes).unwrap();

    // all 256 keys visible at one revision
    let first = db
        .get(&branch("worker"), b"bulk-000")
        .unwrap();
    let first_revision = first.stamp().unwrap().revision;
    assert_eq!(value(first), b"x");
    assert_eq!(first_revision, revision);
    let last = db
        .get(&branch("worker"), b"bulk-255")
        .unwrap();
    assert_eq!(last.stamp().unwrap().revision, revision);
    // inherited anchor still resolves through ancestry
    assert_eq!(
        value(db.get(&branch("worker"), b"anchor").unwrap()),
        b"base"
    );

    db.flush().unwrap();
    db.compact().unwrap();
    db.clean().unwrap();
    assert_eq!(
        value(db.get(&branch("worker"), b"anchor").unwrap()),
        b"base"
    );
    assert_eq!(
        value(db.get(&branch("worker"), b"bulk-128").unwrap()),
        b"x"
    );
    drop(db);

    let db = dir.open();
    assert_eq!(
        value(db.get(&branch("worker"), b"anchor").unwrap()),
        b"base"
    );
    assert_eq!(
        value(db.get(&branch("worker"), b"bulk-128").unwrap()),
        b"x"
    );
    db.check().unwrap();
}

// A 257th key must be rejected as a limit, leaving the store untouched.
#[test]
fn oversized_batch_is_rejected_without_side_effects() {
    let dir = Space::new();
    let db = dir.open();
    db.seal("main", "base").unwrap();
    db.fork("base", "w").unwrap();
    let changes: Vec<Change> = (0..257u64)
        .map(|i| Change::put(format!("k{i}").into_bytes(), b"v".to_vec()))
        .collect();
    let err = db.write("w", changes).unwrap_err();
    assert_eq!(err.kind(), branchmortar::Kind::Limit);
    // no revision was consumed
    assert_eq!(db.stats().unwrap().revision, 2);
    db.check().unwrap();
}
