use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};

use branchmortar::engine::{Options, ReadPoint};
use branchmortar::graph::Root;
use branchmortar::merge::{Disposition, Policy, Status};
use branchmortar::tables::{Cell, Change, Range, Stamp};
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

fn write_archive(path: &std::path::Path, name: &str, view: &branchmortar::graph::View, rows: &[(&str, branchmortar::tables::Cell)]) {
    use branchmortar::archive::{ArchiveRow, ArchiveSummary, MAX_FRAME};
    use branchmortar::disk::checksum;
    use branchmortar::disk::Encoder;
    use std::io::Write;
    let mut file = fs::File::create(path).unwrap();
    file.write_all(b"BMARC001").unwrap();
    let mut summary = ArchiveSummary::start();
    let mut previous: Option<Vec<u8>> = None;
    let mut header = Encoder::new();
    header.string(name).unwrap();
    view.encode(&mut header).unwrap();
    let mut frame = |tag: u8, body: &[u8]| {
        let mut payload = vec![tag];
        payload.extend_from_slice(body);
        assert!(payload.len() <= MAX_FRAME);
        file.write_all(&(payload.len() as u32).to_le_bytes()).unwrap();
        file.write_all(&payload).unwrap();
        let crc = checksum(&payload);
        file.write_all(&crc.to_le_bytes()).unwrap();
        crc
    };
    frame(b'H', &header.finish());
    for (key, cell) in rows {
        let row = ArchiveRow {
            key: key.as_bytes().to_vec(),
            cell: cell.clone(),
        };
        row.validate(view, previous.as_deref()).unwrap();
        let crc = frame(b'R', &row.encode().unwrap());
        summary.account(&row, crc).unwrap();
        previous = Some(row.key);
    }
    frame(b'T', &summary.trailer());
}

#[test]
fn import_remaps_foreign_ids_preserves_local_objects_and_forks() {

    let source = Space::new();
    let source_db = source.open();
    put(&source_db, "main", "a", "one");
    put(&source_db, "main", "empty", "");
    source_db.seal("main", "base").unwrap();
    source_db.fork("base", "child").unwrap();
    put(&source_db, "child", "b", "two");
    source_db
        .write("child", vec![Change::delete(b"a".as_slice())])
        .unwrap();
    source_db.seal("child", "deep").unwrap();
    let view = source_db.view(&snap("deep")).unwrap();
    let rows = source_db.scan(&snap("deep"), &range(64, None)).unwrap();

    let target = Space::new();
    let db = target.open();
    put(&db, "main", "a", "local");
    db.seal("main", "deep").unwrap();
    db.fork("deep", "child").unwrap();
    put(&db, "child", "local-only", "keep");
    db.seal("child", "local-deep").unwrap();

    // Build an archive from the source snapshot.
    let archive = target.0.join("deep.bma");
    let mut cells = Vec::new();
    for row in &rows.rows {
        let key = String::from_utf8(row.key.clone()).unwrap();
        cells.push((key, row.cell.clone()));
    }
    let pairs: Vec<(&str, Cell)> = cells.iter().map(|(k, c)| (k.as_str(), c.clone())).collect();
    write_archive(&archive, "deep", &view, &pairs);

    let summary = db.import_archive(&archive, None).unwrap();
    assert_eq!(summary.name, "deep-1");
    assert_eq!(summary.rows, 3);
    // Local snapshot with the same name survives untouched.
    assert_eq!(data(db.get(&snap("deep"), b"a").unwrap()), b"local");
    assert_eq!(
        data(db.get(&branch("child"), b"local-only").unwrap()),
        b"keep"
    );
    // Imported rows keep their three states and source provenance.
    assert!(matches!(
        db.get(&snap("deep-1"), b"a").unwrap(),
        Cell::Deleted { .. }
    ));
    let empty = db.get(&snap("deep-1"), b"empty").unwrap();
    assert!(matches!(&empty, Cell::Value { bytes, .. } if bytes.is_empty()));
    let two = db.get(&snap("deep-1"), b"b").unwrap();
    let Cell::Value { stamp, bytes } = two else {
        panic!("expected value");
    };
    assert_eq!(bytes, b"two");
    // The derived branch tag differs from the local one.
    assert!(stamp.branch != 0);

    // The imported snapshot can be forked and read.
    db.fork("deep-1", "derived").unwrap();
    assert!(matches!(
        db.get(&branch("derived"), b"a").unwrap(),
        Cell::Deleted { .. }
    ));
    assert_eq!(
        data(db.get(&branch("derived"), b"b").unwrap()),
        b"two"
    );

    // A retried import is idempotent.
    let again = db.import_archive(&archive, None).unwrap();
    assert_eq!(again.name, "deep-1");
    assert_eq!(db.imports().unwrap().len(), 1);

    // Local branch still intact after import.
    assert_eq!(data(db.get(&branch("child"), b"local-only").unwrap()), b"keep");
}

