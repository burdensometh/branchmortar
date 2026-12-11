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
fn offline_branch_frees_its_name_but_stays_recoverable() {
    let dir = Space::new();
    let db = dir.open();
    put(&db, "main", "seed", "base");
    db.seal("main", "base").unwrap();
    let original = db.fork("base", "recoverable").unwrap();
    let branch_id = original.id;
    put(&db, "recoverable", "doc", "last");
    let token = db.retire("recoverable").unwrap();
    assert_eq!(db.branch("recoverable").unwrap_err().kind(), Kind::Missing);
    assert_eq!(db.stats().unwrap().offline, 1);

    // The original name is free and a fresh fork can claim it under a new identity.
    let reused = db.fork("base", "recoverable").unwrap();
    assert_ne!(reused.id, branch_id);

    // Restore the retired identity under a still-free name, preserving ID and last revision.
    let restored = db.restore(token, Some("recoverable-back")).unwrap();
    assert_eq!(restored.id, branch_id);
    assert_eq!(
        data(db.get(&branch("recoverable-back"), b"doc").unwrap()),
        b"last"
    );
    assert_ne!(restored.id, reused.id);

    // The restored identity persists across a reopen.
    assert_eq!(db.stats().unwrap().offline, 0);
    drop(db);
    let db = dir.open();
    assert_eq!(
        data(db.get(&branch("recoverable-back"), b"doc").unwrap()),
        b"last"
    );
    // The reused name belongs to the fresh fork, which never saw the retired edit.
    assert_eq!(db.get(&branch("recoverable"), b"doc").unwrap(), Cell::Missing);
}

#[test]
fn a_free_name_can_be_reused_and_restore_prefers_the_original() {
    let dir = Space::new();
    let db = dir.open();
    db.seal("main", "s").unwrap();
    db.fork("s", "kept").unwrap();
    put(&db, "kept", "k", "v");
    let token = db.retire("kept").unwrap();
    // Nothing else claimed the name, so it is still free for a fresh branch.
    let fresh = db.fork("s", "kept").unwrap();
    // Restoring the retired identity must then choose a different, free name.
    assert_eq!(
        db.restore(token, Some("kept")).unwrap_err().kind(),
        Kind::Exists,
        "a name already owned by a live branch cannot host the restored identity"
    );
    let restored = db.restore(token, Some("kept-again")).unwrap();
    assert_eq!(data(db.get(&branch("kept-again"), b"k").unwrap()), b"v");
    assert!(restored.writable());
    assert_ne!(fresh.id, restored.id);
}

#[test]
fn a_frozen_branch_returns_frozen_after_restore() {
    let dir = Space::new();
    let db = dir.open();
    db.seal("main", "s").unwrap();
    db.fork("s", "cold").unwrap();
    put(&db, "cold", "k", "v");
    db.freeze("cold").unwrap();
    let token = db.retire("cold").unwrap();
    let restored = db.restore(token, Some("cold-warm")).unwrap();
    assert!(!restored.writable());
    assert_eq!(
        db.write("cold-warm", vec![Change::put(b"k".as_slice(), b"x".as_slice())])
            .unwrap_err()
            .kind(),
        Kind::ReadOnly
    );
}

#[test]
fn purge_invalidates_credentials_and_releases_exclusive_history() {
    let dir = Space::new();
    let db = dir.open();
    put(&db, "main", "shared", "main");
    db.seal("main", "base").unwrap();
    db.fork("base", "doomed").unwrap();
    put(&db, "doomed", "doomed-only", "gone");
    put(&db, "main", "main-late", "kept");
    let token = db.retire("doomed").unwrap();
    db.flush().unwrap();
    let retained_before = db.stats().unwrap().retained_rows;
    db.purge(token).unwrap();
    assert_eq!(
        db.restore(token, Some("doomed")).unwrap_err().kind(),
        Kind::Missing,
        "purged recovery credentials must be invalid"
    );
    assert_eq!(
        db.purge(token).unwrap_err().kind(),
        Kind::Missing,
        "a purged credential cannot be used again"
    );
    assert_eq!(db.stats().unwrap().offline, 0);

    // Purge itself compacts away the exclusive history while shared data stays readable.
    let retained_after = db.stats().unwrap().retained_rows;
    assert!(
        retained_after < retained_before,
        "purge must release the offline branch's exclusive history ({retained_before} -> {retained_after})"
    );
    assert_eq!(data(db.get(&branch("main"), b"shared").unwrap()), b"main");
    assert_eq!(data(db.get(&branch("main"), b"main-late").unwrap()), b"kept");
    assert_eq!(db.get(&branch("main"), b"doomed-only").unwrap(), Cell::Missing);
    db.clean().unwrap();
    drop(db);
    let db = dir.open();
    assert_eq!(data(db.get(&branch("main"), b"shared").unwrap()), b"main");
    assert_eq!(db.get(&branch("main"), b"doomed-only").unwrap(), Cell::Missing);
}

