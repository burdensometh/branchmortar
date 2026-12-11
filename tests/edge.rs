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
fn snap(input: &str) -> Root {
    Root::Snapshot(input.to_owned())
}
fn value(cell: Cell) -> Vec<u8> {
    match cell {
        Cell::Value { bytes, .. } => bytes,
        other => panic!("expected value, got {other:?}"),
    }
}

// A forked branch that NEVER receives its own write still has a view. Compact
// with no rows belonging to that branch's own ID, then restart — its ancestry
// must remain readable even though the branch produced no table rows.
#[test]
fn branch_with_no_own_writes_survives_compaction_and_restart() {
    let dir = Space::new();
    let db = dir.open();
    db.write(
        "main",
        vec![Change::put(b"inherited".to_vec(), b"value".to_vec())],
    )
    .unwrap();
    db.flush().unwrap();
    db.seal("main", "base").unwrap();
    db.fork("base", "quiet").unwrap();
    // "quiet" never writes; drop + recycle the snapshot name
    db.drop_snapshot("base").unwrap();
    db.write(
        "main",
        vec![Change::put(b"other".to_vec(), b"main2".to_vec())],
    )
    .unwrap();
    db.seal("main", "base").unwrap();

    // compaction: the quiet branch's own layer (branch id of the fork revision)
    // has zero rows; only its main-ancestor horizon matters
    db.compact().unwrap();
    db.clean().unwrap();
    assert_eq!(
        value(db.get(&branch("quiet"), b"inherited").unwrap()),
        b"value"
    );
    // the branch still exists in the catalog and can now accept a write
    db.write(
        "quiet",
        vec![Change::put(b"late".to_vec(), b"write".to_vec())],
    )
    .unwrap();
    assert_eq!(
        value(db.get(&branch("quiet"), b"late").unwrap()),
        b"write"
    );
    drop(db);

    let db = dir.open();
    assert_eq!(
        value(db.get(&branch("quiet"), b"inherited").unwrap()),
        b"value"
    );
    assert_eq!(
        value(db.get(&branch("quiet"), b"late").unwrap()),
        b"write"
    );
    assert_eq!(
        value(db.get(&snap("base"), b"other").unwrap()),
        b"main2"
    );
    db.check().unwrap();

    // and a second compaction after the late write
    db.compact().unwrap();
    db.clean().unwrap();
    assert_eq!(
        value(db.get(&branch("quiet"), b"inherited").unwrap()),
        b"value"
    );
    assert_eq!(
        value(db.get(&branch("quiet"), b"late").unwrap()),
        b"write"
    );
    db.check().unwrap();
}

// Compact on a completely empty store (no data rows at all).
#[test]
fn compact_empty_store_is_stable() {
    let dir = Space::new();
    let db = dir.open();
    // no writes at all
    let discarded = db.compact().unwrap();
    assert_eq!(discarded, 0);
    db.clean().unwrap();
    db.check().unwrap();
    drop(db);
    let db = dir.open();
    db.check().unwrap();
    // store still usable
    db.write(
        "main",
        vec![Change::put(b"k".to_vec(), b"v".to_vec())],
    )
    .unwrap();
    assert_eq!(value(db.get(&branch("main"), b"k").unwrap()), b"v");
}
