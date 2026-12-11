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
            "bm-mix-{}-{}",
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

// Fork chain where each branch seals its own snapshot, then ALL snapshot names
// are dropped while branches survive, then re-sealed onto different branches.
#[test]
fn drop_all_snapshots_keep_branches_then_reseal() {
    let dir = Space::new();
    let db = dir.open();
    put(&db, "main", "a", "main-a");
    db.seal("main", "s-main").unwrap();
    db.fork("s-main", "b1").unwrap();
    put(&db, "b1", "a", "b1-a");
    db.seal("b1", "s-b1").unwrap();
    db.fork("s-b1", "b2").unwrap();
    put(&db, "b2", "b", "b2-b");

    // hold a view, then drop every named snapshot
    let (pin, _view) = db.pin(&snap("s-b1")).unwrap();
    db.drop_snapshot("s-b1").unwrap();
    db.drop_snapshot("s-main").unwrap();
    assert!(db.snapshots().unwrap().is_empty());

    // branches and held view still resolve their ancestry
    assert_eq!(value(db.get(&branch("b2"), b"a").unwrap()), b"b1-a");
    assert_eq!(value(db.get(&branch("b1"), b"a").unwrap()), b"b1-a");
    assert_eq!(value(db.get_pinned(pin, b"a").unwrap()), b"b1-a");

    // independent writes keep landing
    put(&db, "b2", "c", "b2-c");

    // re-seal names onto different identities
    put(&db, "main", "d", "main-d");
    db.seal("main", "s-main").unwrap();
    db.seal("b2", "s-b1").unwrap(); // reuse the old branch-snapshot name on b2

    db.flush().unwrap();
    db.compact().unwrap();
    db.clean().unwrap();

    assert_eq!(value(db.get(&branch("b2"), b"a").unwrap()), b"b1-a");
    assert_eq!(value(db.get(&branch("b2"), b"c").unwrap()), b"b2-c");
    assert_eq!(value(db.get_pinned(pin, b"a").unwrap()), b"b1-a");
    // s-b1 now reflects b2's head (which includes b2-b, b2-c)
    assert_eq!(value(db.get(&snap("s-b1"), b"b").unwrap()), b"b2-b");
    assert_eq!(value(db.get(&snap("s-main"), b"d").unwrap()), b"main-d");

    for name in ["b1", "b2"] {
        let report = db
            .audit(&ReadPoint::Root(branch(name)), &full_range())
            .unwrap();
        assert_eq!(report.mismatches, 0);
    }
    db.release(pin).unwrap();
    drop(db);

    let db = dir.open();
    assert_eq!(value(db.get(&branch("b2"), b"a").unwrap()), b"b1-a");
    assert_eq!(value(db.get(&branch("b2"), b"c").unwrap()), b"b2-c");
    assert_eq!(value(db.get(&snap("s-b1"), b"b").unwrap()), b"b2-b");
    assert_eq!(value(db.get(&snap("s-main"), b"d").unwrap()), b"main-d");
    db.check().unwrap();
}

fn put(db: &Database, name: &str, key: &str, data: &str) {
    db.write(name, vec![Change::put(key.as_bytes(), data.as_bytes())])
        .unwrap();
}