#[test]
fn offline_history_stays_readable_through_a_held_reader_until_purge() {
    let dir = Space::new();
    let db = dir.open();
    put(&db, "main", "k", "v0");
    db.seal("main", "s").unwrap();
    db.fork("s", "reader").unwrap();
    put(&db, "reader", "only", "value");
    let (pin, _) = db.pin(&branch("reader")).unwrap();
    let token = db.retire("reader").unwrap();
    db.compact().unwrap();
    // A held view still pins the offline identity's version.
    assert_eq!(data(db.get_pinned(pin, b"only").unwrap()), b"value");
    assert_eq!(data(db.get(&snap("s"), b"k").unwrap()), b"v0");
    db.release(pin).unwrap();
    // With the only reader gone, purge reclaims the exclusive history in one step.
    db.purge(token).unwrap();
    assert_eq!(db.get(&branch("main"), b"only").unwrap(), Cell::Missing);
}

#[test]
fn offline_identity_survives_restart_and_reuses_its_id() {
    let dir = Space::new();
    let db = dir.open();
    db.seal("main", "s").unwrap();
    let original = db.fork("s", "durable").unwrap();
    put(&db, "durable", "k", "v");
    let token = db.retire("durable").unwrap();
    drop(db);
    let db = dir.open();
    let listed = db.offline().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].token, token);
    assert_eq!(listed[0].id, original.id);
    let restored = db.restore(token, Some("durable")).unwrap();
    assert_eq!(restored.id, original.id);
    assert_eq!(data(db.get(&branch("durable"), b"k").unwrap()), b"v");
}

#[test]
fn offline_requires_a_non_main_branch_and_rejects_ghost_names() {
    let dir = Space::new();
    let db = dir.open();
    assert_eq!(db.retire("main").unwrap_err().kind(), Kind::Invalid);
    assert_eq!(db.restore(branchmortar::graph::Token(1), Some("nope")).unwrap_err().kind(), Kind::Missing);
    assert_eq!(db.purge(branchmortar::graph::Token(99)).unwrap_err().kind(), Kind::Missing);
    db.seal("main", "s").unwrap();
    let original = db.fork("s", "gone").unwrap();
    let token = db.retire("gone").unwrap();
    assert_eq!(db.branch("gone").unwrap_err().kind(), Kind::Missing);
    // A retired identity is not a merge source and is not addressable by name.
    assert_eq!(
        db.write("gone", vec![Change::put(b"x".as_slice(), b"y".as_slice())])
            .unwrap_err()
            .kind(),
        Kind::Missing
    );
    let restored = db.restore(token, Some("back")).unwrap();
    assert_eq!(restored.id, original.id);
    assert!(!db.offline().unwrap().iter().any(|retired| retired.id == original.id));
}

#[test]
fn restore_without_a_name_reclaims_the_original_when_it_is_free() {
    let dir = Space::new();
    let db = dir.open();
    db.seal("main", "s").unwrap();
    db.fork("s", "auto").unwrap();
    put(&db, "auto", "k", "v");
    let token = db.retire("auto").unwrap();
    let restored = db.restore(token, None).unwrap();
    assert_eq!(restored.name, "auto");
    assert_eq!(data(db.get(&branch("auto"), b"k").unwrap()), b"v");
    // Now the name is taken again, so an unnamed restore must refuse rather than overwrite.
    let token = db.retire("auto").unwrap();
    db.fork("s", "auto").unwrap();
    assert_eq!(db.restore(token, None).unwrap_err().kind(), Kind::Exists);
}

#[test]
fn purge_keeps_history_shared_with_a_snapshot_or_descendant_readable() {
    let dir = Space::new();
    let db = dir.open();
    put(&db, "main", "m", "base");
    db.seal("main", "root").unwrap();
    db.fork("root", "victim").unwrap();
    put(&db, "victim", "v", "kept-by-snapshot");
    db.seal("victim", "keep").unwrap();
    db.fork("keep", "heir").unwrap();
    let token = db.retire("victim").unwrap();
    db.purge(token).unwrap();
    // The snapshot and the descendant both reach the retired branch's layer, so its stored
    // version must survive the purge's compaction.
    assert_eq!(data(db.get(&snap("keep"), b"v").unwrap()), b"kept-by-snapshot");
    assert_eq!(data(db.get(&branch("heir"), b"v").unwrap()), b"kept-by-snapshot");
    assert_eq!(db.restore(token, Some("x")).unwrap_err().kind(), Kind::Missing);
    db.clean().unwrap();
    drop(db);
    let db = dir.open();
    assert_eq!(data(db.get(&snap("keep"), b"v").unwrap()), b"kept-by-snapshot");
    assert_eq!(data(db.get(&branch("heir"), b"v").unwrap()), b"kept-by-snapshot");
}
