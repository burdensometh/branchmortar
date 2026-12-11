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
            "bm-replay-{}-{}",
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

// Overwrite the same key many times so compaction genuinely DISCARDS old
// revisions, then restart: replay must reconcile WAL frames against the
// compacted table without a false "key versions absent from the WAL" error.
#[test]
fn replay_after_compaction_discarded_revisions() {
    let dir = Space::new();
    let db = dir.open();
    db.write(
        "main",
        vec![Change::put(b"hot".to_vec(), b"v0".to_vec())],
    )
    .unwrap();
    db.seal("main", "base").unwrap();
    db.fork("base", "d").unwrap();
    db.write(
        "d",
        vec![Change::put(b"hot".to_vec(), b"d0".to_vec())],
    )
    .unwrap();
    db.drop_snapshot("base").unwrap();

    // many overwrites on main, each flushed
    for n in 0..50u64 {
        db.write(
            "main",
            vec![Change::put(b"hot".to_vec(), format!("v{n}").into_bytes())],
        )
        .unwrap();
        db.flush().unwrap();
    }
    // re-seal recycled name at the latest main head, then compact
    db.seal("main", "base").unwrap();
    let discarded = db.compact().unwrap();
    assert!(discarded > 0, "compaction should discard overwritten revisions");
    db.clean().unwrap();
    let retained = db.stats().unwrap().retained_rows;
    println!("retained rows after compaction: {retained}");

    // branch d's fork horizon is main v0; main's v0 must still be retained
    assert_eq!(value(db.get(&branch("d"), b"hot").unwrap()), b"d0");
    // trace shows d's own layer winning, but ancestor main v0 remains readable
    let trace = db
        .trace(&branchmortar::engine::ReadPoint::Root(branch("d")), b"hot")
        .unwrap();
    let ancestor: Vec<_> = trace
        .steps
        .iter()
        .filter(|step| !step.selected)
        .collect();
    assert!(!ancestor.is_empty(), "ancestor layer must remain in the view");

    drop(db);

    // Reopen: WAL contains all 50+ discarded revisions, the table only the
    // survivors. The open-time matched-rows check must still reconcile.
    let db = dir.open();
    assert_eq!(value(db.get(&branch("d"), b"hot").unwrap()), b"d0");
    assert_eq!(
        value(db.get(&snap("base"), b"hot").unwrap()),
        b"v49".to_vec()
    );
    assert_eq!(
        value(db.get(&branch("main"), b"hot").unwrap()),
        b"v49".to_vec()
    );
    db.check().unwrap();
    // appending a fresh write after reopen proves the store is fully usable
    db.write(
        "d",
        vec![Change::put(b"after".to_vec(), b"restart".to_vec())],
    )
    .unwrap();
    assert_eq!(
        value(db.get(&branch("d"), b"after").unwrap()),
        b"restart"
    );
}

// Compact, then write more, flush, compact again, then restart — verifies the
// manifest checkpoint advances correctly across multiple compaction generations.
#[test]
fn multiple_compaction_generations_across_restarts() {
    let dir = Space::new();
    let db = dir.open();
    db.write(
        "main",
        vec![Change::put(b"a".to_vec(), b"1".to_vec())],
    )
    .unwrap();
    db.seal("main", "s").unwrap();
    db.fork("s", "d").unwrap();
    db.drop_snapshot("s").unwrap();

    for cycle in 0..4u64 {
        db.write(
            "main",
            vec![Change::put(format!("k{cycle}").into_bytes(), b"x".to_vec())],
        )
        .unwrap();
        db.write(
            "d",
            vec![Change::put(format!("d{cycle}").into_bytes(), b"y".to_vec())],
        )
        .unwrap();
        db.flush().unwrap();
        db.seal("main", "s").unwrap();
        db.drop_snapshot("s").unwrap();
        db.compact().unwrap();
        db.clean().unwrap();
    }
    assert_eq!(
        value(db.get(&branch("d"), b"a").unwrap()),
        b"1".to_vec()
    );
    drop(db);

    let db = dir.open();
    assert_eq!(value(db.get(&branch("d"), b"a").unwrap()), b"1");
    for cycle in 0..4u64 {
        assert_eq!(
            value(db.get(&branch("d"), format!("d{cycle}").as_bytes()).unwrap()),
            b"y"
        );
    }
    db.check().unwrap();
}
