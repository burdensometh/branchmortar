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
            "bm-fuzz-{}-{}",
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

fn branch_root(name: &str) -> Root {
    Root::Branch(name.to_owned())
}

fn snap_root(name: &str) -> Root {
    Root::Snapshot(name.to_owned())
}

fn value_of(cell: Cell) -> Option<Vec<u8>> {
    match cell {
        Cell::Missing => None,
        Cell::Deleted { .. } => Some(b"<tombstone>".to_vec()),
        Cell::Value { bytes, .. } => Some(bytes),
    }
}

// Tiny deterministic PRNG (xorshift) so failures are reproducible.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() as usize) % bound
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

#[test]
fn randomized_lifecycle_keeps_views_consistent() {
    for seed in 1..120u64 {
        run_one(seed);
    }
}

fn run_one(seed: u64) {
    let dir = Space::new();
    let mut rng = Rng(seed.wrapping_mul(0x9E3779B97F4A7C15).max(1));
    let mut db = dir.open();

    let keys: Vec<Vec<u8>> = (0..6).map(|i| format!("k{i}").into_bytes()).collect();
    let payload = |n: u64| format!("v{seed}-{n}").into_bytes();

    let snapshot_names = ["s0", "s1", "s2"];
    let branch_names = ["b1", "b2", "b3"];

    let mut counter = 0u64;
    for key in &keys {
        counter += 1;
        db.write("main", vec![Change::put(key.clone(), payload(counter))])
            .unwrap();
    }

    let mut live_branches: Vec<String> = vec!["main".to_owned()];
    let mut live_snapshots: Vec<String> = Vec::new();

    let verify = |db: &Database, live_branches: &[String], live_snapshots: &[String], at: &str| {
        for name in live_branches {
            let report = db
                .audit(&ReadPoint::Root(branch_root(name)), &full_range())
                .unwrap_or_else(|err| panic!("audit branch {name} {at} seed {seed}: {err}"));
            assert_eq!(report.mismatches, 0, "{at} seed {seed} branch {name}");
        }
        for name in live_snapshots {
            let report = db
                .audit(&ReadPoint::Root(snap_root(name)), &full_range())
                .unwrap_or_else(|err| panic!("audit snap {name} {at} seed {seed}: {err}"));
            assert_eq!(report.mismatches, 0, "{at} seed {seed} snap {name}");
            db.snapshot(name).unwrap();
        }
        db.check().unwrap();
    };

    for step in 0..100 {
        match rng.below(11) {
            0 | 1 => {
                let name = live_branches[rng.below(live_branches.len())].clone();
                let key = keys[rng.below(keys.len())].clone();
                let result = if rng.below(5) == 0 {
                    db.write(&name, vec![Change::delete(key)])
                } else {
                    counter += 1;
                    db.write(&name, vec![Change::put(key, payload(counter))])
                };
                // ReadOnly/Missing are expected for frozen or dropped branches.
                if let Err(err) = result {
                    assert!(
                        matches!(err.kind(), Kind::ReadOnly | Kind::Missing),
                        "unexpected write error seed {seed} step {step}: {err:?}"
                    );
                }
            }
            2 => {
                let name = snapshot_names[rng.below(snapshot_names.len())];
                if db.seal("main", name).is_ok() && !live_snapshots.contains(&name.to_owned()) {
                    live_snapshots.push(name.to_owned());
                }
            }
            3 => {
                if live_snapshots.is_empty() {
                    continue;
                }
                let snap = live_snapshots[rng.below(live_snapshots.len())].clone();
                let branch = branch_names[rng.below(branch_names.len())];
                if db.fork(&snap, branch).is_ok() && !live_branches.contains(&branch.to_owned()) {
                    live_branches.push(branch.to_owned());
                }
            }
            4 => {
                if live_snapshots.is_empty() {
                    continue;
                }
                let idx = rng.below(live_snapshots.len());
                let name = live_snapshots.remove(idx);
                let _ = db.drop_snapshot(&name);
            }
            5 => {
                let candidates: Vec<_> = live_branches
                    .iter()
                    .filter(|name| name.as_str() != "main")
                    .cloned()
                    .collect();
                if candidates.is_empty() {
                    continue;
                }
                let name = candidates[rng.below(candidates.len())].clone();
                if db.drop_branch(&name).is_ok() {
                    live_branches.retain(|item| item != &name);
                }
            }
            6 => {
                let _ = db.flush();
            }
            7 => {
                if db.compact().is_ok() {
                    let _ = db.clean();
                    verify(&db, &live_branches, &live_snapshots, "post-compact");
                }
            }
            // re-seal an existing snapshot name (the task's headline action)
            8 => {
                if live_snapshots.is_empty() {
                    continue;
                }
                let name = live_snapshots[rng.below(live_snapshots.len())].clone();
                db.drop_snapshot(&name).unwrap();
                db.seal("main", &name).unwrap();
                if !live_snapshots.contains(&name) {
                    live_snapshots.push(name);
                }
            }
            // freeze then optionally drop a non-main branch
            9 => {
                let candidates: Vec<_> = live_branches
                    .iter()
                    .filter(|name| name.as_str() != "main")
                    .cloned()
                    .collect();
                if let Some(name) = candidates.into_iter().next() {
                    let _ = db.freeze(name.as_str());
                }
            }
            // restart the process
            10 => {
                drop(db);
                db = dir.open();
                verify(&db, &live_branches, &live_snapshots, "post-restart");
            }
            _ => unreachable!(),
        }
    }

    // Final verification.
    for key in &keys {
        let cell = db.get(&branch_root("main"), key).unwrap();
        assert!(value_of(cell).is_some(), "main lost key {key:?} seed {seed}");
    }
    verify(&db, &live_branches, &live_snapshots, "final");
}
