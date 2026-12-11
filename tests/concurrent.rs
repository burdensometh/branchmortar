use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;

use branchmortar::engine::Options;
use branchmortar::graph::Root;
use branchmortar::tables::Change;
use branchmortar::Database;

struct Space(PathBuf);

impl Space {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "bm-conc-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn open(&self) -> Arc<Database> {
        Arc::new(Database::open(&self.0, Options::default()).unwrap())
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

// Concurrent writers on main and a forked branch, a concurrent compactor and a
// concurrent reader pinning the old snapshot. No corruption may ever surface.
#[test]
fn concurrent_writers_compactor_and_reader() {
    let dir = Space::new();
    let db = dir.open();
    db.write(
        "main",
        vec![Change::put(b"anchor".to_vec(), b"base".to_vec())],
    )
    .unwrap();
    db.seal("main", "base").unwrap();
    db.fork("base", "draft").unwrap();
    db.drop_snapshot("base").unwrap();
    db.seal("main", "base").unwrap();

    let rounds = 200u64;
    let handles: Vec<_> = (0..4)
        .map(|worker| {
            let db = Arc::clone(&db);
            thread::spawn(move || match worker {
                0 => {
                    for i in 0..rounds {
                        let _ = db.write(
                            "main",
                            vec![Change::put(
                                format!("main-{i}").into_bytes(),
                                b"m".to_vec(),
                            )],
                        );
                    }
                }
                1 => {
                    for i in 0..rounds {
                        let _ = db.write(
                            "draft",
                            vec![Change::put(
                                format!("draft-{i}").into_bytes(),
                                b"d".to_vec(),
                            )],
                        );
                    }
                }
                2 => {
                    for _ in 0..40 {
                        if db.flush().is_ok() {
                            let _ = db.compact();
                            let _ = db.clean();
                        }
                    }
                }
                _ => {
                    for _ in 0..rounds {
                        // reader must always see a coherent anchor value
                        let cell = db.get(&branch("draft"), b"anchor").unwrap();
                        assert!(matches!(
                            cell,
                            branchmortar::tables::Cell::Value { .. }
                        ));
                        let _ = db.stats();
                    }
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }

    // final state is coherent and survives a restart
    db.check().unwrap();
    let report = db
        .audit(
            &branchmortar::engine::ReadPoint::Root(branch("draft")),
            &branchmortar::tables::Range {
                start: None,
                end: None,
                after: None,
                limit: 1024,
                include_deleted: true,
            },
        )
        .unwrap();
    assert_eq!(report.mismatches, 0);
    drop(db);

    let db = dir.open();
    let cell = db.get(&branch("draft"), b"anchor").unwrap();
    assert!(matches!(
        cell,
        branchmortar::tables::Cell::Value { .. }
    ));
    db.check().unwrap();
}
