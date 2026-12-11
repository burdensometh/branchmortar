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
            "bm-topo-{}-{}",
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

// Two branches forked from DIFFERENT generations of the same recycled snapshot
// name must each retain their own inherited main horizon.
#[test]
fn forks_from_different_generations_of_same_snapshot_name() {
    let dir = Space::new();
    let db = dir.open();

    put(&db, "main", "k", "gen0");
    db.seal("main", "name").unwrap();
    let first = db.fork("name", "first").unwrap();

    // main advances; recycle the snapshot name to the new generation.
    put(&db, "main", "k", "gen1");
    db.flush().unwrap();
    db.drop_snapshot("name").unwrap();
    db.seal("main", "name").unwrap();
    let second = db.fork("name", "second").unwrap();
    assert_ne!(first.id, second.id);

    // main advances again; recycle once more.
    put(&db, "main", "k", "gen2");
    db.flush().unwrap();
    db.drop_snapshot("name").unwrap();
    db.seal("main", "name").unwrap();

    // independent writes on both derived branches
    put(&db, "first", "local", "first-write");
    put(&db, "second", "local", "second-write");

    // inherited ancestor values: first saw gen0 at fork, second saw gen1
    assert_eq!(value(db.get(&branch("first"), b"k").unwrap()), b"gen0");
    assert_eq!(value(db.get(&branch("second"), b"k").unwrap()), b"gen1");
    // current snapshot name points at gen2
    assert_eq!(value(db.get(&snap("name"), b"k").unwrap()), b"gen2");

    db.compact().unwrap();
    db.clean().unwrap();

    assert_eq!(value(db.get(&branch("first"), b"k").unwrap()), b"gen0");
    assert_eq!(value(db.get(&branch("second"), b"k").unwrap()), b"gen1");
    assert_eq!(value(db.get(&snap("name"), b"k").unwrap()), b"gen2");
    assert_eq!(
        value(db.get(&branch("first"), b"local").unwrap()),
        b"first-write"
    );
    assert_eq!(
        value(db.get(&branch("second"), b"local").unwrap()),
        b"second-write"
    );
    for name in ["first", "second"] {
        let report = db
            .audit(&ReadPoint::Root(branch(name)), &full_range())
            .unwrap();
        assert_eq!(report.mismatches, 0);
    }
    drop(db);

    let db = dir.open();
    assert_eq!(value(db.get(&branch("first"), b"k").unwrap()), b"gen0");
    assert_eq!(value(db.get(&branch("second"), b"k").unwrap()), b"gen1");
    assert_eq!(value(db.get(&snap("name"), b"k").unwrap()), b"gen2");
    db.check().unwrap();
}

// Seal a non-main branch, fork from it, then recycle that snapshot name onto
// main while the descendant still depends on the branch's frozen view.
#[test]
fn recycle_branch_snapshot_name_onto_main() {
    let dir = Space::new();
    let db = dir.open();
    put(&db, "main", "shared", "m0");
    db.seal("main", "base").unwrap();
    db.fork("base", "work").unwrap();
    put(&db, "work", "shared", "w1");
    put(&db, "work", "own", "w-own");
    db.seal("work", "checkpoint").unwrap();
    db.fork("checkpoint", "child").unwrap();

    // recycle "checkpoint" — originally a view of branch work — onto main
    db.drop_snapshot("checkpoint").unwrap();
    put(&db, "main", "shared", "m2");
    db.seal("main", "checkpoint").unwrap();

    db.flush().unwrap();
    db.compact().unwrap();
    db.clean().unwrap();

    // child still reads work's frozen ancestry, not main's new snapshot
    assert_eq!(value(db.get(&branch("child"), b"shared").unwrap()), b"w1");
    assert_eq!(value(db.get(&branch("child"), b"own").unwrap()), b"w-own");
    // recycled name now resolves to main's view
    assert_eq!(
        value(db.get(&snap("checkpoint"), b"shared").unwrap()),
        b"m2"
    );
    let report = db
        .audit(&ReadPoint::Root(branch("child")), &full_range())
        .unwrap();
    assert_eq!(report.mismatches, 0);
    drop(db);

    let db = dir.open();
    assert_eq!(value(db.get(&branch("child"), b"shared").unwrap()), b"w1");
    assert_eq!(
        value(db.get(&snap("checkpoint"), b"shared").unwrap()),
        b"m2"
    );
    db.check().unwrap();
}
