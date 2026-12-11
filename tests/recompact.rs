use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use branchmortar::engine::Options;
use branchmortar::graph::Root;
use branchmortar::tables::Change;
use branchmortar::Database;

struct Space(PathBuf);

impl Space {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "bm-recomp-{}-{}",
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

// Re-compact repeatedly while interleaving writes, flushes and recycled names.
// Each compaction emits a fresh single L1; manifest interval validation must
// accept every generation and reopen must succeed each time.
#[test]
fn repeated_recompaction_with_interleaved_writes() {
    let dir = Space::new();
    let db = dir.open();
    db.write(
        "main",
        vec![Change::put(b"seed".to_vec(), b"s".to_vec())],
    )
    .unwrap();
    db.seal("main", "base").unwrap();
    db.fork("base", "d").unwrap();
    db.write(
        "d",
        vec![Change::put(b"seed".to_vec(), b"d".to_vec())],
    )
    .unwrap();
    db.drop_snapshot("base").unwrap();

    for cycle in 0..10u64 {
        // writes on both branches
        db.write(
            "main",
            vec![Change::put(format!("m{cycle}").into_bytes(), b"x".to_vec())],
        )
        .unwrap();
        db.write(
            "d",
            vec![Change::put(format!("d{cycle}").into_bytes(), b"y".to_vec())],
        )
        .unwrap();
        if cycle % 2 == 0 {
            db.flush().unwrap();
        }
        // recycle the base name onto the advancing main
        let _ = db.drop_snapshot("base");
        db.seal("main", "base").unwrap();
        // recompact: collapses whatever exists into a new single L1
        let result = db.compact();
        assert!(result.is_ok(), "compaction failed at cycle {cycle}: {result:?}");
        let _ = db.clean();
        // manifest and tables must agree after every cycle
        db.check().unwrap();
        assert_eq!(db.check().unwrap().tables, 1);
    }

    // ancestry still intact after ten recompactions
    let cell = db.get(&branch("d"), b"seed").unwrap();
    match cell {
        branchmortar::tables::Cell::Value { bytes, .. } => assert_eq!(bytes, b"d"),
        other => panic!("{other:?}"),
    }
    drop(db);

    let db = dir.open();
    db.check().unwrap();
    let cell = db.get(&branch("d"), b"seed").unwrap();
    match cell {
        branchmortar::tables::Cell::Value { bytes, .. } => assert_eq!(bytes, b"d"),
        other => panic!("{other:?}"),
    }
    for cycle in 0..10u64 {
        assert!(db
            .get(&branch("d"), format!("d{cycle}").as_bytes())
            .is_ok());
    }
}
