use std::path::Path;
use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

use crate::disk::{label, validate_root, DirectoryLock, Error, Kind, Result};
use crate::graph::{Branch, BranchId, Revision, Root, Snapshot, View};
use crate::import::{ImportKey, ImportSummary};
use crate::journal::{Event, FrameInfo, Journal, Replay};
use crate::merge::{Decision, Plan, PlanRecord, Policy, Receipt, Status};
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

    /// Imports a sealed archive as a new snapshot. The archive is fully
    /// validated before any frame is written, foreign branch identities are
    /// remapped onto fresh local revisions, and nothing becomes visible until a
    /// final seal frame is durable. A crash before that seal leaves only
    /// unreachable frames, so a reopen can never expose a partial snapshot.
    pub fn import_archive(
        &self,
        path: &std::path::Path,
        name: Option<&str>,
    ) -> Result<ImportSummary> {
        let (scan, rows) = crate::archive::read_archive(path)?;
        let requested = name.unwrap_or(&scan.name).to_owned();
        label(&requested)?;
        let key = ImportKey::new(&scan.name, scan.summary.digest)?;
        let mut state = self.write_state()?;
        // An identical archive may already have been imported to completion.
        // Returning the existing snapshot makes a retried import idempotent even
        // if the first run crashed after sealing.
        if let Some(record) = state.catalog.imports.by_key(&key) {
            return Ok(ImportSummary::from_record(record));
        }
        // Local snapshots are never overwritten: a colliding name gets a
        // deterministic suffix so both the local object and the import survive.
        let name = crate::graph::free_snapshot_name(&state.catalog.graph, &requested)?;
        state.writable()?;

        let mut local: Vec<(BranchId, Revision)> = Vec::with_capacity(scan.view.layers().len());
        for (position, source) in scan.view.layers().iter().rev().enumerate() {
            let event = if position == 0 {
                Event::ImportOpen {
                    key: key.clone(),
                    name: name.clone(),
                    source_name: scan.name.clone(),
                    source_view: scan.view.clone(),
                    rows: scan.summary.rows,
                    deleted: scan.summary.deleted,
                    payload: scan.summary.payload,
                    digest: scan.summary.digest,
                    source_branch: source.branch,
                    source_through: source.through,
                }
            } else {
                Event::ImportLayer {
                    batch: local[0].1,
                    source_branch: source.branch,
                    source_through: source.through,
                }
            };
            let id = state.commit(event, &self.gate)?;
            local.push((source.branch, id));
        }
        let batch = local
            .first()
            .map(|(_, id)| *id)
            .ok_or_else(|| Error::corrupt("import view has no layers"))?;
        let mut targets = std::collections::BTreeMap::new();
        for (source, id) in local {
            targets.insert(source, id);
        }

        // Write each layer's visible rows in ascending local revision order so a
        // deeper layer always precedes the layer that shadows it.
        for source in scan.view.layers().iter().rev() {
            let branch = *targets
                .get(&source.branch)
                .ok_or_else(|| Error::corrupt("import lost a layer target"))?;
            let mut groups: std::collections::BTreeMap<Revision, Vec<Change>> =
                std::collections::BTreeMap::new();
            for row in &rows {
                let stamp = row
                    .cell
                    .stamp()
                    .ok_or_else(|| Error::corrupt("import row lost its stamp"))?;
                if stamp.branch != source.branch || stamp.revision > source.through {
                    continue;
                }
                groups
                    .entry(stamp.revision)
                    .or_default()
                    .push(row.cell.as_change(&row.key).ok_or_else(|| {
                        Error::corrupt("import row has no recorded presence")
                    })?);
            }
            for (source_revision, mut changes) in groups {
                changes.sort_unstable_by(|left, right| left.key.cmp(&right.key));
                for chunk in changes.chunks(MAX_BATCH) {
                    state.commit(
                        Event::ImportRow {
                            batch,
                            branch,
                            source_revision,
                            changes: chunk.to_vec(),
                        },
                        &self.gate,
                    )?;
                }
            }
        }

        let slots = state
            .catalog
            .imports
            .pending
            .order(batch)
            .ok_or_else(|| Error::corrupt("import lost its batch before sealing"))?;
        let view = crate::import::assemble_view(&slots)?;
        state.commit(
            Event::ImportSeal {
                batch,
                view,
                slots,
            },
            &self.gate,
        )?;
        let record = state
            .catalog
            .imports
            .by_name(&name)
            .ok_or_else(|| Error::corrupt("import seal did not publish a snapshot"))?;
        Ok(ImportSummary::from_record(record))
    }

    pub fn imports(&self) -> Result<Vec<ImportSummary>> {
        Ok(self
            .read_state()?
            .catalog
            .imports
            .records()
            .map(ImportSummary::from_record)
            .collect())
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

    /// Reports an imported snapshot in the source archive's identities; other
    /// views are returned unchanged.
    pub fn translate_view(&self, view: &View) -> View {
        match self.read_state() {
            Ok(state) => state.catalog.imports.translate_view(view),
            Err(_) => view.clone(),
        }
    }

    pub fn get(&self, root: &Root, key: &[u8]) -> Result<Cell> {
        check_key(key)?;
        let state = self.read_state()?;
        let view = state.catalog.graph.view(root)?;
        let cell = state.history.get(view, key);
        Ok(state.catalog.imports.translate_cell(view, &cell))
    }

    pub fn scan(&self, root: &Root, range: &Range) -> Result<Page> {
        let state = self.read_state()?;
        let view = state.catalog.graph.view(root)?;
        let mut page = state.history.scan(view, range)?;
        for row in &mut page.rows {
            row.cell = state.catalog.imports.translate_cell(view, &row.cell);
        }
        Ok(page)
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
        let view = state.pins.get(pin)?;
        let cell = state.history.get(view, key);
        Ok(state.catalog.imports.translate_cell(view, &cell))
    }

    pub fn scan_pinned(&self, pin: Pin, range: &Range) -> Result<Page> {
        let state = self.read_state()?;
        let view = state.pins.get(pin)?;
        let mut page = state.history.scan(view, range)?;
        for row in &mut page.rows {
            row.cell = state.catalog.imports.translate_cell(view, &row.cell);
        }
        Ok(page)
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
        label(request)?;
        let mut state = self.write_state()?;
        let source = state.catalog.graph.branch(source)?;
        let target = state.catalog.graph.branch(target)?;
        if let Some(previous) = state.catalog.merges.find(request) {
            if previous.plan.source_id() == source.id
                && previous.plan.target_id() == target.id
                && previous.plan.policy == policy
            {
                return Ok(previous.clone());
            }
            return Err(Error::new(
                Kind::Exists,
                "merge request belongs to different identities or policy",
            ));
        }
        let base = state.catalog.graph.merge_base(source.id, target.id)?;
        let plan = Plan::prepare(
            &state.history,
            source.view.clone(),
            target.view.clone(),
            base,
            policy,
        )?;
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
