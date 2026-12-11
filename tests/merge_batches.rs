//! Repeated field-branch installments: persisted merge progress and windowed
//! conflict decisions.
//!
//! These tests pin the behaviour described by the multi-batch merge contract:
//! the second and later preparations only carry source edits made after the
//! last successful publication, already-processed writes never reappear as
//! conflicts, simultaneous edits inside the window still conflict, and failed
//! or aborted plans never advance the checkpoint (which survives restart).

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use branchmortar::engine::Database;
use branchmortar::graph::Root;
use branchmortar::merge::{Disposition, PlanKind, Policy, Status};
use branchmortar::tables::{Cell, Change};
use branchmortar::{Kind, Options};

struct Space(PathBuf);

impl Space {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "bm-batch-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn open(&self) -> Database {
        Database::open(&self.0, Options::default()).unwrap()
    }

    fn reopen(&self) -> Database {
        Database::open(&self.0, Options::default()).unwrap()
    }
}

impl Drop for Space {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn branch(name: &str) -> Root {
    Root::Branch(name.to_owned())
}

fn put(db: &Database, name: &str, key: &str, data: &str) -> u64 {
    db.write(name, vec![Change::put(key.as_bytes(), data.as_bytes())])
        .unwrap()
}

fn value(cell: &Cell) -> Vec<u8> {
    match cell {
        Cell::Value { bytes, .. } => bytes.clone(),
        other => panic!("expected a value, got {other:?}"),
    }
}

fn setup_fork(db: &Database) {
    put(db, "main", "k", "base");
    db.seal("main", "fb").unwrap();
    db.fork("fb", "field").unwrap();
}

fn dispositions(record: &branchmortar::merge::PlanRecord) -> Vec<Disposition> {
    record
        .plan
        .entries
        .iter()
        .map(|entry| entry.disposition())
        .collect()
}

#[test]
fn second_installment_delivers_only_new_source_edits_and_preserves_main_tweaks() {
    let space = Space::new();
    let db = space.open();
    setup_fork(&db);

    // First successful installment delivers k=v1.
    put(&db, "field", "k", "v1");
    let first = db.prepare("m1", "field", "main", Policy::Source).unwrap();
    assert_eq!(first.plan.kind, PlanKind::Full);
    let receipt1 = db.publish("m1").unwrap();
    assert_eq!(receipt1.writes, 1);
    assert_eq!(value(&db.get(&branch("main"), b"k").unwrap()), b"v1");

    let cursor = db.merge_cursor("field", "main").unwrap().expect("cursor");
    assert_eq!(cursor.request, "m1");
    assert_eq!(cursor.publish_revision, receipt1.revision);
    assert_eq!(cursor.source_through, first.plan.source.head().through);

    // Main keeps editing the already-delivered key after the merge.
    put(&db, "main", "k", "main-tweak");
    // The field branch makes one genuinely new edit on another key.
    put(&db, "field", "other", "new");

    // The next preparation is automatically incremental against m1.
    let second = db.prepare("m2", "field", "main", Policy::Source).unwrap();
    assert_eq!(second.plan.kind, PlanKind::Incremental);
    assert_eq!(second.plan.since.as_deref(), Some("m1"));
    assert_eq!(
        second
            .plan
            .entries
            .iter()
            .map(|entry| entry.key.as_slice())
            .collect::<Vec<_>>(),
        [b"other".as_slice()]
    );
    assert_eq!(dispositions(&second), [Disposition::Apply]);
    assert_eq!(second.plan.conflicts(), 0);

    let receipt2 = db.publish("m2").unwrap();
    assert_eq!(receipt2.writes, 1);
    // Main's post-merge edit to the delivered key is untouched.
    assert_eq!(value(&db.get(&branch("main"), b"k").unwrap()), b"main-tweak");
    assert_eq!(value(&db.get(&branch("main"), b"other").unwrap()), b"new");

    let cursor = db.merge_cursor("field", "main").unwrap().expect("cursor");
    assert_eq!(cursor.request, "m2");
    assert_eq!(cursor.publish_revision, receipt2.revision);
    assert_eq!(db.merge_cursors().unwrap().len(), 1);
}

#[test]
fn simultaneous_window_edits_to_same_key_still_conflict_and_block() {
    let space = Space::new();
    let db = space.open();
    setup_fork(&db);
    put(&db, "field", "k", "v1");
    db.prepare("m1", "field", "main", Policy::Source).unwrap();
    let receipt1 = db.publish("m1").unwrap();
    assert_eq!(value(&db.get(&branch("main"), b"k").unwrap()), b"v1");

    // Both sides change k after the first successful merge.
    put(&db, "main", "k", "main2");
    put(&db, "field", "k", "v2");

    let blocked = db.prepare("m2", "field", "main", Policy::Reject).unwrap();
    assert_eq!(blocked.plan.kind, PlanKind::Incremental);
    assert_eq!(blocked.plan.since.as_deref(), Some("m1"));
    assert_eq!(blocked.plan.entries.len(), 1);
    let entry = &blocked.plan.entries[0];
    assert_eq!(entry.key, b"k");
    assert_eq!(entry.disposition(), Disposition::Conflict);
    // The window baseline is the target state left by m1 (the delivered v1).
    assert_eq!(value(&entry.base), b"v1");
    assert_eq!(value(&entry.source), b"v2");
    assert_eq!(value(&entry.target), b"main2");
    assert_eq!(blocked.plan.conflicts(), 1);

    // A rejecting publish fails and writes nothing: main keeps the operator's
    // own concurrent edit (main2) instead of being rolled back or overwritten.
    let error = db.publish("m2").unwrap_err();
    assert_eq!(error.kind(), Kind::Conflict);
    assert_eq!(value(&db.get(&branch("main"), b"k").unwrap()), b"main2");

    // The failed plan does not advance the checkpoint.
    let cursor = db.merge_cursor("field", "main").unwrap().expect("cursor");
    assert_eq!(cursor.request, "m1");
    assert_eq!(cursor.publish_revision, receipt1.revision);

    // Abandoning the prepared plan also leaves progress at m1.
    let abort_revision = db.abort("m2").unwrap();
    assert_eq!(db.abort("m2").unwrap(), abort_revision);
    assert!(matches!(
        db.plan("m2").unwrap().status,
        Status::Aborted(_)
    ));
    assert_eq!(
        db.merge_cursor("field", "main")
            .unwrap()
            .unwrap()
            .request,
        "m1"
    );

    // A fresh resolving request is still computed from the last success (m1),
    // not from the aborted m2 plan.
    let resolved = db.prepare("m3", "field", "main", Policy::Source).unwrap();
    assert_eq!(resolved.plan.since.as_deref(), Some("m1"));
    assert_eq!(resolved.plan.entries.len(), 1);
    assert_eq!(resolved.plan.entries[0].disposition(), Disposition::Conflict);
    let receipt3 = db.publish("m3").unwrap();
    assert_eq!(receipt3.writes, 1);
    assert_eq!(value(&db.get(&branch("main"), b"k").unwrap()), b"v2");
    assert_eq!(
        db.merge_cursor("field", "main")
            .unwrap()
            .unwrap()
            .request,
        "m3"
    );
}

#[test]
fn cursor_survives_restart_without_flush_and_replays_incremental_plans() {
    let space = Space::new();
    {
        let db = space.open();
        setup_fork(&db);
        put(&db, "field", "k", "v1");
        db.prepare("m1", "field", "main", Policy::Source).unwrap();
        db.publish("m1").unwrap();
        put(&db, "main", "k", "main-tweak");
        put(&db, "field", "other", "new");
        db.prepare("m2", "field", "main", Policy::Source).unwrap();
        // Intentionally do not flush: the WAL is the only durable state.
    }

    // Reopen: the cursor and the prepared m2 plan are reconstructed from WAL.
    let db = space.reopen();
    let cursor = db.merge_cursor("field", "main").unwrap().expect("cursor");
    assert_eq!(cursor.request, "m1");
    assert_eq!(cursor.source_through, cursor.source_anchor.head().through);
    assert_eq!(cursor.target_through, cursor.target_base.head().through);

    // The prepared incremental plan survived replay and still applies only
    // the genuinely new key.
    let m2 = db.plan("m2").unwrap();
    assert_eq!(m2.plan.kind, PlanKind::Incremental);
    assert_eq!(
        m2.plan
            .entries
            .iter()
            .map(|e| e.key.as_slice())
            .collect::<Vec<_>>(),
        [b"other".as_slice()]
    );
    let receipt2 = db.publish("m2").unwrap();
    assert_eq!(receipt2.writes, 1);
    assert_eq!(value(&db.get(&branch("main"), b"k").unwrap()), b"main-tweak");
    assert_eq!(value(&db.get(&branch("main"), b"other").unwrap()), b"new");

    // A third installment with a real window conflict works after restart.
    put(&db, "main", "k", "main3");
    put(&db, "field", "k", "v3");
    db.prepare("m3", "field", "main", Policy::Source).unwrap();
    let m3 = db.plan("m3").unwrap();
    assert_eq!(m3.plan.since.as_deref(), Some("m2"));
    assert_eq!(m3.plan.entries[0].disposition(), Disposition::Conflict);
    db.publish("m3").unwrap();
    drop(db);

    // Second restart continues from the latest successful merge (m3).
    let db = space.reopen();
    assert_eq!(
        db.merge_cursor("field", "main")
            .unwrap()
            .unwrap()
            .request,
        "m3"
    );
    assert_eq!(value(&db.get(&branch("main"), b"k").unwrap()), b"v3");
}

#[test]
fn cursor_survives_flush_and_compaction_checkpoint() {
    let space = Space::new();
    let db = space.open();
    setup_fork(&db);
    put(&db, "field", "k", "v1");
    db.prepare("m1", "field", "main", Policy::Source).unwrap();
    db.publish("m1").unwrap();
    put(&db, "field", "later", "x");
    db.flush().unwrap();
    db.compact().unwrap();
    db.clean().unwrap();
    drop(db);

    let db = space.reopen();
    assert_eq!(
        db.merge_cursor("field", "main")
            .unwrap()
            .unwrap()
            .request,
        "m1"
    );
    let next = db
        .prepare("m2", "field", "main", Policy::Source)
        .unwrap();
    assert_eq!(next.plan.kind, PlanKind::Incremental);
    assert_eq!(
        next.plan
            .entries
            .iter()
            .map(|e| e.key.as_slice())
            .collect::<Vec<_>>(),
        [b"later".as_slice()]
    );
    db.publish("m2").unwrap();
    assert_eq!(value(&db.get(&branch("main"), b"later").unwrap()), b"x");
}

#[test]
fn explicit_full_mode_keeps_legacy_fork_base_semantics() {
    let space = Space::new();
    let db = space.open();
    setup_fork(&db);
    put(&db, "field", "k", "v1");
    db.prepare("m1", "field", "main", Policy::Source).unwrap();
    db.publish("m1").unwrap();
    put(&db, "main", "k", "main-tweak");

    // Auto mode is incremental and drops the processed key.
    let auto = db.prepare("auto", "field", "main", Policy::Source).unwrap();
    assert_eq!(auto.plan.kind, PlanKind::Incremental);
    assert!(auto.plan.entries.is_empty());

    // Forcing full mode re-diffs against the original fork base: k is an
    // old source write that now clashes with the main edit.
    let full = db
        .prepare_full("full", "field", "main", Policy::Source)
        .unwrap();
    assert_eq!(full.plan.kind, PlanKind::Full);
    assert_eq!(full.plan.since, None);
    assert_eq!(full.plan.source_anchor, None);
    assert_eq!(full.plan.entries.len(), 1);
    assert_eq!(full.plan.entries[0].key, b"k");
    assert_eq!(value(&full.plan.entries[0].base), b"base");
    assert_eq!(full.plan.entries[0].disposition(), Disposition::Conflict);
}

#[test]
fn target_policy_resolution_is_the_window_base_for_next_installment() {
    let space = Space::new();
    let db = space.open();
    setup_fork(&db);
    // First merge is a conflict explicitly resolved in favor of main.
    put(&db, "field", "k", "f1");
    put(&db, "main", "k", "m1");
    let first = db.prepare("m1", "field", "main", Policy::Target).unwrap();
    assert_eq!(first.plan.conflicts(), 1);
    let receipt1 = db.publish("m1").unwrap();
    assert_eq!(receipt1.writes, 0);
    assert_eq!(value(&db.get(&branch("main"), b"k").unwrap()), b"m1");

    // Only the field moves again in the next window; main stays at m1, which
    // is exactly the target boundary left by the successful m1 merge.
    put(&db, "field", "k", "f2");
    let second = db.prepare("m2", "field", "main", Policy::Source).unwrap();
    assert_eq!(second.plan.kind, PlanKind::Incremental);
    assert_eq!(second.plan.entries.len(), 1);
    assert_eq!(second.plan.entries[0].disposition(), Disposition::Apply);
    assert_eq!(value(&second.plan.entries[0].base), b"m1");
    let receipt2 = db.publish("m2").unwrap();
    assert_eq!(receipt2.writes, 1);
    assert_eq!(value(&db.get(&branch("main"), b"k").unwrap()), b"f2");
    assert_eq!(
        db.merge_cursor("field", "main")
            .unwrap()
            .unwrap()
            .request,
        "m2"
    );
}

#[test]
fn content_identical_rewrite_does_not_reopen_the_key_and_empty_merge_advances() {
    let space = Space::new();
    let db = space.open();
    setup_fork(&db);
    put(&db, "field", "k", "same");
    db.prepare("m1", "field", "main", Policy::Source).unwrap();
    db.publish("m1").unwrap();

    // A new revision with identical content is not a real content change.
    put(&db, "field", "k", "same");
    let empty = db.prepare("m2", "field", "main", Policy::Source).unwrap();
    assert_eq!(empty.plan.kind, PlanKind::Incremental);
    assert!(empty.plan.entries.is_empty());
    let receipt2 = db.publish("m2").unwrap();
    assert_eq!(receipt2.writes, 0);
    // The successful empty terminal merge still moves the checkpoint forward
    // to the captured source frontier.
    let cursor = db.merge_cursor("field", "main").unwrap().unwrap();
    assert_eq!(cursor.request, "m2");
    assert_eq!(cursor.source_through, empty.plan.source.head().through);

    // A subsequent genuine edit is delivered from the new frontier.
    put(&db, "field", "k", "changed");
    let third = db.prepare("m3", "field", "main", Policy::Source).unwrap();
    assert_eq!(third.plan.since.as_deref(), Some("m2"));
    assert_eq!(third.plan.entries.len(), 1);
    assert_eq!(third.plan.entries[0].disposition(), Disposition::Apply);
    db.publish("m3").unwrap();
    assert_eq!(value(&db.get(&branch("main"), b"k").unwrap()), b"changed");
}

#[test]
fn idempotent_prepare_returns_the_same_incremental_record() {
    let space = Space::new();
    let db = space.open();
    setup_fork(&db);
    put(&db, "field", "k", "v1");
    db.prepare("m1", "field", "main", Policy::Source).unwrap();
    db.publish("m1").unwrap();
    put(&db, "field", "k", "v2");
    let first = db.prepare("m2", "field", "main", Policy::Source).unwrap();
    let second = db.prepare("m2", "field", "main", Policy::Source).unwrap();
    assert_eq!(first.request, second.request);
    assert_eq!(first.plan, second.plan);
    assert_eq!(first.status, second.status);
    // A reused request ID with different policy is a catalog conflict.
    assert_eq!(
        db.prepare("m2", "field", "main", Policy::Reject)
            .unwrap_err()
            .kind(),
        Kind::Exists
    );
}
