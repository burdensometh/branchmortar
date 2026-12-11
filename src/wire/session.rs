use std::collections::{BTreeMap, BTreeSet};

use crate::disk::{Error, Kind, Result};
use crate::engine::{Database, Pin, ReadPoint};
use crate::graph::{BranchId, Revision};
use crate::tables::{Change, MAX_BATCH};

use super::admin;
use super::command::{Command, Subject};
use super::protocol::{hex, Reply};
use super::read;

const MAX_SESSION_PINS: usize = 32;

struct Batch {
    branch: BranchId,
    starting_head: Revision,
    name: String,
    changes: BTreeMap<Vec<u8>, Change>,
}

impl Batch {
    fn fields(&self) -> [String; 4] {
        [
            self.name.clone(),
            self.branch.to_string(),
            self.starting_head.to_string(),
            self.changes.len().to_string(),
        ]
    }

    fn push(&mut self, change: Change) -> Result<()> {
        if self.changes.contains_key(&change.key) {
            return Err(Error::new(Kind::Exists, "key already has a staged edit"));
        }
        if self.changes.len() == MAX_BATCH {
            return Err(Error::limit("transaction reached the staged key limit"));
        }
        self.changes.insert(change.key.clone(), change);
        Ok(())
    }
}

pub struct Session<'a> {
    db: &'a Database,
    pins: BTreeSet<Pin>,
    batch: Option<Batch>,
}

impl<'a> Session<'a> {
    pub fn new(db: &'a Database) -> Self {
        Self {
            db,
            pins: BTreeSet::new(),
            batch: None,
        }
    }

    pub fn run(&mut self, command: Command) -> Result<Reply> {
        let db = self.db;
        match command {
            Command::Ping => Ok(Reply::ok("pong", [std::process::id().to_string()])),
            Command::Stats => admin::stats(db),
            Command::Seal { branch, name } => Ok(Reply::ok(
                "sealed",
                admin::snapshot_fields(&db.seal(&branch, &name)?),
            )),
            Command::Fork { snapshot, name } => Ok(Reply::ok(
                "forked",
                admin::branch_fields(&db.fork(&snapshot, &name)?),
            )),
            Command::Freeze(name) => Ok(seq("frozen", db.freeze(&name)?)),
            Command::DropBranch(name) => Ok(seq("dropped-branch", db.drop_branch(&name)?)),
            Command::DropSnapshot(name) => Ok(seq("dropped-snapshot", db.drop_snapshot(&name)?)),
            Command::Retire(name) => {
                let token = db.retire(&name)?;
                Ok(Reply::ok("offlined", [name, token.0.to_string()]))
            }
            Command::Restore { token, name } => {
                let branch = db.restore(crate::graph::Token(token), name.as_deref())?;
                Ok(Reply::ok("restored", admin::branch_fields(&branch)))
            }
            Command::Purge(token) => Ok(seq("purged", db.purge(crate::graph::Token(token))?)),
            Command::Branches => admin::branches(db),
            Command::Snapshots => admin::snapshots(db),
            Command::Offline => admin::offline(db),
            Command::View(subject) => {
                let view = match self.point(subject)? {
                    ReadPoint::Root(root) => db.view(&root)?,
                    ReadPoint::Held(pin) => db.pinned_view(pin)?,
                };
                read::view(&view)
            }
            Command::Get(subject, key) => {
                let cell = match self.point(subject)? {
                    ReadPoint::Root(root) => db.get(&root, &key)?,
                    ReadPoint::Held(pin) => db.get_pinned(pin, &key)?,
                };
                Ok(read::cell(&cell))
            }
            Command::Scan(subject, range) => read::scan(db, &self.point(subject)?, &range),
            Command::Diff(left, right, range, stamp) => {
                read::diff(db, &self.point(left)?, &self.point(right)?, &range, stamp)
            }
            Command::Trace(subject, key) => read::trace(db, &self.point(subject)?, &key),
            Command::Audit(subject, range) => admin::audit(db, &self.point(subject)?, &range),
            Command::Hold(root) => {
                if self.pins.len() == MAX_SESSION_PINS {
                    return Err(Error::limit("connection has reached its held-view limit"));
                }
                let (pin, view) = db.pin(&root)?;
                self.pins.insert(pin);
                Ok(Reply::ok(
                    "held",
                    [pin.0.to_string()]
                        .into_iter()
                        .chain(read::properties(&view)),
                ))
            }
            Command::Release(ticket) => {
                let pin = self.owned(ticket)?;
                db.release(pin)?;
                self.pins.remove(&pin);
                Ok(seq("released", ticket))
            }
            Command::Put(name, change) => Ok(seq("written", db.write(&name, vec![change])?)),
            Command::Begin(name) => self.begin(name),
            Command::Stage(change) => self.stage(change),
            Command::Commit => self.commit(),
            Command::Discard => self.discard(),
            Command::Staged => self.staged(),
            Command::Prepare {
                request,
                source,
                target,
                policy,
            } => Ok(admin::prepared(
                &db.prepare(&request, &source, &target, policy)?,
            )),
            Command::Plan {
                request,
                after,
                limit,
            } => admin::plan(&db.plan(&request)?, after, limit),
            Command::Plans { after, limit } => admin::plans(db, after, limit),
            Command::Publish(request) => Ok(Reply::ok(
                "published",
                admin::receipt_fields(db.publish(&request)?),
            )),
            Command::Abort(request) => Ok(seq("aborted", db.abort(&request)?)),
            Command::Flush => Ok(Reply::ok("flushed", [db.flush()?.to_string()])),
            Command::Compact => Ok(Reply::ok("compacted", [db.compact()?.to_string()])),
            Command::Clean => admin::artifacts("cleaned", db.clean()?),
            Command::Artifacts => admin::artifacts("artifacts", db.artifacts()?),
            Command::Check => admin::check(db),
            Command::Wal { after, limit } => admin::wal(db, after, limit),
            Command::Help => admin::help(),
            Command::Bye => Ok(Reply::ok("bye", [])),
        }
    }

