use std::collections::BTreeMap;
use std::sync::Arc;

use crate::disk::{label, Error, Kind, Result};
use crate::graph::{BranchId, Graph, Revision};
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
pub struct RevertReceipt {
    pub revision: Revision,
    pub target: BranchId,
    pub writes: usize,
    pub merge: Revision,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    Prepared,
    Published(Receipt),
    Aborted(Revision),
    Reverted(RevertReceipt),
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Prepared => "prepared",
            Self::Published(_) => "published",
            Self::Aborted(_) => "aborted",
            Self::Reverted(_) => "reverted",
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

pub enum RevertDecision {
    Already(RevertReceipt),
    Apply {
        target: BranchId,
        merge: Revision,
        changes: Vec<Change>,
    },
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
            Status::Reverted(_) => return Err(Error::new(Kind::Stale, "merge was reverted")),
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

    /// Structural decision for a revert, safe to replay from the WAL.
    ///
    /// The returned changes are a pure function of the published plan, so replay
    /// compares them against the recorded frame. The stricter "no later target
    /// write" gate lives on the live path, where it can see the current history.
    pub fn revert_decision(&self, graph: &Graph, request: &str) -> Result<RevertDecision> {
        let record = self.visit(request)?;
        let receipt = match record.status {
            Status::Published(receipt) => receipt,
            Status::Reverted(receipt) => return Ok(RevertDecision::Already(receipt)),
            Status::Prepared => {
                return Err(Error::new(Kind::Stale, "merge has not been published"))
            }
            Status::Aborted(_) => return Err(Error::new(Kind::Stale, "merge was aborted")),
        };
        let target = graph.require_writable(receipt.target)?;
        let plan = &record.plan;
        if target.id != plan.target_id() {
            return Err(Error::new(
                Kind::Stale,
                "target changed after merge publication",
            ));
        }
        Ok(RevertDecision::Apply {
            target: receipt.target,
            merge: receipt.revision,
            changes: plan.revert_changes(),
        })
    }

    pub fn mark_reverted(&mut self, request: &str, receipt: RevertReceipt) -> Result<()> {
        let record = self
            .requests
            .get_mut(request)
            .ok_or_else(|| Error::corrupt("revert references an absent merge request"))?;
        match record.status {
            Status::Published(published) if published.revision == receipt.merge => (),
            _ => return Err(Error::corrupt("revert does not follow its publication")),
        }
        record.status = Status::Reverted(receipt);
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
