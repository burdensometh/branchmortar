use crate::disk::{label, Result};
use crate::engine::{Database, ReadPoint};
use crate::graph::{Branch, Snapshot};
use crate::merge::{PlanRecord, Receipt, Status, Verdict};
use crate::tables::{Artifact, Range, Stamp};

use super::protocol::{hex, Reply};
use super::read;

pub fn stats(db: &Database) -> Result<Reply> {
    let value = db.stats()?;
    let mut reply = Reply::ok("stats", [value.revision.to_string()]);
    for (field, content) in [
        ("pid", std::process::id().to_string()),
        ("manifest", value.manifest_generation.to_string()),
        ("persisted", value.persisted_through.to_string()),
        ("active-tables", value.active_tables.to_string()),
        ("pending-rows", value.pending_rows.to_string()),
        ("retained-rows", value.retained_rows.to_string()),
        ("branches", value.branches.to_string()),
        ("snapshots", value.snapshots.to_string()),
        ("plans", value.plans.to_string()),
        ("held", value.held_views.to_string()),
        ("wal-bytes", value.wal.valid_bytes.to_string()),
        ("wal-frames", value.wal.frames.to_string()),
        ("torn-bytes-on-open", value.wal.torn_bytes.to_string()),
        ("poisoned", value.poisoned.to_string()),
    ] {
        reply.row("stat", [field.to_owned(), content])?;
    }
    Ok(reply)
}

fn optional_revision(value: Option<u64>) -> String {
    value.map_or_else(|| "-".to_owned(), |value| value.to_string())
}

pub fn branch_fields(branch: &Branch) -> [String; 5] {
    [
        branch.name.clone(),
        branch.id.to_string(),
        branch.view.head().through.to_string(),
        optional_revision(branch.frozen_at),
        branch.view.layers().len().to_string(),
    ]
}

pub fn snapshot_fields(snapshot: &Snapshot) -> [String; 5] {
    let layer = snapshot.view.head();
    [
        snapshot.name.clone(),
        snapshot.made_at.to_string(),
        layer.branch.to_string(),
        layer.through.to_string(),
        snapshot.view.layers().len().to_string(),
    ]
}

pub fn branches(db: &Database) -> Result<Reply> {
    let branches = db.branches()?;
    let mut reply = Reply::ok("branches", [branches.len().to_string()]);
    for branch in branches {
        reply.row("branch", branch_fields(&branch))?;
    }
    Ok(reply)
}

pub fn snapshots(db: &Database) -> Result<Reply> {
    let snapshots = db.snapshots()?;
    let mut reply = Reply::ok("snapshots", [snapshots.len().to_string()]);
    for snapshot in snapshots {
        reply.row("snapshot", snapshot_fields(&snapshot))?;
    }
    Ok(reply)
}

pub fn receipt_fields(receipt: Receipt) -> [String; 3] {
    [
        receipt.revision.to_string(),
        receipt.target.to_string(),
        receipt.writes.to_string(),
    ]
}

fn plan_fields(record: &PlanRecord) -> [String; 13] {
    let plan = &record.plan;
    let terminal = match record.status {
        Status::Prepared => None,
        Status::Aborted(revision) => Some(revision),
        Status::Published(receipt) => Some(receipt.revision),
    };
    let (decided, pending) = decision_progress(record);
    [
        record.request.clone(),
        record.made_at.to_string(),
        record.status.as_str().to_owned(),
        optional_revision(terminal),
        plan.source_id().to_string(),
        plan.source.head().through.to_string(),
        plan.target_id().to_string(),
        plan.target.head().through.to_string(),
        plan.base.head().through.to_string(),
        plan.policy.as_str().to_owned(),
        plan.conflicts().to_string(),
        decided.to_string(),
        pending.to_string(),
    ]
}

/// `(decided conflicts, conflicts still requiring a verdict)` for the record.
fn decision_progress(record: &PlanRecord) -> (usize, usize) {
    let decided = record.plan.decided_conflicts(&record.decisions);
    let pending = record.plan.pending_conflicts(&record.decisions).len();
    (decided, pending)
}

pub fn prepared(record: &PlanRecord) -> Reply {
    Reply::ok("prepared", plan_fields(record))
}

pub fn decided(record: &PlanRecord, key: &[u8]) -> Reply {
    let verdict = record
        .decisions
        .get(key)
        .expect("a successful DECIDE recorded its verdict");
    let (decided, pending) = decision_progress(record);
    let value = match verdict {
        Verdict::Custom(bytes) => hex(bytes),
        _ => "-".to_owned(),
    };
    Reply::ok(
        "decided",
        [
            record.request.clone(),
            hex(key),
            verdict.choice_str().to_owned(),
            value,
            decided.to_string(),
            pending.to_string(),
            record.plan.conflicts().to_string(),
        ],
    )
}

pub fn plan(record: &PlanRecord, after: Option<Vec<u8>>, limit: usize) -> Result<Reply> {
    let entries = &record.plan.entries;
    let start = after.as_ref().map_or(0, |after| {
        entries.partition_point(|entry| &entry.key <= after)
    });
    let end = start.saturating_add(limit).min(entries.len());
    let next = (end < entries.len()).then(|| entries[end - 1].key.clone());
    let mut reply = Reply::ok(
        "plan",
        plan_fields(record)
            .into_iter()
            .chain([read::heading(&next), entries.len().to_string()]),
    );
    for entry in &entries[start..end] {
        let verdict = record.decisions.get(&entry.key);
        let choice = verdict.map(Verdict::choice_str).unwrap_or("-");
        reply.row(
            "edit",
            [hex(&entry.key), entry.disposition().as_str().to_owned()]
                .into_iter()
                .chain(read::cell_fields(&entry.base))
                .chain(read::cell_fields(&entry.source))
                .chain(read::cell_fields(&entry.target))
                .chain([choice.to_owned()]),
        )?;
        // The full verdict payload (notably a large custom value) travels in
        // its own row so an edit row stays within the reply line budget.
        if let Some(verdict) = verdict {
            let value = match verdict {
                Verdict::Custom(bytes) => hex(bytes),
                _ => "-".to_owned(),
            };
            reply.row(
                "verdict",
                [
                    hex(&entry.key),
                    verdict.choice_str().to_owned(),
                    value,
                ],
            )?;
        }
    }
    Ok(reply)
}

