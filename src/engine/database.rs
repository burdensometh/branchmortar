use std::path::Path;
use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

use crate::disk::{label, validate_root, DirectoryLock, Error, Kind, Result};
use crate::graph::{Branch, BranchId, Revision, Root, Snapshot, View};
use crate::journal::{Event, FrameInfo, Journal, Replay};
use crate::merge::{
    Decision, MergeCursor, Plan, PlanRecord, Policy, PrepareMode, Receipt, Status,
};
use crate::tables::{
    check_batch, check_key, Artifact, Cell, Change, Page, Range, Store, StoreCheck, MAX_BATCH,
};

use super::fault::{Fault, Gate};
use super::state::{Catalog, State};
use super::views::{Pin, Pins};

#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    pub fault: Option<Fault>,
}

#[derive(Clone, Debug)]
pub struct Stats {
    pub revision: Revision,
    pub manifest_generation: u64,
    pub persisted_through: Revision,
    pub active_tables: usize,
    pub pending_rows: usize,
    pub retained_rows: usize,
    pub branches: usize,
    pub snapshots: usize,
    pub plans: usize,
    pub held_views: usize,
    pub wal: Replay,
    pub poisoned: bool,
}

#[derive(Debug)]
pub struct LogPage {
    pub frames: Vec<FrameInfo>,
    pub more: bool,
    pub report: Replay,
}

pub struct Database {
    state: RwLock<State>,
    gate: Gate,
    _application_lock: DirectoryLock,
}

impl Database {
    pub fn open(path: impl AsRef<Path>, options: Options) -> Result<Self> {
        let root = validate_root(path.as_ref())?;
        let application_lock = DirectoryLock::acquire(&root)?;
        let (store, mut history) = Store::open(&root)?;
        let through = store.manifest().through;
        let stored_rows = history.row_count();
        let matched_rows = std::cell::Cell::new(0);
        let mut catalog = Catalog::default();
        let allow_create = store.manifest().generation == 0 && store.artifacts()?.is_empty();
        let journal = Journal::open(
            &root,
            allow_create,
            |report| {
                if report.revision < through {
                    return Err(Error::corrupt("manifest checkpoint outruns valid WAL"));
                }
                if matched_rows.get() != stored_rows {
                    return Err(Error::corrupt(
                        "sorted tables contain key versions absent from the WAL",
                    ));
                }
                Ok(())
            },
            |info, event| {
                let seen = catalog
                    .apply(&mut history, info.revision, event, through)
                    .map_err(|err| Error::corrupt(err.to_string()))?;
                matched_rows.set(matched_rows.get() + seen);
                Ok(())
            },
        )?;
        Ok(Self {
            state: RwLock::new(State {
                journal,
                store,
                history,
                catalog,
                pins: Pins::default(),
                poisoned: false,
            }),
            gate: Gate::new(options.fault),
            _application_lock: application_lock,
        })
    }

