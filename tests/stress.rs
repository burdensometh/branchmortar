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
            "bm-stress-{}-{}",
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

fn put(db: &Database, name: &str, key: &str, data: &str) -> u64 {
    db.write(name, vec![Change::put(key.as_bytes(), data.as_bytes())])
        .unwrap()
}

fn del(db: &Database, name: &str, key: &str) -> u64 {
    db.write(name, vec![Change::delete(key.as_bytes())]).unwrap()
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

fn audit_clean(db: &Database, root: Root) {
    let report = db.audit(&ReadPoint::Root(root), &full_range()).unwrap();
    assert_eq!(report.mismatches, 0);
}

// Aggressive name recycling across several compact/restart cycles.
#[test]
fn repeated_name_recycling_survives_many_cycles() {
    let dir = Space::new();

    // Cycle 1: establish a three-level fork chain, then recycle the base name.
    let db = dir.open();
    put(&db, "main", "k1", "main-v1");
    db.seal("main", "base").unwrap();
    db.fork("base", "a").unwrap();
    put(&db, "a", "k1", "a-v1");
    db.seal("a", "a-seal").unwrap();
    db.fork("a-seal", "b").unwrap();
    put(&db, "b", "k2", "b-v1");
    db.flush().unwrap();

    // recycle the snapshot name while descendants hold the old ancestry
    db.drop_snapshot("base").unwrap();
    put(&db, "main", "k3", "main-v3");
    db.seal("main", "base").unwrap();
    db.compact().unwrap();
    db.clean().unwrap();
    assert_eq!(value(db.get(&branch("b"), b"k1").unwrap()), b"a-v1");
    assert_eq!(value(db.get(&branch("a"), b"k1").unwrap()), b"a-v1");
    assert_eq!(value(db.get(&snap("base"), b"k3").unwrap()), b"main-v3");
    assert_eq!(value(db.get(&branch("main"), b"k1").unwrap()), b"main-v1");
    audit_clean(&db, branch("b"));
    drop(db);

    // Cycle 2: recycle again after restart; recycle a branch name too.
    let db = dir.open();
    assert_eq!(value(db.get(&branch("b"), b"k2").unwrap()), b"b-v1");
    db.drop_snapshot("a-seal").unwrap();
    db.drop_branch("a").unwrap(); // b must keep its own copy of a's ancestry
    put(&db, "b", "k4", "b-v4");
    db.drop_snapshot("base").unwrap();
    put(&db, "main", "k5", "main-v5");
    db.seal("main", "base").unwrap();
    db.flush().unwrap();
    db.compact().unwrap();
    db.clean().unwrap();
    assert_eq!(value(db.get(&branch("b"), b"k1").unwrap()), b"a-v1");
    assert_eq!(value(db.get(&branch("b"), b"k4").unwrap()), b"b-v4");
    assert_eq!(value(db.get(&snap("base"), b"k5").unwrap()), b"main-v5");
    audit_clean(&db, branch("b"));
    drop(db);

    // Cycle 3: deletes, an overwritten key, and another restart.
    let db = dir.open();
    del(&db, "b", "k1");
    put(&db, "b", "k2", "b-v1-rewrite");
    db.flush().unwrap();
    db.compact().unwrap();
    db.clean().unwrap();
    assert!(matches!(
        db.get(&branch("b"), b"k1").unwrap(),
        Cell::Deleted { .. }
    ));
    assert_eq!(value(db.get(&branch("b"), b"k2").unwrap()), b"b-v1-rewrite");
    // main's original k1 still exists under its own horizon
    assert_eq!(value(db.get(&branch("main"), b"k1").unwrap()), b"main-v1");
    audit_clean(&db, branch("b"));
    audit_clean(&db, branch("main"));
    drop(db);

    let db = dir.open();
    assert!(matches!(
        db.get(&branch("b"), b"k1").unwrap(),
        Cell::Deleted { .. }
    ));
    assert_eq!(value(db.get(&branch("b"), b"k2").unwrap()), b"b-v1-rewrite");
    assert_eq!(value(db.get(&snap("base"), b"k5").unwrap()), b"main-v5");
    audit_clean(&db, branch("b"));
    db.check().unwrap();
}

// A held view on the *old* snapshot must pin its rows after the name is reused.
#[test]
fn held_old_snapshot_view_pins_rows_after_reseal_and_compact() {
    let dir = Space::new();
    let db = dir.open();
    put(&db, "main", "doc", "old");
    db.seal("main", "base").unwrap();
    let (pin, view) = db.pin(&snap("base")).unwrap();
    db.fork("base", "draft").unwrap();
    put(&db, "draft", "doc", "draft");
    db.flush().unwrap();
    db.drop_snapshot("base").unwrap();
    put(&db, "main", "doc", "new-main");
    db.seal("main", "base").unwrap();
    db.flush().unwrap();
    db.compact().unwrap();
    db.clean().unwrap();
    // held view still sees the exact version captured before recycling
    let cell = db.get_pinned(pin, b"doc").unwrap();
    let captured_revision = cell.stamp().unwrap().revision;
    assert_eq!(value(cell), b"old");
    assert_eq!(captured_revision, view.head().through);
    // new-name snapshot sees the new version
    assert_eq!(value(db.get(&snap("base"), b"doc").unwrap()), b"new-main");
    assert_eq!(value(db.get(&branch("draft"), b"doc").unwrap()), b"draft");
    db.release(pin).unwrap();
    drop(db);

    let db = dir.open();
    assert_eq!(value(db.get(&branch("draft"), b"doc").unwrap()), b"draft");
    assert_eq!(value(db.get(&snap("base"), b"doc").unwrap()), b"new-main");
    audit_clean(&db, branch("draft"));
}

// Compact with zero flush first (everything pending), then restart and clean.
#[test]
fn compact_pending_rows_only_then_restart() {
    let dir = Space::new();
    let db = dir.open();
    put(&db, "main", "a", "1");
    db.seal("main", "base").unwrap();
    db.fork("base", "d").unwrap();
    put(&db, "d", "a", "2");
    db.drop_snapshot("base").unwrap();
    put(&db, "main", "b", "3");
    db.seal("main", "base").unwrap();
    // no FLUSH before compaction
    let discarded = db.compact().unwrap();
    assert_eq!(discarded, 0);
    db.clean().unwrap();
    assert_eq!(value(db.get(&branch("d"), b"a").unwrap()), b"2");
    assert_eq!(value(db.get(&snap("base"), b"b").unwrap()), b"3");
    drop(db);
    let db = dir.open();
    assert_eq!(value(db.get(&branch("d"), b"a").unwrap()), b"2");
    assert_eq!(value(db.get(&snap("base"), b"b").unwrap()), b"3");
    db.check().unwrap();
    audit_clean(&db, branch("d"));
}
