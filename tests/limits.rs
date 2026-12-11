use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use branchmortar::engine::Options;
use branchmortar::tables::Change;
use branchmortar::{Database, Kind};

struct Space(PathBuf);

impl Space {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "bm-limit-{}-{}",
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

// Repeated flushes approach the L0 limit; compaction must always provide a
// way out and must not strand a fork's ancestry across the boundary.
#[test]
fn many_flushes_then_compact_keeps_fork_ancestry() {
    let dir = Space::new();
    let db = dir.open();

    db.write(
        "main",
        vec![Change::put(b"keep".to_vec(), b"original".to_vec())],
    )
    .unwrap();
    db.seal("main", "base").unwrap();
    db.fork("base", "derived").unwrap();
    db.write(
        "derived",
        vec![Change::put(b"keep".to_vec(), b"derived".to_vec())],
    )
    .unwrap();
    db.drop_snapshot("base").unwrap();

    // Well under 1024 but enough to create a long L0 chain with recycled names.
    for round in 0..64u64 {
        db.write(
            "main",
            vec![Change::put(
                format!("key-{round}").into_bytes(),
                format!("value-{round}").into_bytes(),
            )],
        )
        .unwrap();
        db.flush().unwrap();
    }
    let stats = db.stats().unwrap();
    assert_eq!(stats.active_tables, 64);

    // re-seal under the recycled name midway, then compact everything.
    // Distinct single-write keys are all still reachable, so compaction merges
    // tables without discarding rows; the goal is ancestry survival.
    db.seal("main", "base").unwrap();
    db.compact().unwrap();
    db.clean().unwrap();

    let cell = db
        .get(
            &branchmortar::graph::Root::Branch("derived".to_owned()),
            b"keep",
        )
        .unwrap();
    match cell {
        branchmortar::tables::Cell::Value { bytes, .. } => assert_eq!(bytes, b"derived"),
        other => panic!("unexpected {other:?}"),
    }
    let main_cell = db
        .get(
            &branchmortar::graph::Root::Branch("main".to_owned()),
            b"keep",
        )
        .unwrap();
    match main_cell {
        branchmortar::tables::Cell::Value { bytes, .. } => assert_eq!(bytes, b"original"),
        other => panic!("unexpected {other:?}"),
    }
    let snap_cell = db
        .get(
            &branchmortar::graph::Root::Snapshot("base".to_owned()),
            b"key-63",
        )
        .unwrap();
    assert!(matches!(
        snap_cell,
        branchmortar::tables::Cell::Value { .. }
    ));
    db.check().unwrap();
    drop(db);

    let db = dir.open();
    let cell = db
        .get(
            &branchmortar::graph::Root::Branch("derived".to_owned()),
            b"keep",
        )
        .unwrap();
    match cell {
        branchmortar::tables::Cell::Value { bytes, .. } => assert_eq!(bytes, b"derived"),
        other => panic!("unexpected {other:?}"),
    }
    db.check().unwrap();
}

// Once the manifest holds 1024 L0 segments and there are pending rows, flush
// must fail with a limit error (not corrupt), then compaction clears it.
#[test]
fn l0_capacity_is_a_recoverable_limit_not_corruption() {
    let dir = Space::new();
    let db = dir.open();
    // Drive close to the cap using the same key so retained rows stay small.
    for round in 0..1024u64 {
        db.write(
            "main",
            vec![Change::put(b"hot".to_vec(), round.to_le_bytes().to_vec())],
        )
        .unwrap();
        db.flush().unwrap();
    }
    let stats = db.stats().unwrap();
    assert_eq!(stats.active_tables, 1024);
    // one more pending write, then flush must hit the limit
    db.write(
        "main",
        vec![Change::put(b"hot".to_vec(), vec![1, 2, 3, 4])],
    )
    .unwrap();
    let err = db.flush().unwrap_err();
    assert_eq!(err.kind(), Kind::Limit);
    // compaction reconciles and the store stays usable
    db.compact().unwrap();
    db.clean().unwrap();
    db.flush().unwrap();
    db.check().unwrap();
}
