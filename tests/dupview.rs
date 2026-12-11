use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use branchmortar::engine::Options;
use branchmortar::graph::{Root, View};
use branchmortar::tables::{Cell, Change};
use branchmortar::Database;

struct Space(PathBuf);

impl Space {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "bm-dup-{}-{}",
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
fn value(cell: Cell) -> Vec<u8> {
    match cell {
        Cell::Value { bytes, .. } => bytes,
        other => panic!("expected value, got {other:?}"),
    }
}

// Two branches forked from the SAME snapshot without any subsequent write hold
// views that differ only in their own head layer (distinct fork revisions), so
// they are NOT equal. But two snapshots sealed at the same head ARE equal views
// and collapse in the BTreeSet — verify both cases retain rows correctly.
#[test]
fn equal_views_in_protected_set_still_protect_shared_rows() {
    let dir = Space::new();
    let db = dir.open();
    db.write(
        "main",
        vec![Change::put(b"shared".to_vec(), b"base".to_vec())],
    )
    .unwrap();
    db.flush().unwrap();
    db.seal("main", "snap-a").unwrap();

    // two snapshots of the identical main head -> equal underlying views
    db.seal("main", "snap-b").unwrap();
    let view_a = db.snapshot("snap-a").unwrap().view;
    let view_b = db.snapshot("snap-b").unwrap().view;
    assert_eq!(view_a, view_b, "same-head snapshots share an equal View");

    // two forks from the same snapshot: distinct heads, shared main horizon
    db.fork("snap-a", "f1").unwrap();
    db.fork("snap-b", "f2").unwrap();
    let v1 = db.branch("f1").unwrap().view;
    let v2 = db.branch("f2").unwrap().view;
    assert_ne!(v1, v2, "forks get distinct head revisions");
    fn main_horizon(view: &View) -> u64 {
        view.layers()
            .iter()
            .find(|layer| layer.branch == 0)
            .unwrap()
            .through
    }
    assert_eq!(main_horizon(&v1), main_horizon(&v2));

    // advance main, recycle names, compact — the shared horizon must survive
    db.write(
        "main",
        vec![Change::put(b"shared".to_vec(), b"new".to_vec())],
    )
    .unwrap();
    db.drop_snapshot("snap-a").unwrap();
    db.drop_snapshot("snap-b").unwrap();
    db.seal("main", "snap-a").unwrap();
    db.compact().unwrap();
    db.clean().unwrap();

    // both forks still read the inherited base value, not the overwritten one
    assert_eq!(
        value(db.get(&branch("f1"), b"shared").unwrap()),
        b"base"
    );
    assert_eq!(
        value(db.get(&branch("f2"), b"shared").unwrap()),
        b"base"
    );
    // recycled snapshot points at the new value
    assert_eq!(
        value(
            db.get(&Root::Snapshot("snap-a".to_owned()), b"shared")
                .unwrap()
        ),
        b"new"
    );
    drop(db);

    let db = dir.open();
    assert_eq!(
        value(db.get(&branch("f1"), b"shared").unwrap()),
        b"base"
    );
    assert_eq!(
        value(db.get(&branch("f2"), b"shared").unwrap()),
        b"base"
    );
    db.check().unwrap();
}
