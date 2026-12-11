use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use branchmortar::engine::Options;
use branchmortar::graph::Root;
use branchmortar::tables::{Cell, Change, Range};
use branchmortar::Database;

struct Space(PathBuf);

impl Space {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "bm-scan-{}-{}",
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

fn scan_all(db: &Database, root: &Root) -> Vec<Vec<u8>> {
    let mut keys = Vec::new();
    let mut after = None;
    loop {
        let page = db
            .scan(
                root,
                &Range {
                    start: None,
                    end: None,
                    after: after.clone(),
                    limit: 4, // tiny pages to exercise the cursor
                    include_deleted: true,
                },
            )
            .unwrap();
        for row in page.rows {
            keys.push(row.key);
        }
        match page.next_after {
            Some(cursor) => after = Some(cursor),
            None => break,
        }
    }
    keys
}

// Paged SCAN over a forked branch and a recycled snapshot after compaction
// must return a fully ordered, gap-free key set.
#[test]
fn paged_scan_stays_ordered_after_recycle_and_compact() {
    let dir = Space::new();
    let db = dir.open();
    for i in 0..20u64 {
        db.write(
            "main",
            vec![Change::put(
                format!("key-{i:02}").into_bytes(),
                b"m".to_vec(),
            )],
        )
        .unwrap();
    }
    db.seal("main", "base").unwrap();
    db.fork("base", "fork").unwrap();
    for i in 10..30u64 {
        db.write(
            "fork",
            vec![Change::put(
                format!("key-{i:02}").into_bytes(),
                b"f".to_vec(),
            )],
        )
        .unwrap();
    }
    db.flush().unwrap();
    db.drop_snapshot("base").unwrap();
    for i in 20..40u64 {
        db.write(
            "main",
            vec![Change::put(
                format!("key-{i:02}").into_bytes(),
                b"m2".to_vec(),
            )],
        )
        .unwrap();
    }
    db.seal("main", "base").unwrap();
    db.compact().unwrap();
    db.clean().unwrap();

    let fork_keys = scan_all(&db, &branch("fork"));
    // fork sees key-00..key-29 (20 inherited + 10 own)
    assert_eq!(fork_keys.len(), 30, "fork key set: {fork_keys:?}");
    let mut sorted = fork_keys.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted, fork_keys, "fork scan not ordered/unique");
    assert_eq!(fork_keys.first().unwrap(), b"key-00");
    assert_eq!(fork_keys.last().unwrap(), b"key-29");

    let snap_keys = scan_all(&db, &snap("base"));
    assert_eq!(snap_keys.len(), 40, "snapshot key set: {snap_keys:?}");
    assert_eq!(snap_keys.last().unwrap(), b"key-39");

    // every fork cell resolves to a real value (no missing)
    for key in &fork_keys {
        assert!(matches!(
            db.get(&branch("fork"), key).unwrap(),
            Cell::Value { .. } | Cell::Deleted { .. }
        ));
    }
    drop(db);

    let db = dir.open();
    let fork_after = scan_all(&db, &branch("fork"));
    assert_eq!(fork_after, fork_keys);
    db.check().unwrap();
}
