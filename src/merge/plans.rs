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
pub enum Status {
    Prepared,
    Published(Receipt),
    Closed(Receipt),
    Aborted(Revision),
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Prepared => "prepared",
            Self::Published(_) => "published",
            Self::Closed(_) => "closed",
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

pub enum CloseDecision {
    Already(Receipt),
    Apply {
        target: BranchId,
        source: BranchId,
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
            Status::Published(receipt) | Status::Closed(receipt) => {
                return Ok(Decision::Already(receipt))
            }
            Status::Aborted(_) => return Err(Error::new(Kind::Stale, "merge was aborted")),
            Status::Prepared => (),
        }
        let (target, changes) = Self::pending(graph, record)?;
        Ok(Decision::Apply { target, changes })
    }

    pub fn close_decision(&self, graph: &Graph, request: &str) -> Result<CloseDecision> {
        let record = self.visit(request)?;
        match record.status {
            Status::Closed(receipt) => return Ok(CloseDecision::Already(receipt)),
            Status::Published(_) => {
                return Err(Error::new(
                    Kind::Stale,
                    "merge was already published without closing the source",
                ))
            }
            Status::Aborted(_) => return Err(Error::new(Kind::Stale, "merge was aborted")),
            Status::Prepared => (),
        }
        let source = record.plan.source_id();
        let current = graph.branch_by_id(source).map_err(|_| {
            Error::new(
                Kind::Stale,
                "source branch was retired after merge preparation",
            )
        })?;
        if current.view != record.plan.source {
            return Err(Error::new(
                Kind::Stale,
                "source changed after merge preparation",
            ));
        }
        let (target, changes) = Self::pending(graph, record)?;
        Ok(CloseDecision::Apply {
            target,
            source,
            changes,
        })
    }

    fn pending(graph: &Graph, record: &PlanRecord) -> Result<(BranchId, Vec<Change>)> {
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
        Ok((target.id, plan.changes()))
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

    pub fn mark_closed(&mut self, request: &str, receipt: Receipt) -> Result<()> {
        let record = self
            .requests
            .get_mut(request)
            .ok_or_else(|| Error::corrupt("close references an absent merge request"))?;
        if record.status != Status::Prepared {
            return Err(Error::corrupt("close repeats a terminal merge request"));
        }
        record.status = Status::Closed(receipt);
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
