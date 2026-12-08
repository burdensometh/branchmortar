use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use branchmortar::graph::Root;
use branchmortar::merge::{Policy, Status, Verdict};
use branchmortar::tables::{Cell, Change};
use branchmortar::{Database, Kind, Options};

struct Space(PathBuf);

impl Space {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "bm-review-{}-{}",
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

fn verdict_of<'a>(
    record: &'a branchmortar::merge::PlanRecord,
    key: &str,
) -> Option<&'a Verdict> {
    record.decisions.get(key.as_bytes())
}

/// Four conflicts use the three verdicts (target / source / custom), plus an
/// update-versus-delete conflict resolved with the source tombstone. The
/// confirmed verdicts survive a reopen and drive one atomic publish.
#[test]
fn per_key_verdicts_adjudicate_one_plan_and_survive_reopen() {
    let dir = Space::new();
    let db = dir.open();

    put(&db, "main", "k_keep", "base-keep");
    put(&db, "main", "k_take", "base-take");
    put(&db, "main", "k_custom", "base-custom");
    put(&db, "main", "k_del", "base-del");
    db.seal("main", "base").unwrap();
    db.fork("base", "draft").unwrap();

    // Source (draft) edits against the sealed base.
    put(&db, "draft", "k_apply", "source-apply");
    put(&db, "draft", "k_equal", "same");
    put(&db, "draft", "k_keep", "src-keep");
    put(&db, "draft", "k_take", "src-take");
    put(&db, "draft", "k_custom", "src-custom");
    db.write("draft", vec![Change::delete(b"k_del".as_slice())])
        .unwrap();

    // Target (main) accepts concurrent writes.
    let main_keep_rev = put(&db, "main", "k_keep", "main-keep");
    put(&db, "main", "k_take", "main-take");
    put(&db, "main", "k_custom", "main-custom");
    put(&db, "main", "k_del", "main-del");
    put(&db, "main", "k_equal", "same");
    let main_head_before = db.branch("main").unwrap().view.head().through;

    let record = db.prepare("review", "draft", "main", Policy::Review).unwrap();
    assert_eq!(record.plan.conflicts(), 4);
    assert_eq!(record.plan.decided_conflicts(&record.decisions), 0);

    // Nothing is written while conflicts are unresolved.
    let blocked = db.publish("review").unwrap_err();
    assert_eq!(blocked.kind(), Kind::Conflict);
    assert_eq!(db.get(&branch("main"), b"k_apply").unwrap(), Cell::Missing);
    assert_eq!(
        db.branch("main").unwrap().view.head().through,
        main_head_before
    );

    // Adjudicate every conflict item by item; overwrite one choice.
    db.decide("review", b"k_keep", Verdict::Target).unwrap();
    db.decide("review", b"k_take", Verdict::Source).unwrap();
    db.decide(
        "review",
        b"k_custom",
        Verdict::Custom(b"new-custom".to_vec()),
    )
    .unwrap();
    db.decide("review", b"k_del", Verdict::Source).unwrap();
    db.decide(
        "review",
        b"k_custom",
        Verdict::Custom(b"final-custom".to_vec()),
    )
    .unwrap();

    let planned = db.plan("review").unwrap();
    assert_eq!(planned.decisions.len(), 4);
    assert_eq!(verdict_of(&planned, "k_keep"), Some(&Verdict::Target));
    assert_eq!(verdict_of(&planned, "k_take"), Some(&Verdict::Source));
    assert_eq!(
        verdict_of(&planned, "k_custom"),
        Some(&Verdict::Custom(b"final-custom".to_vec()))
    );
    assert_eq!(planned.plan.decided_conflicts(&planned.decisions), 4);
    assert_eq!(planned.plan.pending_conflicts(&planned.decisions).len(), 0);

    // Reopen: confirmed choices are reconstructed from the WAL.
    drop(db);
    let db = dir.open();
    let resumed = db.plan("review").unwrap();
    assert_eq!(resumed.status, Status::Prepared);
    assert_eq!(resumed.decisions.len(), 4);
    assert_eq!(verdict_of(&resumed, "k_keep"), Some(&Verdict::Target));
    assert_eq!(verdict_of(&resumed, "k_take"), Some(&Verdict::Source));
    assert_eq!(
        verdict_of(&resumed, "k_custom"),
        Some(&Verdict::Custom(b"final-custom".to_vec()))
    );
    assert_eq!(verdict_of(&resumed, "k_del"), Some(&Verdict::Source));

    let receipt = db.publish("review").unwrap();
    assert_eq!(receipt.target, 0);
    assert_eq!(receipt.writes, 4);

    // Target verdict leaves the mainline cell (and its stamp) untouched.
    let keep = db.get(&branch("main"), b"k_keep").unwrap();
    assert_eq!(data(keep.clone()), b"main-keep");
    assert_eq!(keep.stamp().unwrap().revision, main_keep_rev);

    // Source verdict adopts the branch cell, including the delete tombstone.
    let take = db.get(&branch("main"), b"k_take").unwrap();
    assert_eq!(data(take.clone()), b"src-take");
    assert_eq!(take.stamp().unwrap().revision, receipt.revision);
    assert!(matches!(
        db.get(&branch("main"), b"k_del").unwrap(),
        Cell::Deleted { stamp } if stamp.revision == receipt.revision
    ));

    // Custom verdict writes the new value at the publish revision.
    let custom = db.get(&branch("main"), b"k_custom").unwrap();
    assert_eq!(data(custom.clone()), b"final-custom");
    assert_eq!(custom.stamp().unwrap().revision, receipt.revision);

    // Automatic source-only and equivalent entries behave as before.
    assert_eq!(
        data(db.get(&branch("main"), b"k_apply").unwrap()),
        b"source-apply"
    );
    assert_eq!(
        data(db.get(&branch("main"), b"k_equal").unwrap()),
        b"same"
    );

    // The sealed base view is immutable.
    assert_eq!(
        data(db.get(&snap("base"), b"k_keep").unwrap()),
        b"base-keep"
    );
    assert_eq!(
        data(db.get(&snap("base"), b"k_del").unwrap()),
        b"base-del"
    );

    // Retrying after another restart returns the same terminal receipt.
    drop(db);
    let db = dir.open();
    assert_eq!(db.publish("review").unwrap(), receipt);
    assert_eq!(
        db.plan("review").unwrap().status,
        Status::Published(receipt)
    );
    assert_eq!(
        data(db.get(&branch("main"), b"k_custom").unwrap()),
        b"final-custom"
    );
}

