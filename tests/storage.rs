use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};

use branchmortar::engine::{Options, ReadPoint};
use branchmortar::graph::Root;
use branchmortar::merge::{Disposition, Policy, Status};
use branchmortar::tables::{Cell, Change, Range};
use branchmortar::{Database, Kind};

struct Space(PathBuf);

impl Space {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "bm-test-{}-{}",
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

fn put(db: &Database, name: &str, key: &str, data: &str) -> u64 {
    db.write(name, vec![Change::put(key.as_bytes(), data.as_bytes())])
        .unwrap()
}

fn data(cell: Cell) -> Vec<u8> {
    match cell {
        Cell::Value { bytes, .. } => bytes,
        other => panic!("expected a value, got {other:?}"),
    }
}

fn range(limit: usize, after: Option<Vec<u8>>) -> Range {
    Range {
        start: None,
        end: None,
        after,
        limit,
        include_deleted: true,
    }
}

#[test]
fn three_states_and_pinned_ancestry_survive_reclamation() {
    let dir = Space::new();
    let db = dir.open();
    let base = put(&db, "main", "letter", "original");
    db.seal("main", "common").unwrap();
    let child = db.fork("common", "child").unwrap();
    let sibling = db.fork("common", "sibling").unwrap();
    assert_ne!(sibling.id, child.id);
    db.seal("child", "child-base").unwrap();
    db.fork("child-base", "grandchild").unwrap();
    let (pin, _) = db.pin(&branch("sibling")).unwrap();
    db.drop_snapshot("common").unwrap();
    db.drop_snapshot("child-base").unwrap();
    db.drop_branch("child").unwrap();
    db.drop_branch("sibling").unwrap();
    put(&db, "main", "letter", "later");
    db.write("grandchild", vec![Change::delete(b"letter".as_slice())])
        .unwrap();
    db.compact().unwrap();
    db.clean().unwrap();
    assert_eq!(
        db.get_pinned(pin, b"letter")
            .unwrap()
            .stamp()
            .unwrap()
            .revision,
        base
    );
    assert_eq!(
        db.get(&branch("grandchild"), b"absent").unwrap(),
        Cell::Missing
    );
    assert!(matches!(
        db.get(&branch("grandchild"), b"letter").unwrap(),
        Cell::Deleted { .. }
    ));
    let trace = db
        .trace(&ReadPoint::Root(branch("grandchild")), b"letter")
        .unwrap();
    assert!(trace.steps[0].selected);
    assert_eq!(trace.steps[1].cell, Cell::Missing);
    assert_eq!(data(trace.steps[2].cell.clone()), b"original");
    let audit = db.audit(&ReadPoint::Held(pin), &range(1, None)).unwrap();
    assert_eq!(audit.mismatches, 0);
    db.release(pin).unwrap();
    drop(db);
    let db = dir.open();
    assert_eq!(data(db.get(&branch("main"), b"letter").unwrap()), b"later");
    assert!(matches!(
        db.get(&branch("grandchild"), b"letter").unwrap(),
        Cell::Deleted { .. }
    ));
}

#[test]
fn disjoint_same_and_conflicting_changes_have_distinct_decisions() {
    let dir = Space::new();
    let db = dir.open();
    put(&db, "main", "shared", "base");
    db.seal("main", "base").unwrap();
    db.fork("base", "field").unwrap();
    put(&db, "field", "only-source", "edit");
    put(&db, "field", "equal", "");
    put(&db, "main", "equal", "");
    db.write("field", vec![Change::delete(b"shared".as_slice())])
        .unwrap();
    put(&db, "main", "shared", "later");
    let marker = db.freeze("field").unwrap();
    assert_eq!(db.freeze("field").unwrap(), marker);
    let denied = db
        .write("field", vec![Change::put(b"x".as_slice(), b"y".as_slice())])
        .unwrap_err();
    assert_eq!(denied.kind(), Kind::ReadOnly);
    let blocked = db
        .prepare("blocked", "field", "main", Policy::Reject)
        .unwrap();
    assert_eq!(blocked.plan.conflicts(), 1);
    assert_eq!(db.publish("blocked").unwrap_err().kind(), Kind::Conflict);
    assert_eq!(
        db.get(&branch("main"), b"only-source").unwrap(),
        Cell::Missing
    );
    let plan = db
        .prepare("approved", "field", "main", Policy::Source)
        .unwrap();
    assert_eq!(
        plan.plan
            .entries
            .iter()
            .map(|entry| entry.disposition())
            .collect::<Vec<_>>(),
        [
            Disposition::Equivalent,
            Disposition::Apply,
            Disposition::Conflict
        ],
    );
    let receipt = db.publish("approved").unwrap();
    assert_eq!(receipt.writes, 2);
    assert_eq!(
        db.get(&branch("main"), b"shared")
            .unwrap()
            .stamp()
            .unwrap()
            .revision,
        receipt.revision
    );
    assert_eq!(data(db.get(&snap("base"), b"shared").unwrap()), b"base");
}

#[test]
fn source_may_move_but_target_advances_stale_a_prepared_plan() {
    let dir = Space::new();
    let db = dir.open();
    db.seal("main", "initial").unwrap();
    db.fork("initial", "fork").unwrap();
    put(&db, "fork", "a", "first");
    db.prepare("review", "fork", "main", Policy::Source)
        .unwrap();
    put(&db, "fork", "a", "second");
    db.compact().unwrap();
    db.clean().unwrap();
    drop(db);
    let db = dir.open();
    db.publish("review").unwrap();
    assert_eq!(data(db.get(&branch("main"), b"a").unwrap()), b"first");
    db.prepare("stale", "fork", "main", Policy::Source).unwrap();
    put(&db, "main", "elsewhere", "late");
    assert_eq!(db.publish("stale").unwrap_err().kind(), Kind::Stale);
    assert_eq!(data(db.get(&branch("main"), b"a").unwrap()), b"first");
    let seq = db.abort("stale").unwrap();
    assert_eq!(db.abort("stale").unwrap(), seq);
}

#[test]
fn simultaneous_publish_and_durable_retry_return_one_receipt() {
    let dir = Space::new();
    let db = Arc::new(dir.open());
    db.seal("main", "initial").unwrap();
    db.fork("initial", "fork").unwrap();
    put(&db, "fork", "key", "edit");
    db.prepare("request", "fork", "main", Policy::Source)
        .unwrap();
    let barrier = Barrier::new(2);
    let receipts = std::thread::scope(|scope| {
        let a = scope.spawn(|| {
            barrier.wait();
            db.publish("request").unwrap()
        });
        let b = scope.spawn(|| {
            barrier.wait();
            db.publish("request").unwrap()
        });
        (a.join().unwrap(), b.join().unwrap())
    });
    assert_eq!(receipts.0, receipts.1);
    assert_eq!(db.stats().unwrap().revision, receipts.0.revision);
    db.flush().unwrap();
    drop(db);
    let db = dir.open();
    put(&db, "main", "key", "live");
    assert_eq!(db.publish("request").unwrap(), receipts.0);
    assert_eq!(
        db.plan("request").unwrap().status,
        Status::Published(receipts.0)
    );
    assert_eq!(data(db.get(&branch("main"), b"key").unwrap()), b"live");
    let frames = db.journal(0, 32).unwrap().frames;
    assert_eq!(
        frames.iter().filter(|row| row.event == "publish").count(),
        1
    );
}

#[test]
fn simultaneous_reverts_return_one_receipt_and_append_one_frame() {
    let dir = Space::new();
    let db = Arc::new(dir.open());
    db.seal("main", "initial").unwrap();
    db.fork("initial", "fork").unwrap();
    put(&db, "fork", "key", "edit");
    db.prepare("request", "fork", "main", Policy::Source)
        .unwrap();
    let published = db.publish("request").unwrap();
    let barrier = Barrier::new(2);
    let receipts = std::thread::scope(|scope| {
        let a = scope.spawn(|| {
            barrier.wait();
            db.revert("request").unwrap()
        });
        let b = scope.spawn(|| {
            barrier.wait();
            db.revert("request").unwrap()
        });
        (a.join().unwrap(), b.join().unwrap())
    });
    assert_eq!(receipts.0, receipts.1);
    assert_eq!(receipts.0.merge, published.revision);
    assert_eq!(db.stats().unwrap().revision, receipts.0.revision);
    db.flush().unwrap();
    drop(db);
    let db = dir.open();
    assert_eq!(db.revert("request").unwrap(), receipts.0);
    assert_eq!(
        db.plan("request").unwrap().status,
        Status::Reverted(receipts.0)
    );
    assert!(matches!(
        db.get(&branch("main"), b"key").unwrap(),
        Cell::Deleted { .. }
    ));
    let frames = db.journal(0, 32).unwrap().frames;
    assert_eq!(
        frames.iter().filter(|row| row.event == "revert").count(),
        1
    );
}

#[test]
fn scans_and_diffs_page_on_visible_keys_and_keep_explicit_empty_values() {
    let dir = Space::new();
    let db = dir.open();
    put(&db, "main", "a", "base");
    put(&db, "main", "b", "same");
    db.seal("main", "old").unwrap();
    db.fork("old", "cursor").unwrap();
    put(&db, "cursor", "b", "same");
    db.write("cursor", vec![Change::delete(b"a".as_slice())])
        .unwrap();
    put(&db, "cursor", "c", "");
    let old = ReadPoint::Root(snap("old"));
    let cursor = ReadPoint::Root(branch("cursor"));
    let first = db.diff(&old, &cursor, &range(1, None), false).unwrap();
    assert_eq!(first.rows[0].key, b"a");
    let second = db
        .diff(&old, &cursor, &range(1, first.next_after), false)
        .unwrap();
    assert_eq!(second.rows[0].key, b"c");
    assert_eq!(data(second.rows[0].right.clone()), b"");
    assert!(second.next_after.is_none());
    assert_eq!(
        db.diff(&old, &cursor, &range(8, None), true)
            .unwrap()
            .rows
            .len(),
        3
    );
    let read = db
        .scan(
            &branch("cursor"),
            &Range {
                include_deleted: false,
                ..range(1, None)
            },
        )
        .unwrap();
    assert_eq!(read.rows[0].key, b"b");
}

#[test]
fn truncates_incomplete_frames_but_refuses_fully_present_bad_checksums() {
    let dir = Space::new();
    let db = dir.open();
    let revision = put(&db, "main", "key", "stable");
    db.flush().unwrap();
    let stable_size = fs::metadata(dir.0.join("journal.wal")).unwrap().len();
    drop(db);
    let path = dir.0.join("journal.wal");
    let mut journal = OpenOptions::new().append(true).open(&path).unwrap();
    journal.write_all(b"BMFR\x10").unwrap();
    journal.sync_all().unwrap();
    drop(journal);
    let db = dir.open();
    assert_eq!(db.stats().unwrap().wal.torn_bytes, 5);
    assert_eq!(db.stats().unwrap().revision, revision);
    assert_eq!(fs::metadata(&path).unwrap().len(), stable_size);
    drop(db);
    let mut bytes = fs::read(&path).unwrap();
    *bytes.last_mut().unwrap() ^= 0xff;
    fs::write(&path, &bytes).unwrap();
    assert_eq!(
        Database::open(&dir.0, Options::default())
            .err()
            .unwrap()
            .kind(),
        Kind::Corrupt
    );
    assert_eq!(fs::read(&path).unwrap(), bytes);
}

#[test]
fn two_l0_files_compact_to_l1_and_clean_only_inactive_names() {
    let dir = Space::new();
    let db = dir.open();
    put(&db, "main", "key", "v1");
    db.flush().unwrap();
    put(&db, "main", "key", "v2");
    db.flush().unwrap();
    assert_eq!(db.check().unwrap().tables, 2);
    assert_eq!(db.compact().unwrap(), 1);
    let active = db
        .artifacts()
        .unwrap()
        .into_iter()
        .filter(|file| file.active)
        .collect::<Vec<_>>();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].file.level, 1);
    let sentinel = dir.0.join("tables").join("unrelated");
    fs::write(&sentinel, b"unrelated").unwrap();
    assert_eq!(db.clean().unwrap().len(), 2);
    assert!(sentinel.exists());
    assert_eq!(db.check().unwrap().rows, 1);
    drop(db);
    assert_eq!(
        data(dir.open().get(&branch("main"), b"key").unwrap()),
        b"v2"
    );
}