pub fn plans(db: &Database, after: Option<String>, limit: usize) -> Result<Reply> {
    if let Some(after) = &after {
        label(after)?;
    }
    let records = db.plans()?;
    let start = after.as_ref().map_or(0, |after| {
        records.partition_point(|record| &record.request <= after)
    });
    let end = start.saturating_add(limit).min(records.len());
    let next = if end < records.len() {
        records[end - 1].request.as_str()
    } else {
        "-"
    };
    let mut reply = Reply::ok("plans", [next.to_owned(), (end - start).to_string()]);
    for record in &records[start..end] {
        reply.row("merge", plan_fields(record))?;
    }
    Ok(reply)
}

pub fn artifacts(operation: &str, files: Vec<Artifact>) -> Result<Reply> {
    let total = files.iter().map(|file| file.bytes).sum::<u64>();
    let mut reply = Reply::ok(operation, [files.len().to_string(), total.to_string()]);
    for file in files {
        reply.row(
            "file",
            [
                file.name,
                file.file.level.to_string(),
                file.file.generation.to_string(),
                file.bytes.to_string(),
                if file.active { "active" } else { "inactive" }.to_owned(),
            ],
        )?;
    }
    Ok(reply)
}

pub fn check(db: &Database) -> Result<Reply> {
    let tables = db.check()?;
    Ok(Reply::ok(
        "check",
        [
            tables.generation.to_string(),
            tables.through.to_string(),
            tables.tables.to_string(),
            tables.rows.to_string(),
            tables.bytes.to_string(),
        ],
    ))
}

pub fn wal(db: &Database, after: u64, limit: usize) -> Result<Reply> {
    let log = db.journal(after, limit)?;
    let next = if log.more {
        log.frames.last().map(|frame| frame.revision)
    } else {
        None
    };
    let mut reply = Reply::ok(
        "wal",
        [
            optional_revision(next),
            log.report.revision.to_string(),
            log.report.valid_bytes.to_string(),
            log.report.torn_bytes.to_string(),
        ],
    );
    for frame in log.frames {
        reply.row(
            "frame",
            [
                frame.revision.to_string(),
                frame.event.to_owned(),
                frame.offset.to_string(),
                frame.size.to_string(),
            ],
        )?;
    }
    Ok(reply)
}

pub fn audit(db: &Database, point: &ReadPoint, range: &Range) -> Result<Reply> {
    let report = db.audit(point, range)?;
    let mut reply = Reply::ok(
        "audit",
        [
            report.wal.revision.to_string(),
            report.wal.valid_bytes.to_string(),
            report.tables.generation.to_string(),
            report.mismatches.to_string(),
        ],
    );
    for layer in report.layers {
        reply.row(
            "audit-layer",
            [
                layer.layer.branch.to_string(),
                layer.layer.through.to_string(),
                layer.expected_rows.to_string(),
                layer.actual_rows.to_string(),
                layer.mismatches.to_string(),
            ],
        )?;
    }
    for difference in report.examples {
        reply.row(
            "audit-mismatch",
            [
                difference.layer.branch.to_string(),
                difference.layer.through.to_string(),
                hex(&difference.key),
                stamp_text(difference.expected),
                stamp_text(difference.actual),
            ],
        )?;
    }
    Ok(reply)
}

fn stamp_text(value: Option<Stamp>) -> String {
    value.map_or_else(
        || "-".to_owned(),
        |stamp| format!("{}:{}", stamp.branch, stamp.revision),
    )
}

pub fn help() -> Result<Reply> {
    let mut reply = Reply::ok("help", []);
    for syntax in [
        "PING",
        "STATS",
        "BRANCHES",
        "SNAPSHOTS",
        "VIEW SUBJECT",
        "GET SUBJECT KEY",
        "TRACE SUBJECT KEY",
        "SCAN SUBJECT START END AFTER LIMIT live|all",
        "DIFF LEFT RIGHT START END AFTER LIMIT content|revision",
        "HOLD ROOT",
        "RELEASE PIN",
        "SEAL BRANCH SNAPSHOT",
        "FORK SNAPSHOT BRANCH",
        "FREEZE BRANCH",
        "DROP-BRANCH BRANCH",
        "DROP-SNAPSHOT SNAPSHOT",
        "PUT BRANCH KEY VALUE",
        "DELETE BRANCH KEY",
        "BEGIN BRANCH",
        "SET KEY VALUE",
        "UNSET KEY",
        "STAGED",
        "COMMIT",
        "DISCARD",
        "PREPARE REQUEST SOURCE TARGET reject|source|target|review",
        "DECIDE REQUEST KEY target|source|custom HEX",
        "PLAN REQUEST AFTER LIMIT",
        "PLANS AFTER LIMIT",
        "PUBLISH REQUEST",
        "ABORT REQUEST",
        "FLUSH",
        "COMPACT",
        "CLEAN",
        "ARTIFACTS",
        "CHECK",
        "WAL AFTER LIMIT",
        "AUDIT SUBJECT START END",
        "BYE",
    ] {
        reply.row("syntax", [syntax.to_owned()])?;
    }
    Ok(reply)
}
