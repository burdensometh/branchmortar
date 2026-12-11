use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::disk::{label, Error, Kind, Result};
use crate::graph::{BranchId, Graph, Revision, View};
use crate::tables::Change;

use super::{Plan, Policy};

const MAX_REQUESTS: usize = 16384;
const MAX_RETAINED_VALUE_BYTES: usize = 96 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Receipt {
    pub revision: Revision,
    pub target: BranchId,
    pub writes: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    Prepared,
    Published(Receipt),
    Aborted(Revision),
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Prepared => "prepared",
            Self::Published(_) => "published",
            Self::Aborted(_) => "aborted",
        }
    }
}

#[derive(Clone, Debug)]
pub struct PlanRecord {
    pub request: String,
    pub made_at: Revision,
    pub plan: Arc<Plan>,
    pub status: Status,
}

pub enum Decision {
    Already(Receipt),
    Apply {
        target: BranchId,
        changes: Vec<Change>,
    },
}

/// Durable progress of repeated installments for one ordered source/target
/// pair. It is derived from the terminal [`Status::Published`] request with
/// the greatest publish revision, so a failed publish or an aborted plan
/// never moves it and replaying the WAL reconstructs it after a restart.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MergeCursor {
    pub source: BranchId,
    pub target: BranchId,
    /// Request whose successful publication established this checkpoint.
    pub request: String,
    /// WAL revision of the terminal publish frame.
    pub publish_revision: Revision,
    /// Head horizon of [`MergeCursor::source_anchor`].
    pub source_through: Revision,
    /// Head horizon of [`MergeCursor::target_base`], i.e. the target head
    /// after the successful publication (or the captured target head when the
    /// merge wrote no keys).
    pub target_through: Revision,
    pub policy: Policy,
    /// Exact source view captured by the successful plan: the source frontier
    /// whose delivered states anchor the next delta window.
    pub source_anchor: View,
    /// Target view immediately after the successful merge completed; the
    /// three-way baseline for the next installment's conflict decisions.
    pub target_base: View,
}

#[derive(Default)]
pub struct Book {
    requests: BTreeMap<String, PlanRecord>,
    value_bytes: usize,
}

impl Book {
    pub fn visit(&self, request: &str) -> Result<&PlanRecord> {
        self.find(request)
            .ok_or_else(|| Error::missing(format!("unknown merge request {request}")))
    }

    pub fn find(&self, request: &str) -> Option<&PlanRecord> {
        self.requests.get(request)
    }

    pub fn list(&self) -> impl Iterator<Item = &PlanRecord> {
        self.requests.values()
    }

    /// Last successful merge checkpoint for an ordered source/target pair.
    ///
    /// Only `Published` records qualify; prepared, aborted and failed plans
    /// are invisible. When several requests for the pair were published, the
    /// one with the greatest terminal publish revision wins.
    pub fn cursor(&self, source: BranchId, target: BranchId) -> Option<MergeCursor> {
        self.requests
            .values()
            .filter_map(|record| {
                let receipt = match record.status {
                    Status::Published(receipt) => receipt,
                    Status::Prepared | Status::Aborted(_) => return None,
                };
                if record.plan.source_id() != source || record.plan.target_id() != target {
                    return None;
                }
                // A non-empty publish advances the target branch to the
                // terminal frame revision; an empty merge keeps its head.
                let target_base = if receipt.writes > 0 {
                    record
                        .plan
                        .target
                        .advance(receipt.revision)
                        .unwrap_or_else(|_| record.plan.target.clone())
                } else {
                    record.plan.target.clone()
                };
                Some((
                    receipt.revision,
                    MergeCursor {
                        source,
                        target,
                        request: record.request.clone(),
                        publish_revision: receipt.revision,
                        source_through: record.plan.source.head().through,
                        target_through: target_base.head().through,
                        policy: record.plan.policy,
                        source_anchor: record.plan.source.clone(),
                        target_base,
                    },
                ))
            })
            .max_by(|left, right| {
                left.0
                    .cmp(&right.0)
                    .then_with(|| left.1.request.cmp(&right.1.request))
            })
            .map(|(_, cursor)| cursor)
    }

    /// Every pair that has at least one successful merge, ordered by IDs.
    pub fn cursors(&self) -> Vec<MergeCursor> {
        let pairs: BTreeSet<(BranchId, BranchId)> = self
            .requests
            .values()
            .filter(|record| matches!(record.status, Status::Published(_)))
            .map(|record| (record.plan.source_id(), record.plan.target_id()))
            .collect();
        pairs
            .into_iter()
            .filter_map(|(source, target)| self.cursor(source, target))
            .collect()
    }

    pub fn verify_new(&self, request: &str, plan: &Plan) -> Result<usize> {
        label(request)?;
        if self.find(request).is_some() {
            return Err(Error::new(Kind::Exists, "merge request ID is already used"));
        }
        if self.requests.len() == MAX_REQUESTS {
            return Err(Error::limit("merge request catalog is full"));
        }
        plan.validate()?;
        let bytes = plan
            .entries
            .iter()
            .map(|entry| {
                let cells = [&entry.base, &entry.source, &entry.target];
                entry.key.len()
                    + cells
                        .iter()
                        .map(|cell| match cell {
                            crate::tables::Cell::Value { bytes, .. } => bytes.len(),
                            _ => 0,
                        })
                        .sum::<usize>()
            })
            .sum::<usize>();
        if self.value_bytes + bytes > MAX_RETAINED_VALUE_BYTES {
            return Err(Error::limit("merge review value budget reached"));
        }
        Ok(bytes)
    }

    pub fn add(&mut self, revision: Revision, request: String, plan: Plan) -> Result<()> {
        self.value_bytes += self.verify_new(&request, &plan)?;
        self.requests.insert(
            request.clone(),
            PlanRecord {
                request,
                made_at: revision,
                plan: Arc::new(plan),
                status: Status::Prepared,
            },
        );
        Ok(())
    }

    pub fn decision(&self, graph: &Graph, request: &str) -> Result<Decision> {
        let record = self.visit(request)?;
        match record.status {
            Status::Published(receipt) => return Ok(Decision::Already(receipt)),
            Status::Aborted(_) => return Err(Error::new(Kind::Stale, "merge was aborted")),
            Status::Prepared => (),
        }
        let plan = &record.plan;
        let target = graph.require_writable(plan.target_id())?;
        if target.view != plan.target {
            return Err(Error::new(
                Kind::Stale,
                "target changed after merge preparation",
            ));
        }
        if plan.policy == Policy::Reject && plan.conflicts() != 0 {
            return Err(Error::new(
                Kind::Conflict,
                "merge plan has unresolved same-key edits",
            ));
        }
        Ok(Decision::Apply {
            target: target.id,
            changes: plan.changes(),
        })
    }

    pub fn mark_published(&mut self, request: &str, receipt: Receipt) -> Result<()> {
        let record = self
            .requests
            .get_mut(request)
            .ok_or_else(|| Error::corrupt("publish references an absent merge request"))?;
        if record.status != Status::Prepared {
            return Err(Error::corrupt("publish repeats a terminal merge request"));
        }
        record.status = Status::Published(receipt);
        Ok(())
    }

    pub fn abort(&mut self, request: &str, revision: Revision) -> Result<()> {
        let record = self
            .requests
            .get_mut(request)
            .ok_or_else(|| Error::missing("unknown merge request"))?;
        if record.status != Status::Prepared {
            return Err(Error::new(
                Kind::Stale,
                "only a prepared plan can be aborted",
            ));
        }
        record.status = Status::Aborted(revision);
        Ok(())
    }
}
