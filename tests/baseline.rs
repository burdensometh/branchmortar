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
            "bm-mainonly-{}-{}",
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

fn main_root() -> Root {
    Root::Branch("main".to_owned())
}
fn range() -> Range {
    Range {
        start: None,
        end: None,
        after: None,
        limit: 256,
        include_deleted: true,
    }
}

// Baseline LSM behavior with no branches at all: overwrite/delete cycles,
// compaction discards unreachable revisions, restart reconciles. This guards the
// core path the branch machinery builds on.
#[test]
fn main_only_overwrite_delete_compaction_baseline() {
    let dir = Space::new();
    let db = dir.open();
    for round in 0..30u64 {
        let change = if round % 4 == 3 {
            Change::delete(b"hot".to_vec())
        } else {
            Change::put(b"hot".to_vec(), format!("v{round}").into_bytes())
        };
        db.write("main", vec![change]).unwrap();
        if round % 3 == 0 {
            db.flush().unwrap();
        }
        if round % 7 == 0 {
            let _ = db.compact();
            let _ = db.clean();
        }
    }
    // latest write for round 29: 29 % 4 == 1 -> a value v29
    let cell = db.get(&main_root(), b"hot").unwrap();
    match cell {
        Cell::Value { bytes, .. } => assert_eq!(bytes, b"v29"),
        other => panic!("expected value, got {other:?}"),
    }
    let report = db
        .audit(&ReadPoint::Root(main_root()), &range())
        .unwrap();
    assert_eq!(report.mismatches, 0);
    drop(db);

    let db = dir.open();
    let cell = db.get(&main_root(), b"hot").unwrap();
    match cell {
        Cell::Value { bytes, .. } => assert_eq!(bytes, b"v29"),
        other => panic!("after restart got {other:?}"),
    }
    db.check().unwrap();
    // final compaction leaves a single active L1 with only the live revision
    db.compact().unwrap();
    db.clean().unwrap();
    assert_eq!(db.check().unwrap().tables, 1);
}