/// A target advance rejects publication as stale, but the recorded verdicts
/// remain available through PLAN and survive abort.
#[test]
fn stale_target_rejects_publish_but_decisions_remain_viewable() {
    let dir = Space::new();
    let db = dir.open();
    put(&db, "main", "conf", "base");
    db.seal("main", "base").unwrap();
    db.fork("base", "draft").unwrap();
    put(&db, "draft", "conf", "branch");
    put(&db, "main", "conf", "mainline");

    db.prepare("late", "draft", "main", Policy::Review).unwrap();
    db.decide("late", b"conf", Verdict::Target).unwrap();

    // Target gets a new write after preparation.
    put(&db, "main", "intruder", "new-write");

    let stale = db.publish("late").unwrap_err();
    assert_eq!(stale.kind(), Kind::Stale);

    let record = db.plan("late").unwrap();
    assert_eq!(record.status, Status::Prepared);
    assert_eq!(verdict_of(&record, "conf"), Some(&Verdict::Target));
    assert_eq!(data(db.get(&branch("main"), b"conf").unwrap()), b"mainline");
    assert_eq!(
        data(db.get(&branch("main"), b"intruder").unwrap()),
        b"new-write"
    );

    // Abort is idempotent and the verdicts stay inspectable afterwards.
    let seq = db.abort("late").unwrap();
    assert_eq!(db.abort("late").unwrap(), seq);
    let aborted = db.plan("late").unwrap();
    assert_eq!(aborted.status, Status::Aborted(seq));
    assert_eq!(verdict_of(&aborted, "conf"), Some(&Verdict::Target));
    assert_eq!(
        db.decide("late", b"conf", Verdict::Source).unwrap_err().kind(),
        Kind::Stale
    );
}

