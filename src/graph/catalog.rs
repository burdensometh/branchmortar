use std::collections::{BTreeMap, BTreeSet};

use crate::disk::{label, Error, Kind, Result};

use super::{BranchId, Revision, View, MAX_DEPTH};

pub const MAIN: &str = "main";
const MAX_BRANCHES: usize = 4096;
const MAX_SNAPSHOTS: usize = 8192;
const MAX_LABEL: usize = 64;

/// Picks a snapshot name that is free in this catalog. A colliding name keeps
/// the original and gains a numeric suffix, which lets an import coexist with a
/// local snapshot of the same name without overwriting anything.
pub fn free_snapshot_name(graph: &Graph, requested: &str) -> Result<String> {
    label(requested)?;
    if !graph.snapshots.contains_key(requested) {
        return Ok(requested.to_owned());
    }
    for index in 1..=u32::MAX {
        let suffix = format!("-{index}");
        let keep = MAX_LABEL.saturating_sub(suffix.len());
        let base = &requested[..requested.len().min(keep)];
        let candidate = format!("{base}{suffix}");
        label(&candidate)?;
        if !graph.snapshots.contains_key(&candidate) {
            return Ok(candidate);
        }
    }
    Err(Error::limit("could not find a free imported snapshot name"))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Branch {
    pub id: BranchId,
    pub name: String,
    pub view: View,
    pub frozen_at: Option<Revision>,
}

impl Branch {
    pub fn writable(&self) -> bool {
        self.frozen_at.is_none()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Snapshot {
    pub name: String,
    pub made_at: Revision,
    pub view: View,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Root {
    Branch(String),
    Snapshot(String),
}

impl Root {
    pub fn parse(input: &str) -> Result<Self> {
        let (kind, name) = input
            .split_once(':')
            .ok_or_else(|| Error::invalid("a root is branch:NAME or snapshot:NAME"))?;
        label(name)?;
        match kind {
            "branch" => Ok(Self::Branch(name.to_owned())),
            "snapshot" => Ok(Self::Snapshot(name.to_owned())),
            _ => Err(Error::invalid("unknown root kind")),
        }
    }
}

#[derive(Debug)]
pub struct Graph {
    branches: BTreeMap<BranchId, Branch>,
    names: BTreeMap<String, BranchId>,
    snapshots: BTreeMap<String, Snapshot>,
}

impl Default for Graph {
    fn default() -> Self {
        let main = Branch {
            id: 0,
            name: MAIN.to_owned(),
            view: View::main(0),
            frozen_at: None,
        };
        Self {
            branches: BTreeMap::from([(main.id, main)]),
            names: BTreeMap::from([(MAIN.to_owned(), 0)]),
            snapshots: BTreeMap::new(),
        }
    }
}

impl Graph {
    pub fn branch(&self, name: &str) -> Result<&Branch> {
        let id = self
            .names
            .get(name)
            .ok_or_else(|| Error::missing(format!("unknown branch {name}")))?;
        self.branch_by_id(*id)
    }

    pub fn branch_by_id(&self, id: BranchId) -> Result<&Branch> {
        self.branches
            .get(&id)
            .ok_or_else(|| Error::missing(format!("unknown active branch ID {id}")))
    }

    pub fn snapshot(&self, name: &str) -> Result<&Snapshot> {
        self.snapshots
            .get(name)
            .ok_or_else(|| Error::missing(format!("unknown snapshot {name}")))
    }

    pub fn view(&self, root: &Root) -> Result<&View> {
        match root {
            Root::Branch(name) => self.branch(name).map(|branch| &branch.view),
            Root::Snapshot(name) => self.snapshot(name).map(|snapshot| &snapshot.view),
        }
    }

    pub fn branches(&self) -> impl Iterator<Item = &Branch> {
        self.branches.values()
    }

    pub fn check_snapshot_name(&self, name: &str) -> Result<()> {
        label(name)?;
        if self.snapshots.contains_key(name) {
            return Err(Error::new(
                Kind::Exists,
                format!("snapshot {name} already exists"),
            ));
        }
        if self.snapshots.len() == MAX_SNAPSHOTS {
            return Err(Error::limit("too many named snapshots"));
        }
        Ok(())
    }

    pub fn snapshots(&self) -> impl Iterator<Item = &Snapshot> {
        self.snapshots.values()
    }

    pub fn protected_views(&self) -> BTreeSet<View> {
        let mut views = BTreeSet::new();
        for branch in self.branches() {
            if let Some(base) = branch.view.base() {
                views.insert(base);
            }
            views.insert(branch.view.clone());
        }
        views.extend(self.snapshots().map(|snapshot| snapshot.view.clone()));
        views
    }

    pub fn check_fork(&self, name: &str, snapshot: &str) -> Result<()> {
        label(name)?;
        if self.names.contains_key(name) {
            return Err(Error::new(
                Kind::Exists,
                format!("branch {name} already exists"),
            ));
        }
        if self.branches.len() == MAX_BRANCHES {
            return Err(Error::limit("too many active branches"));
        }
        if self.snapshot(snapshot)?.view.layers().len() == MAX_DEPTH {
            return Err(Error::limit("snapshot is already at maximum fork depth"));
        }
        Ok(())
    }

    pub fn fork(&mut self, revision: Revision, name: &str, snapshot: &str) -> Result<()> {
        self.check_fork(name, snapshot)?;
        let view = self.snapshot(snapshot)?.view.fork(revision)?;
        if self.branches.contains_key(&revision) {
            return Err(Error::corrupt("fork sequence is already a branch ID"));
        }
        self.branches.insert(
            revision,
            Branch {
                id: revision,
                name: name.to_owned(),
                view,
                frozen_at: None,
            },
        );
        self.names.insert(name.to_owned(), revision);
        Ok(())
    }

    pub fn check_seal(&self, name: &str, id: BranchId) -> Result<()> {
        self.branch_by_id(id)?;
        label(name)?;
        if self.snapshots.contains_key(name) {
            return Err(Error::new(
                Kind::Exists,
                format!("snapshot {name} already exists"),
            ));
        }
        if self.snapshots.len() == MAX_SNAPSHOTS {
            return Err(Error::limit("too many named snapshots"));
        }
        Ok(())
    }

    pub fn seal(&mut self, revision: Revision, name: &str, id: BranchId) -> Result<()> {
        self.check_seal(name, id)?;
        let view = self.branch_by_id(id)?.view.clone();
        self.snapshots.insert(
            name.to_owned(),
            Snapshot {
                name: name.to_owned(),
                view,
                made_at: revision,
            },
        );
        Ok(())
    }

    pub fn drop_snapshot(&mut self, name: &str) -> Result<()> {
        self.snapshots
            .remove(name)
            .ok_or_else(|| Error::missing(format!("unknown snapshot {name}")))?;
        Ok(())
    }

    /// Registers a snapshot created by an import. The name has already been
    /// resolved to a free one by the caller; a last-moment collision would mean
    /// the catalog changed under the import, which is a corruption.
    pub fn insert_imported_snapshot(
        &mut self,
        name: &str,
        made_at: Revision,
        view: View,
    ) -> Result<()> {
        label(name)?;
        if self.snapshots.contains_key(name) {
            return Err(Error::corrupt(
                "import snapshot name was taken before it could be published",
            ));
        }
        if self.snapshots.len() == MAX_SNAPSHOTS {
            return Err(Error::limit("too many named snapshots"));
        }
        self.snapshots.insert(
            name.to_owned(),
            Snapshot {
                name: name.to_owned(),
                view,
                made_at,
            },
        );
        Ok(())
    }

    pub fn require_writable(&self, id: BranchId) -> Result<&Branch> {
        let branch = self.branch_by_id(id)?;
        if !branch.writable() {
            return Err(Error::new(
                Kind::ReadOnly,
                format!("branch {} is frozen", branch.name),
            ));
        }
        Ok(branch)
    }

    pub fn require_non_main(&self, id: BranchId) -> Result<&Branch> {
        if id == 0 {
            return Err(Error::invalid("main cannot be frozen or dropped"));
        }
        self.branch_by_id(id)
    }

    pub fn freeze(&mut self, revision: Revision, id: BranchId) -> Result<()> {
        self.require_non_main(id)?;
        self.require_writable(id)?;
        let branch = self
            .branches
            .get_mut(&id)
            .ok_or_else(|| Error::corrupt("freeze lost its branch"))?;
        branch.frozen_at = Some(revision);
        Ok(())
    }

    pub fn drop_branch(&mut self, id: BranchId) -> Result<()> {
        self.require_non_main(id)?;
        let branch = self
            .branches
            .remove(&id)
            .ok_or_else(|| Error::corrupt("drop lost its branch"))?;
        self.names.remove(&branch.name);
        Ok(())
    }

    pub fn advance(&mut self, id: BranchId, revision: Revision) -> Result<()> {
        let view = self.require_writable(id)?.view.advance(revision)?;
        let branch = self
            .branches
            .get_mut(&id)
            .ok_or_else(|| Error::corrupt("advance lost its branch"))?;
        branch.view = view;
        Ok(())
    }

    pub fn merge_base(&self, source: BranchId, target: BranchId) -> Result<View> {
        if source == target {
            return Err(Error::invalid("source and target must be distinct"));
        }
        let source = self.branch_by_id(source)?;
        self.require_writable(target)?;
        let base = source
            .view
            .base()
            .ok_or_else(|| Error::invalid("main has no parent to merge into"))?;
        if base.head().branch != target {
            return Err(Error::invalid(
                "a branch merges into its direct parent identity",
            ));
        }
        Ok(base)
    }
}
