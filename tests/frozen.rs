use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use branchmortar::engine::Options;
use branchmortar::graph::Root;
use branchmortar::tables::{Cell, Change};
use branchmortar::{Database, Kind};

struct Space(PathBuf);

impl Space {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "bm-frz-{}-{}",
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

// Freeze a branch, seal snapshots of it, recycle names, compact, restart —
// the frozen identity and its descendants must remain intact.
#[test]
fn frozen_branch_ancestry_survives_recycle_compact_restart() {
    let dir = Space::new();
    let db = dir.open();
    db.write(
        "main",
        vec![Change::put(b"a".to_vec(), b"main".to_vec())],
    )
    .unwrap();
    db.seal("main", "base").unwrap();
    db.fork("base", "frozen-one").unwrap();
    db.write(
        "frozen-one",
        vec![Change::put(b"a".to_vec(), b"frozen".to_vec())],
    )
    .unwrap();
    db.freeze("frozen-one").unwrap();
    // sealing a snapshot of a frozen branch is allowed
    db.seal("frozen-one", "frozen-snap").unwrap();
    db.fork("frozen-snap", "child").unwrap();
    db.write(
        "child",
        vec![Change::put(b"b".to_vec(), b"child".to_vec())],
    )
    .unwrap();

    // frozen branch rejects writes
    let err = db
        .write(
            "frozen-one",
            vec![Change::put(b"x".to_vec(), b"y".to_vec())],
        )
        .unwrap_err();
    assert_eq!(err.kind(), Kind::ReadOnly);

    // recycle both snapshot names
    db.drop_snapshot("frozen-snap").unwrap();
    db.drop_snapshot("base").unwrap();
    db.write(
        "main",
        vec![Change::put(b"c".to_vec(), b"main2".to_vec())],
    )
    .unwrap();
    db.seal("main", "base").unwrap();
    db.seal("main", "frozen-snap").unwrap(); // reuse branch-snap name on main

    db.flush().unwrap();
    db.compact().unwrap();
    db.clean().unwrap();

    assert_eq!(
        value(db.get(&branch("frozen-one"), b"a").unwrap()),
        b"frozen"
    );
    assert_eq!(
        value(db.get(&branch("child"), b"a").unwrap()),
        b"frozen"
    );
    assert_eq!(
        value(db.get(&branch("child"), b"b").unwrap()),
        b"child"
    );
    // recycled names point at main now
    assert_eq!(
        value(db.get(&snap("frozen-snap"), b"c").unwrap()),
        b"main2"
    );
    drop(db);

    let db = dir.open();
    assert_eq!(
        value(db.get(&branch("frozen-one"), b"a").unwrap()),
        b"frozen"
    );
    assert_eq!(
        value(db.get(&branch("child"), b"a").unwrap()),
        b"frozen"
    );
    let err = db
        .write(
            "frozen-one",
            vec![Change::put(b"x".to_vec(), b"y".to_vec())],
        )
        .unwrap_err();
    assert_eq!(err.kind(), Kind::ReadOnly);
    // child still writable after restart
    db.write(
        "child",
        vec![Change::put(b"d".to_vec(), b"child2".to_vec())],
    )
    .unwrap();
    assert_eq!(
        value(db.get(&branch("child"), b"d").unwrap()),
        b"child2"
    );
    db.check().unwrap();
}