/// Decision validation covers unknown keys, non-conflict keys, missing
/// requests, value bounds and terminal plans.
#[test]
fn decide_validates_keys_bounds_and_terminal_state() {
    let dir = Space::new();
    let db = dir.open();
    put(&db, "main", "k", "b");
    db.seal("main", "s").unwrap();
    db.fork("s", "d").unwrap();
    put(&db, "d", "k", "src");
    put(&db, "main", "k", "tgt");
    put(&db, "d", "only", "x");

    db.prepare("p", "d", "main", Policy::Review).unwrap();

    assert_eq!(
        db.decide("p", b"nope", Verdict::Target).unwrap_err().kind(),
        Kind::Invalid
    );
    assert_eq!(
        db.decide("p", b"only", Verdict::Target).unwrap_err().kind(),
        Kind::Invalid
    );
    assert_eq!(
        db.decide("missing", b"k", Verdict::Target)
            .unwrap_err()
            .kind(),
        Kind::Missing
    );
    assert_eq!(
        db.decide("p", b"k", Verdict::Custom(vec![0u8; 16_385]))
            .unwrap_err()
            .kind(),
        Kind::Limit
    );

    db.decide("p", b"k", Verdict::Custom(b"ok".to_vec()))
        .unwrap();
    let receipt = db.publish("p").unwrap();
    assert_eq!(receipt.writes, 2);

    assert_eq!(
        db.decide("p", b"k", Verdict::Target).unwrap_err().kind(),
        Kind::Stale
    );
    assert_eq!(db.publish("nope").unwrap_err().kind(), Kind::Missing);
}

/// A custom verdict with an empty payload writes a live empty value, not a
/// tombstone.
#[test]
fn custom_empty_verdict_writes_live_empty_value() {
    let dir = Space::new();
    let db = dir.open();
    put(&db, "main", "k", "base");
    db.seal("main", "s").unwrap();
    db.fork("s", "d").unwrap();
    put(&db, "d", "k", "branch");
    put(&db, "main", "k", "main");
    db.prepare("empty", "d", "main", Policy::Review).unwrap();
    db.decide("empty", b"k", Verdict::Custom(Vec::new()))
        .unwrap();
    let receipt = db.publish("empty").unwrap();
    assert_eq!(receipt.writes, 1);
    match db.get(&branch("main"), b"k").unwrap() {
        Cell::Value { stamp, bytes } => {
            assert!(bytes.is_empty());
            assert_eq!(stamp.revision, receipt.revision);
        }
        other => panic!("expected a live empty value, got {other:?}"),
    }
}

/// Explicit verdicts override the global policy, and a legacy `reject` plan
/// becomes publishable once every conflict is adjudicated.
#[test]
fn verdicts_override_global_policy_and_unblock_reject_plans() {
    let dir = Space::new();
    let db = dir.open();
    put(&db, "main", "k", "base");
    db.seal("main", "s").unwrap();
    db.fork("s", "d").unwrap();
    put(&db, "d", "k", "branch");
    let main_head = put(&db, "main", "k", "mainline");

    // Source policy would adopt the branch; the explicit Target verdict wins
    // and the zero-write publish keeps the target's previous head.
    db.prepare("override", "d", "main", Policy::Source).unwrap();
    db.decide("override", b"k", Verdict::Target).unwrap();
    let receipt = db.publish("override").unwrap();
    assert_eq!(receipt.writes, 0);
    assert_eq!(
        data(db.get(&branch("main"), b"k").unwrap()),
        b"mainline"
    );
    assert_eq!(db.branch("main").unwrap().view.head().through, main_head);

    // The same conflict under reject stays blocked until adjudicated.
    db.prepare("legacy", "d", "main", Policy::Reject).unwrap();
    assert_eq!(
        db.publish("legacy").unwrap_err().kind(),
        Kind::Conflict
    );
    db.decide("legacy", b"k", Verdict::Source).unwrap();
    let receipt = db.publish("legacy").unwrap();
    assert_eq!(receipt.writes, 1);
    assert_eq!(
        data(db.get(&branch("main"), b"k").unwrap()),
        b"branch"
    );
}

/// Source writes that land after preparation never reach the prepared plan.
#[test]
fn source_writes_during_review_keep_prepared_content() {
    let dir = Space::new();
    let db = dir.open();
    db.seal("main", "initial").unwrap();
    db.fork("initial", "fork").unwrap();
    put(&db, "fork", "a", "first");
    db.prepare("move", "fork", "main", Policy::Review).unwrap();
    // The source keeps writing while the review is open.
    put(&db, "fork", "a", "second");
    put(&db, "fork", "b", "late-source");

    // `a` is a source-only apply entry captured at "first"; `b` was never
    // part of the prepared plan.
    let record = db.plan("move").unwrap();
    assert_eq!(record.plan.entries.len(), 1);
    db.publish("move").unwrap();
    assert_eq!(data(db.get(&branch("main"), b"a").unwrap()), b"first");
    assert_eq!(db.get(&branch("main"), b"b").unwrap(), Cell::Missing);
}