#[test]
fn exclusive_writer_and_nonexistent_id_do_not_mutate_the_wal() {
    let dir = Space::new();
    let db = dir.open();
    assert_eq!(
        Database::open(&dir.0, Options::default())
            .err()
            .unwrap()
            .kind(),
        Kind::Busy
    );
    db.seal("main", "s").unwrap();
    let first = db.fork("s", "reuse").unwrap();
    db.drop_branch("reuse").unwrap();
    let second = db.fork("s", "reuse").unwrap();
    assert_ne!(first.id, second.id);
    let result = db.write_id(first.id, vec![Change::delete(b"irrelevant".as_slice())]);
    assert_eq!(result.unwrap_err().kind(), Kind::Missing);
    assert_eq!(db.stats().unwrap().revision, second.id);
    assert_eq!(
        db.get(&branch("reuse"), b"irrelevant").unwrap(),
        Cell::Missing
    );
}

#[test]
fn revert_restores_prior_state_and_replays_its_receipt() {
    let dir = Space::new();
    let db = dir.open();
    put(&db, "main", "kept", "pre-merge");
    put(&db, "main", "overridden", "before");
    put(&db, "main", "removed", "delete-me");
    db.seal("main", "base").unwrap();
    db.fork("base", "draft").unwrap();
    put(&db, "draft", "overridden", "after");
    put(&db, "draft", "created", "new");
    db.write("draft", vec![Change::delete(b"removed".as_slice())])
        .unwrap();
    db.prepare("merge", "draft", "main", Policy::Source)
        .unwrap();
    let published = db.publish("merge").unwrap();
    assert_eq!(published.writes, 3);
    assert_eq!(data(db.get(&branch("main"), b"created").unwrap()), b"new");
    assert_eq!(
        data(db.get(&branch("main"), b"overridden").unwrap()),
        b"after"
    );

    let reverted = db.revert("merge").unwrap();
    assert_eq!(reverted.merge, published.revision);
    assert_eq!(reverted.target, 0);
    assert_eq!(reverted.writes, 3);
    assert_ne!(reverted.revision, published.revision);
    assert_eq!(db.revert("merge").unwrap(), reverted);

    assert_eq!(
        data(db.get(&branch("main"), b"overridden").unwrap()),
        b"before"
    );
    // A created key cannot lose its appended version, so the revert leaves a
    // tombstone that still reads as absent to live-mode lookup/scan.
    assert!(matches!(
        db.get(&branch("main"), b"created").unwrap(),
        Cell::Deleted { .. }
    ));
    assert_eq!(
        data(db.get(&branch("main"), b"removed").unwrap()),
        b"delete-me"
    );
    assert_eq!(
        data(db.get(&branch("main"), b"kept").unwrap()),
        b"pre-merge"
    );
    assert_eq!(
        db.plan("merge").unwrap().status,
        Status::Reverted(reverted)
    );

    let frames = db.journal(0, 64).unwrap().frames;
    assert_eq!(frames.iter().filter(|row| row.event == "revert").count(), 1);

    db.flush().unwrap();
    db.compact().unwrap();
    db.clean().unwrap();
    drop(db);
    let db = dir.open();
    assert_eq!(db.revert("merge").unwrap(), reverted);
    assert_eq!(
        db.plan("merge").unwrap().status,
        Status::Reverted(reverted)
    );
    assert_eq!(
        data(db.get(&branch("main"), b"overridden").unwrap()),
        b"before"
    );
    // A created key cannot lose its appended version, so the revert leaves a
    // tombstone that still reads as absent to live-mode lookup/scan.
    assert!(matches!(
        db.get(&branch("main"), b"created").unwrap(),
        Cell::Deleted { .. }
    ));
    assert_eq!(
        data(db.get(&branch("main"), b"removed").unwrap()),
        b"delete-me"
    );
    assert_eq!(
        db.journal(0, 64)
            .unwrap()
            .frames
            .iter()
            .filter(|row| row.event == "revert")
            .count(),
        1
    );
    assert_eq!(db.audit(&ReadPoint::Root(branch("main")), &range(64, None)).unwrap().mismatches, 0);
}

