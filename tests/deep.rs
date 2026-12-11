use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use branchmortar::engine::{Options, ReadPoint};
use branchmortar::graph::Root;
use branchmortar::tables::{Cell, Change, Range};
use branchmortar::{Database, Kind};

struct Space(PathBuf);

impl Space {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "bm-deep-{}-{}",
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
fn full_range() -> Range {
    Range {
        start: None,
        end: None,
        after: None,
        limit: 1024,
        include_deleted: true,
    }
}

// Build a long ancestor chain (up to MAX_DEPTH), recycling snapshot names at
// every level, then compact and restart — every layer must stay reconstructable.
#[test]
fn deep_chain_with_recycled_snapshot_names() {
    let dir = Space::new();
    let db = dir.open();
    db.write(
        "main",
        vec![Change::put(b"root-key".to_vec(), b"root".to_vec())],
    )
    .unwrap();
    db.seal("main", "layer").unwrap();

    // fork chain: l1 from layer, seal l1, recycle name, l2, ...
    let mut depth = 1usize; // main view has one layer
    let mut names = Vec::new();
    for level in 1..32u64 {
        let branch_name = format!("l{level}");
        db.fork("layer", &branch_name).unwrap();
        depth += 1;
        names.push(branch_name.clone());
        db.write(
            &branch_name,
            vec![Change::put(
                format!("key-{level}").into_bytes(),
                format!("val-{level}").into_bytes(),
            )],
        )
        .unwrap();
        // every branch can still see the original root value through ancestry
        assert_eq!(
            value(db.get(&branch(&branch_name), b"root-key").unwrap()),
            b"root"
        );
        // recycle the snapshot name onto this branch's head
        let _ = db.drop_snapshot("layer");
        db.seal(&branch_name, "layer").unwrap();
    }
    assert_eq!(depth, 32);

    // a 33rd fork must be rejected at max depth
    let err = db.fork("layer", "too-deep").unwrap_err();
    assert_eq!(err.kind(), Kind::Limit);

    db.flush().unwrap();
    db.compact().unwrap();
    db.clean().unwrap();

    // deepest branch still walks all 32 layers to the root value
    let deepest = names.last().unwrap().clone();
    assert_eq!(
        value(db.get(&branch(&deepest), b"root-key").unwrap()),
        b"root"
    );
    let report = db
        .audit(&ReadPoint::Root(branch(&deepest)), &full_range())
        .unwrap();
    assert_eq!(report.mismatches, 0);
    assert_eq!(report.layers.len(), 32);
    drop(db);

    let db = dir.open();
    assert_eq!(
        value(db.get(&branch(&deepest), b"root-key").unwrap()),
        b"root"
    );
    // every branch name still resolves after restart
    for name in &names {
        db.branch(name).unwrap();
    }
    db.check().unwrap();
}