    fn owned(&self, ticket: u64) -> Result<Pin> {
        let pin = Pin(ticket);
        if !self.pins.contains(&pin) {
            return Err(Error::missing(
                "held view does not belong to this connection",
            ));
        }
        Ok(pin)
    }

    fn point(&self, subject: Subject) -> Result<ReadPoint> {
        match subject {
            Subject::Root(root) => Ok(ReadPoint::Root(root)),
            Subject::Pin(ticket) => Ok(ReadPoint::Held(self.owned(ticket)?)),
        }
    }

    fn begin(&mut self, name: String) -> Result<Reply> {
        if self.batch.is_some() {
            return Err(Error::new(
                Kind::Busy,
                "connection already has an open batch",
            ));
        }
        let branch = self.db.branch(&name)?;
        if !branch.writable() {
            return Err(Error::new(
                Kind::ReadOnly,
                "cannot stage a batch for a frozen branch",
            ));
        }
        let batch = Batch {
            branch: branch.id,
            starting_head: branch.view.head().through,
            name,
            changes: BTreeMap::new(),
        };
        let fields = batch.fields();
        self.batch = Some(batch);
        Ok(Reply::ok("begun", fields))
    }

    fn stage(&mut self, change: Change) -> Result<Reply> {
        let batch = self.batch.as_mut().ok_or_else(no_batch)?;
        let key = hex(&change.key);
        batch.push(change)?;
        Ok(Reply::ok(
            "staged-key",
            [key, batch.changes.len().to_string()],
        ))
    }

    fn commit(&mut self) -> Result<Reply> {
        let batch = self.batch.as_ref().ok_or_else(no_batch)?;
        let count = batch.changes.len();
        let revision = self
            .db
            .write_id(batch.branch, batch.changes.values().cloned().collect())?;
        self.batch = None;
        Ok(Reply::ok(
            "committed",
            [revision.to_string(), count.to_string()],
        ))
    }

    fn discard(&mut self) -> Result<Reply> {
        let batch = self.batch.take().ok_or_else(no_batch)?;
        Ok(Reply::ok("discarded", batch.fields()))
    }

    fn staged(&self) -> Result<Reply> {
        let batch = self.batch.as_ref().ok_or_else(no_batch)?;
        let mut reply = Reply::ok("staged", batch.fields());
        for change in batch.changes.values() {
            let kind = if change.value.is_some() {
                "set"
            } else {
                "unset"
            };
            let size = change.value.as_ref().map_or(0, Vec::len);
            reply.row(
                "pending",
                [hex(&change.key), kind.to_owned(), size.to_string()],
            )?;
        }
        Ok(reply)
    }
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        self.db.release_many(std::mem::take(&mut self.pins));
    }
}

fn no_batch() -> Error {
    Error::missing("connection has no open batch")
}

fn seq(kind: &str, revision: Revision) -> Reply {
    Reply::ok(kind, [revision.to_string()])
}