#[test]
fn a_later_target_write_on_any_affected_key_blocks_the_whole_revert() {
    let dir = Space::new();
    let db = dir.open();
    db.seal("main", "base").unwrap();
    db.fork("base", "draft").unwrap();
    put(&db, "draft", "alpha", "a1");
    put(&db, "draft", "beta", "b1");
    db.prepare("merge", "draft", "main", Policy::Source)
        .unwrap();
    db.publish("merge").unwrap();
    // A later target write that happens to reproduce the merged value still counts.
    put(&db, "main", "beta", "b1");
    let refused = db.revert("merge").unwrap_err();
    assert_eq!(refused.kind(), Kind::Stale);
    // The refused batch leaves the merged values untouched.
    assert_eq!(data(db.get(&branch("main"), b"alpha").unwrap()), b"a1");
    assert_eq!(data(db.get(&branch("main"), b"beta").unwrap()), b"b1");

    // An unrelated key does not block the revert.
    let dir_ok = Space::new();
    let db_ok = dir_ok.open();
    db_ok.seal("main", "base").unwrap();
    db_ok.fork("base", "draft").unwrap();
    put(&db_ok, "draft", "alpha", "a1");
    db_ok.prepare("merge", "draft", "main", Policy::Source)
        .unwrap();
    db_ok.publish("merge").unwrap();
    put(&db_ok, "main", "elsewhere", "unrelated");
    db_ok.revert("merge").unwrap();
    assert!(matches!(
        db_ok.get(&branch("main"), b"alpha").unwrap(),
        Cell::Deleted { .. }
    ));
    assert_eq!(
        data(db_ok.get(&branch("main"), b"elsewhere").unwrap()),
        b"unrelated"
    );
}

