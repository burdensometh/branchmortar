use std::collections::BTreeMap;
use std::sync::Arc;

use crate::disk::{label, Error, Kind, Result};
use crate::graph::{BranchId, Graph, Revision};
use crate::tables::Change;

use super::{Disposition, Plan, Verdict};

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
    /// Latest verdict per conflict key. Decisions are durable in the WAL and
    /// survive daemon restart; replacing a verdict overwrites the entry.
    pub decisions: BTreeMap<Vec<u8>, Verdict>,
}

pub enum Decision {
    Already(Receipt),
    Apply {
        target: BranchId,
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
                decisions: BTreeMap::new(),
            },
        );
        Ok(())
    }

    /// Validate a per-key verdict without mutating the book. Used before the
    /// durable `Decide` WAL frame is appended.
    pub fn validate_decision(
        &self,
        request: &str,
        key: &[u8],
        verdict: &Verdict,
    ) -> Result<()> {
        verdict.check()?;
        let record = self.visit(request)?;
        match record.status {
            Status::Prepared => {}
            Status::Published(_) => {
                return Err(Error::new(
                    Kind::Stale,
                    "published merge plan can no longer be adjudicated",
                ));
            }
            Status::Aborted(_) => {
                return Err(Error::new(
                    Kind::Stale,
                    "aborted merge plan can no longer be adjudicated",
                ));
            }
        }
        let entry = record
            .plan
            .entries
            .iter()
            .find(|entry| entry.key == key)
            .ok_or_else(|| Error::invalid("decision key is not listed in this merge plan"))?;
        if entry.disposition() != Disposition::Conflict {
            return Err(Error::invalid(
                "only keys with conflicting edits can receive a verdict",
            ));
        }
        let old_bytes = custom_len(record.decisions.get(key));
        let new_bytes = custom_len(Some(verdict));
        if new_bytes > old_bytes
            && self.value_bytes + (new_bytes - old_bytes) > MAX_RETAINED_VALUE_BYTES
        {
            return Err(Error::limit("merge review value budget reached"));
        }
        Ok(())
    }

    /// Record or replace one conflict key's verdict. This is the in-memory
    /// application of a `Decide` event and is also used during WAL replay.
    pub fn record_decision(
        &mut self,
        request: &str,
        key: &[u8],
        verdict: Verdict,
    ) -> Result<()> {
        self.validate_decision(request, key, &verdict)?;
        let record = self
            .requests
            .get_mut(request)
            .ok_or_else(|| Error::corrupt("decision references an absent merge request"))?;
        let old_bytes = custom_len(record.decisions.get(key));
        let new_bytes = custom_len(Some(&verdict));
        if new_bytes >= old_bytes {
            self.value_bytes += new_bytes - old_bytes;
        } else {
            self.value_bytes -= old_bytes - new_bytes;
        }
        record.decisions.insert(key.to_vec(), verdict);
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
        let pending = plan.pending_conflicts(&record.decisions);
        if !pending.is_empty() {
            return Err(Error::new(
                Kind::Conflict,
                format!(
                    "merge plan has {} unresolved same-key edit(s); decide each conflict before publish",
                    pending.len()
                ),
            ));
        }
        Ok(Decision::Apply {
            target: target.id,
            changes: plan.publish_changes(&record.decisions),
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

fn custom_len(verdict: Option<&Verdict>) -> usize {
    match verdict {
        Some(Verdict::Custom(bytes)) => bytes.len(),
        _ => 0,
    }
}