    pub(super) fn read_state(&self) -> Result<RwLockReadGuard<'_, State>> {
        self.state
            .read()
            .map_err(|_| Error::new(Kind::Poisoned, "storage state lock poisoned"))
    }

    fn write_state(&self) -> Result<RwLockWriteGuard<'_, State>> {
        self.state
            .write()
            .map_err(|_| Error::new(Kind::Poisoned, "storage state lock poisoned"))
    }

    pub fn branch(&self, name: &str) -> Result<Branch> {
        Ok(self.read_state()?.catalog.graph.branch(name)?.clone())
    }

    pub fn branches(&self) -> Result<Vec<Branch>> {
        let state = self.read_state()?;
        Ok(state.catalog.graph.branches().cloned().collect())
    }

    pub fn snapshots(&self) -> Result<Vec<Snapshot>> {
        let state = self.read_state()?;
        Ok(state.catalog.graph.snapshots().cloned().collect())
    }

    pub fn snapshot(&self, name: &str) -> Result<Snapshot> {
        Ok(self.read_state()?.catalog.graph.snapshot(name)?.clone())
    }

    pub fn seal(&self, branch: &str, name: &str) -> Result<Snapshot> {
        let mut state = self.write_state()?;
        let id = state.catalog.graph.branch(branch)?.id;
        state.catalog.graph.check_seal(name, id)?;
        state.commit(
            Event::Seal {
                branch: id,
                name: name.to_owned(),
            },
            &self.gate,
        )?;
        Ok(state.catalog.graph.snapshot(name)?.clone())
    }

    pub fn fork(&self, snapshot: &str, name: &str) -> Result<Branch> {
        let mut state = self.write_state()?;
        state.catalog.graph.check_fork(name, snapshot)?;
        state.commit(
            Event::Fork {
                name: name.to_owned(),
                snapshot: snapshot.to_owned(),
            },
            &self.gate,
        )?;
        Ok(state.catalog.graph.branch(name)?.clone())
    }

    pub fn freeze(&self, name: &str) -> Result<Revision> {
        let mut state = self.write_state()?;
        let branch = state.catalog.graph.branch(name)?;
        state.catalog.graph.require_non_main(branch.id)?;
        if let Some(revision) = branch.frozen_at {
            return Ok(revision);
        }
        let event = Event::Freeze { branch: branch.id };
        state.commit(event, &self.gate)
    }

    pub fn drop_branch(&self, name: &str) -> Result<Revision> {
        let mut state = self.write_state()?;
        let branch = state.catalog.graph.branch(name)?;
        state.catalog.graph.require_non_main(branch.id)?;
        let event = Event::DropBranch { branch: branch.id };
        state.commit(event, &self.gate)
    }

    pub fn drop_snapshot(&self, name: &str) -> Result<Revision> {
        let mut state = self.write_state()?;
        state.catalog.graph.snapshot(name)?;
        state.commit(
            Event::DropSnapshot {
                name: name.to_owned(),
            },
            &self.gate,
        )
    }

    pub fn write(&self, name: &str, changes: Vec<Change>) -> Result<Revision> {
        let mut state = self.write_state()?;
        let id = state.catalog.graph.branch(name)?.id;
        self.write_locked(&mut state, id, changes)
    }

    pub fn write_id(&self, id: BranchId, changes: Vec<Change>) -> Result<Revision> {
        let mut state = self.write_state()?;
        self.write_locked(&mut state, id, changes)
    }

    fn write_locked(
        &self,
        state: &mut State,
        id: BranchId,
        mut changes: Vec<Change>,
    ) -> Result<Revision> {
        changes.sort_unstable_by(|left, right| left.key.cmp(&right.key));
        check_batch(&changes, MAX_BATCH)?;
        state.catalog.graph.require_writable(id)?;
        state.commit(
            Event::Write {
                branch: id,
                changes,
            },
            &self.gate,
        )
    }

    pub fn view(&self, root: &Root) -> Result<View> {
        Ok(self.read_state()?.catalog.graph.view(root)?.clone())
    }

    pub fn get(&self, root: &Root, key: &[u8]) -> Result<Cell> {
        check_key(key)?;
        let state = self.read_state()?;
        let view = state.catalog.graph.view(root)?;
        Ok(state.history.get(view, key))
    }

    pub fn scan(&self, root: &Root, range: &Range) -> Result<Page> {
        let state = self.read_state()?;
        let view = state.catalog.graph.view(root)?;
        state.history.scan(view, range)
    }

    pub fn pin(&self, root: &Root) -> Result<(Pin, View)> {
        let mut state = self.write_state()?;
        let view = state.catalog.graph.view(root)?.clone();
        let pin = state.pins.add(view.clone())?;
        Ok((pin, view))
    }

    pub fn pinned_view(&self, pin: Pin) -> Result<View> {
        Ok(self.read_state()?.pins.get(pin)?.clone())
    }

    pub fn get_pinned(&self, pin: Pin, key: &[u8]) -> Result<Cell> {
        check_key(key)?;
        let state = self.read_state()?;
        Ok(state.history.get(state.pins.get(pin)?, key))
    }

    pub fn scan_pinned(&self, pin: Pin, range: &Range) -> Result<Page> {
        let state = self.read_state()?;
        state.history.scan(state.pins.get(pin)?, range)
    }

    pub fn release(&self, pin: Pin) -> Result<()> {
        if !self.write_state()?.pins.release(pin) {
            return Err(Error::missing("unknown held view"));
        }
        Ok(())
    }

    pub fn release_many(&self, pins: impl IntoIterator<Item = Pin>) {
        if let Ok(mut state) = self.write_state() {
            for pin in pins {
                state.pins.release(pin);
            }
        }
    }

    pub fn prepare(
        &self,
        request: &str,
        source: &str,
        target: &str,
        policy: Policy,
    ) -> Result<PlanRecord> {
        self.prepare_with_mode(request, source, target, policy, PrepareMode::Auto)
    }

    /// Explicitly prepare the next incremental installment for a pair that
    /// already has a successful merge cursor.
    pub fn prepare_incremental(
        &self,
        request: &str,
        source: &str,
        target: &str,
        policy: Policy,
    ) -> Result<PlanRecord> {
        self.prepare_with_mode(request, source, target, policy, PrepareMode::Incremental)
    }

    /// Explicitly prepare a full three-way plan against the original fork base.
    pub fn prepare_full(
        &self,
        request: &str,
        source: &str,
        target: &str,
        policy: Policy,
    ) -> Result<PlanRecord> {
        self.prepare_with_mode(request, source, target, policy, PrepareMode::Full)
    }

    /// Prepare a merge with an explicit baseline strategy.
    ///
    /// [`PrepareMode::Auto`] (the default used by [`Database::prepare`]) makes
    /// the second and later installments for a source/target pair incremental
    /// once a previous publication succeeded. [`PrepareMode::Full`] always
    /// diffs against the original fork base; [`PrepareMode::Incremental`]
    /// forces the installment delta and errors when no successful merge yet
    /// anchors the pair.
    pub fn prepare_with_mode(
        &self,
        request: &str,
        source: &str,
        target: &str,
        policy: Policy,
        mode: PrepareMode,
    ) -> Result<PlanRecord> {
        label(request)?;
        let mut state = self.write_state()?;
        let (source_id, source_view) = {
            let branch = state.catalog.graph.branch(source)?;
            (branch.id, branch.view.clone())
        };
        let (target_id, target_view) = {
            let branch = state.catalog.graph.branch(target)?;
            (branch.id, branch.view.clone())
        };
        if let Some(previous) = state.catalog.merges.find(request) {
            if previous.plan.source_id() == source_id
                && previous.plan.target_id() == target_id
                && previous.plan.policy == policy
            {
                return Ok(previous.clone());
            }
            return Err(Error::new(
                Kind::Exists,
                "merge request belongs to different identities or policy",
            ));
        }
        // Validate the direct-parent identity and writable target up front so
        // an invalid plan never reaches the WAL. The returned view is the
        // first-installment base.
        let fork_base = state.catalog.graph.merge_base(source_id, target_id)?;
        let cursor = state.catalog.merges.cursor(source_id, target_id);
        let incremental = match mode {
            PrepareMode::Auto => cursor.is_some(),
            PrepareMode::Full => false,
            PrepareMode::Incremental => true,
        };
        let plan = if incremental {
            let cursor = cursor.ok_or_else(|| {
                Error::new(
                    Kind::Invalid,
                    "no successful merge anchors this source/target pair; prepare the first installment against the fork base",
                )
            })?;
            Plan::prepare_incremental(
                &state.history,
                source_view,
                target_view,
                cursor.source_anchor,
                cursor.target_base,
                cursor.request,
                policy,
            )?
        } else {
            Plan::prepare(&state.history, source_view, target_view, fork_base, policy)?
        };
        state.catalog.merges.verify_new(request, &plan)?;
        state.commit(
            Event::Prepare {
                request: request.to_owned(),
                plan,
            },
            &self.gate,
        )?;
        Ok(state.catalog.merges.visit(request)?.clone())
    }

    /// Persisted last-successful merge checkpoint for a named pair, if any.
    pub fn merge_cursor(&self, source: &str, target: &str) -> Result<Option<MergeCursor>> {
        let state = self.read_state()?;
        let source_id = state.catalog.graph.branch(source)?.id;
        let target_id = state.catalog.graph.branch(target)?.id;
        Ok(state.catalog.merges.cursor(source_id, target_id))
    }

    /// All persisted merge checkpoints, ordered by source then target ID.
    pub fn merge_cursors(&self) -> Result<Vec<MergeCursor>> {
        Ok(self.read_state()?.catalog.merges.cursors())
    }

    /// Alias for [`Database::merge_cursor`] using the protocol vocabulary.
    pub fn merge_progress(&self, source: &str, target: &str) -> Result<Option<MergeCursor>> {
        self.merge_cursor(source, target)
    }

    /// Checkpoint vocabulary alias for [`Database::merge_cursor`].
    pub fn merge_checkpoint(
        &self,
        source: &str,
        target: &str,
    ) -> Result<Option<MergeCursor>> {
        self.merge_cursor(source, target)
    }

    /// Checkpoint vocabulary alias for [`Database::merge_cursors`].
    pub fn merge_checkpoints(&self) -> Result<Vec<MergeCursor>> {
        self.merge_cursors()
    }

    pub fn publish(&self, request: &str) -> Result<Receipt> {
        label(request)?;
        let mut state = self.write_state()?;
        let Decision::Apply { target, changes } = state
            .catalog
            .merges
            .decision(&state.catalog.graph, request)?
        else {
            let Status::Published(receipt) = state.catalog.merges.visit(request)?.status else {
                return Err(Error::corrupt("terminal merge lost its receipt"));
            };
            return Ok(receipt);
        };
        let writes = changes.len();
        let revision = state.commit(
            Event::Publish {
                request: request.to_owned(),
                branch: target,
                changes,
            },
            &self.gate,
        )?;
        Ok(Receipt {
            revision,
            target,
            writes,
        })
    }

    pub fn abort(&self, request: &str) -> Result<Revision> {
        label(request)?;
        let mut state = self.write_state()?;
        match state.catalog.merges.visit(request)?.status {
            Status::Prepared => (),
            Status::Aborted(revision) => return Ok(revision),
            Status::Published(_) => {
                return Err(Error::new(Kind::Stale, "published merge cannot be aborted"))
            }
        }
        state.commit(
            Event::Abort {
                request: request.to_owned(),
            },
            &self.gate,
        )
    }

    pub fn plan(&self, request: &str) -> Result<PlanRecord> {
        label(request)?;
        Ok(self.read_state()?.catalog.merges.visit(request)?.clone())
    }

    pub fn plans(&self) -> Result<Vec<PlanRecord>> {
        let state = self.read_state()?;
        Ok(state.catalog.merges.list().cloned().collect())
    }

    pub fn flush(&self) -> Result<bool> {
        let mut state = self.write_state()?;
        state.writable()?;
        let through = state.journal.state().revision;
        let State { store, history, .. } = &mut *state;
        let result = store.flush(through, history, |phase| self.gate.files(phase, through));
        if let Err(err) = &result {
            state.record_failure(err);
        }
        result
    }

    pub fn compact(&self) -> Result<usize> {
        let mut state = self.write_state()?;
        state.writable()?;
        let through = state.journal.state().revision;
        let mut roots = state.catalog.graph.protected_views();
        state.pins.extend_roots(&mut roots);
        let State { store, history, .. } = &mut *state;
        let result = store.compact(through, history, &roots, |phase| {
            self.gate.files(phase, through)
        });
        if let Err(err) = &result {
            state.record_failure(err);
        }
        result
    }

    pub fn clean(&self) -> Result<Vec<Artifact>> {
        let state = self.write_state()?;
        state.writable()?;
        state.store.cleanup()
    }

    pub fn artifacts(&self) -> Result<Vec<Artifact>> {
        self.read_state()?.store.artifacts()
    }

    pub fn check(&self) -> Result<StoreCheck> {
        self.read_state()?.store.check()
    }

    pub fn journal(&self, after: Revision, max: usize) -> Result<LogPage> {
        if max == 0 || max > 4096 {
            return Err(Error::invalid("WAL audit page size must be 1 to 4096"));
        }
        let mut frames = Vec::new();
        let mut more = false;
        let state = self.read_state()?;
        let report = state.journal.inspect(|info| {
            if info.revision > after {
                if frames.len() == max {
                    more = true;
                } else {
                    frames.push(info);
                }
            }
            Ok(())
        })?;
        Ok(LogPage {
            frames,
            more,
            report,
        })
    }

    pub fn stats(&self) -> Result<Stats> {
        let state = self.read_state()?;
        let wal = state.journal.state();
        let manifest = state.store.manifest();
        Ok(Stats {
            revision: wal.revision,
            manifest_generation: manifest.generation,
            persisted_through: manifest.through,
            active_tables: manifest.segments.len(),
            pending_rows: state.history.pending().len(),
            retained_rows: state.history.row_count(),
            branches: state.catalog.graph.branches().count(),
            snapshots: state.catalog.graph.snapshots().count(),
            plans: state.catalog.merges.list().count(),
            held_views: state.pins.len(),
            wal,
            poisoned: state.poisoned,
        })
    }
}