#[test]
fn revert_requires_a_published_merge() {
    let dir = Space::new();
    let db = dir.open();
    db.seal("main", "base").unwrap();
    db.fork("base", "draft").unwrap();
    put(&db, "draft", "alpha", "a1");
    db.prepare("open", "draft", "main", Policy::Source)
        .unwrap();
    assert_eq!(db.revert("open").unwrap_err().kind(), Kind::Stale);

    db.abort("open").unwrap();
    assert_eq!(db.revert("open").unwrap_err().kind(), Kind::Stale);
    assert_eq!(db.revert("absent").unwrap_err().kind(), Kind::Missing);
}

#[test]
fn reverting_an_empty_merge_records_a_receipt_without_advancing() {
    let dir = Space::new();
    let db = dir.open();
    put(&db, "main", "shared", "base");
    db.seal("main", "base").unwrap();
    db.fork("base", "draft").unwrap();
    db.prepare("empty", "draft", "main", Policy::Source)
        .unwrap();
    let published = db.publish("empty").unwrap();
    assert_eq!(published.writes, 0);
    let head_before = db.branch("main").unwrap().view.head().through;
    let reverted = db.revert("empty").unwrap();
    assert_eq!(reverted.writes, 0);
    assert_eq!(reverted.merge, published.revision);
    assert_eq!(db.branch("main").unwrap().view.head().through, head_before);
    assert_eq!(db.revert("empty").unwrap(), reverted);
    assert_eq!(
        db.journal(0, 32)
            .unwrap()
            .frames
            .iter()
            .filter(|row| row.event == "revert")
            .count(),
        1
    );
    drop(db);
    let db = dir.open();
    assert_eq!(db.revert("empty").unwrap(), reverted);
    assert_eq!(data(db.get(&branch("main"), b"shared").unwrap()), b"base");
}
