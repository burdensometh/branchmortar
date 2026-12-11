use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use branchmortar::engine::{Options, ReadPoint};
use branchmortar::graph::Root;
use branchmortar::tables::Change;
use branchmortar::Database;

struct Space(PathBuf);

impl Space {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "bm-diff-{}-{}",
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
fn range() -> branchmortar::tables::Range {
    branchmortar::tables::Range {
        start: None,
        end: None,
        after: None,
        limit: 256,
        include_deleted: true,
    }
}

// DIFF between a forked branch and the recycled snapshot (new main version),
// before and after compaction and restart, must stay stable.
#[test]
fn diff_across_recycled_snapshot_stable_through_compact() {
    let dir = Space::new();
    let db = dir.open();
    db.write(
        "main",
        vec![
            Change::put(b"shared".to_vec(), b"base".to_vec()),
            Change::put(b"only-main".to_vec(), b"m".to_vec()),
        ],
    )
    .unwrap();
    db.seal("main", "base").unwrap();
    db.fork("base", "fork").unwrap();
    db.write(
        "fork",
        vec![
            Change::put(b"shared".to_vec(), b"forked".to_vec()),
            Change::put(b"only-fork".to_vec(), b"f".to_vec()),
        ],
    )
    .unwrap();
    db.flush().unwrap();
    db.drop_snapshot("base").unwrap();
    db.write(
        "main",
        vec![Change::put(b"new-main".to_vec(), b"nm".to_vec())],
    )
    .unwrap();
    db.seal("main", "base").unwrap();

    let before = db
        .diff(
            &ReadPoint::Root(branch("fork")),
            &ReadPoint::Root(snap("base")),
            &range(),
            false,
        )
        .unwrap();
    let before_keys: Vec<_> = before.rows.iter().map(|d| d.key.clone()).collect();

    db.compact().unwrap();
    db.clean().unwrap();
    let after = db
        .diff(
            &ReadPoint::Root(branch("fork")),
            &ReadPoint::Root(snap("base")),
            &range(),
            false,
        )
        .unwrap();
    let after_keys: Vec<_> = after.rows.iter().map(|d| d.key.clone()).collect();
    assert_eq!(before_keys, after_keys, "diff changed across compaction");
    drop(db);

    let db = dir.open();
    let reopened = db
        .diff(
            &ReadPoint::Root(branch("fork")),
            &ReadPoint::Root(snap("base")),
            &range(),
            false,
        )
        .unwrap();
    let reopened_keys: Vec<_> = reopened.rows.iter().map(|d| d.key.clone()).collect();
    assert_eq!(before_keys, reopened_keys, "diff changed across restart");
    db.check().unwrap();
}
