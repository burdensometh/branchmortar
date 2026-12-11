use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use branchmortar::engine::{Options, ReadPoint};
use branchmortar::graph::Root;
use branchmortar::tables::{Cell, Change, Range};
use branchmortar::Database;

struct Space(PathBuf);

impl Space {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "bm-tomb-{}-{}",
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
fn full_range() -> Range {
    Range {
        start: None,
        end: None,
        after: None,
        limit: 1024,
        include_deleted: true,
    }
}

// Main deletes a key after the fork. The child's horizon predates the delete,
// so the child must keep reading the inherited value; main must see the
// tombstone; compaction must retain BOTH the old value (for the child) and the
// tombstone (for main's current view).
#[test]
fn tombstone_on_main_does_not_hide_child_ancestor_value() {
    let dir = Space::new();
    let db = dir.open();
    db.write(
        "main",
        vec![Change::put(b"doomed".to_vec(), b"legacy".to_vec())],
    )
    .unwrap();
    db.write(
        "main",
        vec![Change::put(b"survivor".to_vec(), b"kept".to_vec())],
    )
    .unwrap();
    db.seal("main", "base").unwrap();
    db.fork("base", "child").unwrap();
    db.drop_snapshot("base").unwrap();

    // main deletes the key after the fork horizon
    db.write("main", vec![Change::delete(b"doomed".to_vec())])
        .unwrap();
    db.flush().unwrap();
    db.seal("main", "base").unwrap();

    // pre-compaction expectations
    assert_eq!(
        value(db.get(&branch("child"), b"doomed").unwrap()),
        b"legacy"
    );
    assert!(matches!(
        db.get(&branch("main"), b"doomed").unwrap(),
        Cell::Deleted { .. }
    ));

    db.compact().unwrap();
    db.clean().unwrap();

    // post-compaction: both rows must survive because different horizons need them
    assert_eq!(
        value(db.get(&branch("child"), b"doomed").unwrap()),
        b"legacy"
    );
    assert!(matches!(
        db.get(&branch("main"), b"doomed").unwrap(),
        Cell::Deleted { .. }
    ));
    // the recycled snapshot was sealed after the delete, so it sees the tombstone
    assert!(matches!(
        db.get(&snap("base"), b"doomed").unwrap(),
        Cell::Deleted { .. }
    ));
    let report = db
        .audit(&ReadPoint::Root(branch("child")), &full_range())
        .unwrap();
    assert_eq!(report.mismatches, 0);
    drop(db);

    let db = dir.open();
    assert_eq!(
        value(db.get(&branch("child"), b"doomed").unwrap()),
        b"legacy"
    );
    assert!(matches!(
        db.get(&branch("main"), b"doomed").unwrap(),
        Cell::Deleted { .. }
    ));
    db.check().unwrap();
}
