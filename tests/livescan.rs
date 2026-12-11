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
            "bm-live-{}-{}",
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

fn live_page(db: &Database, root: &Root) -> Vec<Vec<u8>> {
    db.scan(
        root,
        &Range {
            start: None,
            end: None,
            after: None,
            limit: 256,
            include_deleted: false,
        },
    )
    .unwrap()
    .rows
    .into_iter()
    .map(|row| {
        assert!(matches!(row.cell, Cell::Value { .. }), "live scan returned a tombstone");
        row.key
    })
    .collect()
}

// A key deleted in the head layer but present (live) in an ancestor must be
// hidden from a live scan of the child, while a different key inherited live
// stays visible. After compaction the same filtering must hold.
#[test]
fn live_scan_filters_head_tombstone_keeps_ancestor_live() {
    let dir = Space::new();
    let db = dir.open();
    db.write(
        "main",
        vec![
            Change::put(b"deleted-later".to_vec(), b"ancestor".to_vec()),
            Change::put(b"kept".to_vec(), b"alive".to_vec()),
        ],
    )
    .unwrap();
    db.seal("main", "base").unwrap();
    db.fork("base", "child").unwrap();
    db.write("child", vec![Change::delete(b"deleted-later".to_vec())])
        .unwrap();
    db.write(
        "child",
        vec![Change::put(b"own".to_vec(), b"mine".to_vec())],
    )
    .unwrap();

    let before: Vec<_> = live_page(&db, &branch("child"));
    assert!(!before.contains(&b"deleted-later".to_vec()));
    assert!(before.contains(&b"kept".to_vec()));
    assert!(before.contains(&b"own".to_vec()));

    db.flush().unwrap();
    db.drop_snapshot("base").unwrap();
    db.seal("main", "base").unwrap();
    db.compact().unwrap();
    db.clean().unwrap();

    let after: Vec<_> = live_page(&db, &branch("child"));
    assert_eq!(before, after, "live scan changed across compaction");
    assert!(!after.contains(&b"deleted-later".to_vec()));

    // all-mode scan still surfaces the tombstone
    let all = db
        .scan(
            &branch("child"),
            &Range {
                start: None,
                end: None,
                after: None,
                limit: 256,
                include_deleted: true,
            },
        )
        .unwrap();
    assert!(all
        .rows
        .iter()
        .any(|row| row.key == b"deleted-later"
            && matches!(row.cell, Cell::Deleted { .. })));
    drop(db);

    let db = dir.open();
    let reopened: Vec<_> = live_page(&db, &branch("child"));
    assert_eq!(before, reopened);
    db.check().unwrap();
}