#[test]
fn import_rejects_damaged_archive_without_writing() {
    use branchmortar::tables::Cell;
    let source = Space::new();
    let db = source.open();
    put(&db, "main", "k", "v");
    db.seal("main", "s").unwrap();
    let view = db.view(&snap("s")).unwrap();
    let archive = source.0.join("s.bma");
    write_archive(&archive, "s", &view, &[("k", Cell::Value { stamp: Stamp { branch: 0, revision: 1 }, bytes: b"v".to_vec() })]);
    let bytes = fs::read(&archive).unwrap();
    // Flip a byte in the trailing frame: the checksum must reject it.
    let mut damaged = bytes.clone();
    let last = damaged.len() - 1;
    damaged[last] ^= 0x40;
    let damaged_path = source.0.join("damaged.bma");
    fs::write(&damaged_path, &damaged).unwrap();

    let target = Space::new();
    let db = target.open();
    assert_eq!(
        db.import_archive(&damaged_path, None).err().unwrap().kind(),
        Kind::Corrupt
    );
    assert!(db.imports().unwrap().is_empty());
    assert!(db.snapshots().unwrap().is_empty());
    assert_eq!(db.stats().unwrap().revision, 0);
}

#[test]
fn import_before_seal_replays_as_no_snapshot() {
    use branchmortar::tables::Cell;
    let source = Space::new();
    let db = source.open();
    put(&db, "main", "k", "v");
    db.seal("main", "s").unwrap();
    let view = db.view(&snap("s")).unwrap();
    let archive = source.0.join("s.bma");
    write_archive(
        &archive,
        "s",
        &view,
        &[(
            "k",
            Cell::Value {
                stamp: Stamp {
                    branch: 0,
                    revision: 1,
                },
                bytes: b"v".to_vec(),
            },
        )],
    );

    let target = Space::new();
    let db = target.open();
    db.import_archive(&archive, None).unwrap();
    drop(db);

    // Truncate the WAL just before the import-seal frame to model a crash.
    let path = target.0.join("journal.wal");
    let wal = fs::read(&path).unwrap();
    // A frame is BMFR + u32 body size + body + u32 checksum; the event tag is
    // the body's first byte.
    let mut offset = 8;
    let mut seal = None;
    while offset + 12 <= wal.len() {
        let size = u32::from_le_bytes(wal[offset + 4..offset + 8].try_into().unwrap()) as usize;
        // body = u64 WAL revision, then tag, then payload.
        let body = &wal[offset + 8..offset + 8 + size];
        if body[8] == 13 {
            seal = Some(offset);
            break;
        }
        offset += size + 12;
    }
    let seal = seal.expect("import seal frame");
    fs::write(&path, &wal[..seal]).unwrap();

    let db = target.open();
    assert!(db.snapshots().unwrap().is_empty());
    assert!(db.imports().unwrap().is_empty());
    // A clean retry completes the import normally.
    let summary = db.import_archive(&archive, None).unwrap();
    assert_eq!(summary.name, "s");
    assert_eq!(data(db.get(&snap("s"), b"k").unwrap()), b"v");
}
