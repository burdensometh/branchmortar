use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use branchmortar::engine::{Options, ReadPoint};
use branchmortar::graph::Root;
use branchmortar::merge::Policy;
use branchmortar::tables::{Cell, Change, Range};
use branchmortar::Database;

struct Space(PathBuf);

impl Space {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "bm-pub-{}-{}",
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

// Prepare a merge around a recycled snapshot, compact, then exercise the merge
// across a restart without any fault (in-process). The durable retry property
// must hold: publishing after restart returns the same terminal receipt.
#[test]
fn merge_retry_after_restart_with_recycled_snapshot() {
    let dir = Space::new();
    let db = dir.open();
    db.write(
        "main",
        vec![Change::put(b"doc".to_vec(), b"base".to_vec())],
    )
    .unwrap();
    db.seal("main", "base").unwrap();
    db.fork("base", "draft").unwrap();
    db.write(
        "draft",
        vec![Change::put(b"doc".to_vec(), b"edited".to_vec())],
    )
    .unwrap();
    db.drop_snapshot("base").unwrap();
    db.write(
        "main",
        vec![Change::put(b"other".to_vec(), b"main2".to_vec())],
    )
    .unwrap();
    db.seal("main", "base").unwrap();
    db.prepare("review", "draft", "main", Policy::Source).unwrap();
    db.compact().unwrap();
    db.clean().unwrap();
    drop(db);

    // restart and publish: plan and views must reconstruct cleanly
    let db = dir.open();
    let receipt = db.publish("review").unwrap();
    assert_eq!(value(db.get(&branch("main"), b"doc").unwrap()), b"edited");
    // retry returns the identical terminal receipt
    let again = db.publish("review").unwrap();
    assert_eq!(receipt, again);
    // exactly one publish frame in the WAL
    let frames = db.journal(0, 64).unwrap().frames;
    assert_eq!(
        frames.iter().filter(|f| f.event == "publish").count(),
        1
    );
    // draft still reads its own version; recycled snapshot still resolves
    assert_eq!(value(db.get(&branch("draft"), b"doc").unwrap()), b"edited");
    let report = db
        .audit(&ReadPoint::Root(branch("draft")), &Range {
            start: None,
            end: None,
            after: None,
            limit: 256,
            include_deleted: true,
        })
        .unwrap();
    assert_eq!(report.mismatches, 0);
    drop(db);

    let db = dir.open();
    let still = db.publish("review").unwrap();
    assert_eq!(receipt, still);
    db.check().unwrap();
}
