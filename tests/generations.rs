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
            "bm-gen-{}-{}",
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

// Repeatedly recycle the same snapshot name across many generations, forking a
// branch from selected generations, then verify every captured made_at/view
// binding survives compaction and replay without cross-generation confusion.
#[test]
fn many_snapshot_generations_keep_distinct_bindings() {
    let dir = Space::new();
    let db = dir.open();
    db.write(
        "main",
        vec![Change::put(b"gen".to_vec(), b"0".to_vec())],
    )
    .unwrap();
    db.seal("main", "moving").unwrap();

    let mut forked_at = Vec::new();
    for generation in 1..=12u64 {
        // fork from the current snapshot generation on even rounds
        if generation % 2 == 0 {
            let name = format!("g{generation}");
            db.fork("moving", &name).unwrap();
            let snapshot = db.snapshot("moving").unwrap();
            forked_at.push((name, snapshot.view.head().through));
        }
        // advance main and recycle the name
        db.write(
            "main",
            vec![Change::put(b"gen".to_vec(), generation.to_le_bytes().to_vec())],
        )
        .unwrap();
        db.drop_snapshot("moving").unwrap();
        db.seal("main", "moving").unwrap();
        if generation % 3 == 0 {
            db.flush().unwrap();
        }
    }

    db.compact().unwrap();
    db.clean().unwrap();

    // each forked branch still reads the main value visible at ITS fork horizon
    for (name, head_through) in &forked_at {
        let branch = db.branch(name).unwrap();
        // the branch's ancestor main horizon equals the captured head through
        let main_layer = branch
            .view
            .layers()
            .iter()
            .find(|layer| layer.branch == 0)
            .unwrap();
        assert_eq!(
            main_layer.through, *head_through,
            "branch {name} lost its inherited horizon"
        );
        // the branch resolves the key through its inherited main layer
        let cell = db.get(&branch_root(name), b"gen").unwrap();
        assert!(matches!(
            cell,
            branchmortar::tables::Cell::Value { .. }
        ));
    }

    // the live "moving" snapshot captures main's head at its final seal;
    // the seal event itself consumes a later revision than the captured head
    let final_snap = db.snapshot("moving").unwrap();
    let main_head = db.branch("main").unwrap().view.head().through;
    assert!(final_snap.made_at >= final_snap.view.head().through);
    assert_eq!(final_snap.view.head().through, main_head);
    drop(db);

    let db = dir.open();
    for (name, head_through) in &forked_at {
        let branch = db.branch(name).unwrap();
        let main_layer = branch
            .view
            .layers()
            .iter()
            .find(|layer| layer.branch == 0)
            .unwrap();
        assert_eq!(main_layer.through, *head_through, "after restart {name}");
    }
    db.check().unwrap();
}

fn branch_root(name: &str) -> Root {
    Root::Branch(name.to_owned())
}
