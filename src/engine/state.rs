use crate::disk::{Error, Kind, Result};
use crate::graph::{BranchId, Graph, Revision};
use crate::journal::{Event, Journal};
use crate::merge::{Book, Decision, Receipt, RevertDecision, RevertReceipt};
use crate::tables::{Change, History, Stamp, Store};

use super::fault::Gate;
use super::views::Pins;

#[derive(Default)]
pub struct Catalog {
    pub graph: Graph,
    pub merges: Book,
}

impl Catalog {
    pub fn apply(
        &mut self,
        history: &mut History,
        revision: Revision,
        event: Event,
        persist_through: Revision,
    ) -> Result<usize> {
        match event {
            Event::Write { branch, changes } => {
                self.apply_changes(history, revision, branch, &changes, persist_through)
            }
            Event::Seal { branch, name } => {
                self.graph.seal(revision, &name, branch)?;
                Ok(0)
            }
            Event::Fork { name, snapshot } => {
                self.graph.fork(revision, &name, &snapshot)?;
                Ok(0)
            }
            Event::Freeze { branch } => {
                self.graph.freeze(revision, branch)?;
                Ok(0)
            }
            Event::DropSnapshot { name } => {
                self.graph.drop_snapshot(&name)?;
                Ok(0)
            }
            Event::DropBranch { branch } => {
                self.graph.drop_branch(branch)?;
                Ok(0)
            }
            Event::Prepare { request, plan } => {
                let base = self.graph.merge_base(plan.source_id(), plan.target_id())?;
                let source = self.graph.branch_by_id(plan.source_id())?;
                let target = self.graph.branch_by_id(plan.target_id())?;
                if base != plan.base || source.view != plan.source || target.view != plan.target {
                    return Err(Error::corrupt(
                        "prepared views differ from the recorded branch heads",
                    ));
                }
                if revision > persist_through && persist_through == 0 {
                    let expected = crate::merge::Plan::prepare(
                        history,
                        plan.source.clone(),
                        plan.target.clone(),
                        plan.base.clone(),
                        plan.policy,
                    )?;
                    if expected != plan {
                        return Err(Error::corrupt(
                            "prepared merge differs from visible key versions",
                        ));
                    }
                }
                self.merges.add(revision, request, plan)?;
                Ok(0)
            }
            Event::Publish {
                request,
                branch,
                changes,
            } => {
                match self.merges.decision(&self.graph, &request)? {
                    Decision::Apply {
                        target,
                        changes: expected,
                    } if target == branch && expected == changes => (),
                    _ => return Err(Error::corrupt("publish WAL event differs from its plan")),
                }
                let seen =
                    self.apply_changes(history, revision, branch, &changes, persist_through)?;
                self.merges.mark_published(
                    &request,
                    Receipt {
                        revision,
                        target: branch,
                        writes: changes.len(),
                    },
                )?;
                Ok(seen)
            }
            Event::Abort { request } => {
                self.merges.abort(&request, revision)?;
                Ok(0)
            }
            Event::Revert {
                request,
                branch,
                merge,
                changes,
            } => {
                match self.merges.revert_decision(&self.graph, &request)? {
                    RevertDecision::Apply {
                        target,
                        merge: expected_merge,
                        changes: expected,
                    } if target == branch && expected_merge == merge && expected == changes => (),
                    _ => return Err(Error::corrupt("revert WAL event differs from its plan")),
                }
                let seen =
                    self.apply_changes(history, revision, branch, &changes, persist_through)?;
                self.merges.mark_reverted(
                    &request,
                    RevertReceipt {
                        revision,
                        target: branch,
                        writes: changes.len(),
                        merge,
                    },
                )?;
                Ok(seen)
            }
        }
    }

    fn apply_changes(
        &mut self,
        history: &mut History,
        revision: Revision,
        branch: BranchId,
        changes: &[Change],
        persist_through: Revision,
    ) -> Result<usize> {
        self.graph.require_writable(branch)?;
        if changes.is_empty() {
            return Ok(0);
        }
        let stamp = Stamp { branch, revision };
        let seen = if revision <= persist_through {
            history.match_wal(stamp, changes)?
        } else {
            history.append(stamp, changes)?;
            0
        };
        self.graph.advance(branch, revision)?;
        Ok(seen)
    }
}

pub struct State {
    pub journal: Journal,
    pub store: Store,
    pub history: History,
    pub catalog: Catalog,
    pub pins: Pins,
    pub poisoned: bool,
}

impl State {
    pub fn writable(&self) -> Result<()> {
        if self.poisoned {
            return Err(Error::new(
                Kind::Poisoned,
                "last storage operation has uncertain durability; reopen before writing",
            ));
        }
        Ok(())
    }

    pub fn commit(&mut self, event: Event, gate: &Gate) -> Result<Revision> {
        self.writable()?;
        let revision = match self.journal.append(&event, |phase, sequence, name| {
            gate.wal(phase, sequence, name);
        }) {
            Ok(revision) => revision,
            Err(err) => {
                self.record_failure(&err);
                return Err(err);
            }
        };
        let applied = self.catalog.apply(
            &mut self.history,
            revision,
            event,
            self.store.manifest().through,
        );
        if let Err(err) = applied {
            self.poisoned = true;
            return Err(err.with_context("durable event could not be applied in memory"));
        }
        Ok(revision)
    }

    pub fn record_failure(&mut self, err: &Error) {
        if matches!(err.kind(), Kind::Io | Kind::Corrupt) {
            self.poisoned = true;
        }
    }
}
