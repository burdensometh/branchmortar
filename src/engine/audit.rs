use std::collections::BTreeMap;

use crate::disk::{Error, Result};
use crate::graph::{BranchId, Layer, Revision, View};
use crate::journal::{Event, Replay};
use crate::tables::{Change, History, Range, Row, Stamp, StoreCheck};

use super::{Database, ReadPoint};

const MAX_KEYS: usize = 65536;
const MAX_BYTES: usize = 64 * 1024 * 1024;
const MAX_DIFFERENCES: usize = 32;

#[derive(Debug)]
pub struct Mismatch {
    pub layer: Layer,
    pub key: Vec<u8>,
    pub expected: Option<Stamp>,
    pub actual: Option<Stamp>,
}

#[derive(Debug)]
pub struct LayerAudit {
    pub layer: Layer,
    pub expected_rows: usize,
    pub actual_rows: usize,
    pub mismatches: usize,
}

#[derive(Debug)]
pub struct Audit {
    pub wal: Replay,
    pub tables: StoreCheck,
    pub layers: Vec<LayerAudit>,
    pub mismatches: usize,
    pub examples: Vec<Mismatch>,
}

impl Database {
    pub fn audit(&self, point: &ReadPoint, range: &Range) -> Result<Audit> {
        range.validate()?;
        let state = self.read_state()?;
        let view = point.view(&state)?;
        let tables = state.store.check()?;
        let mut oracle = Oracle::new(view, range);
        let wal = state.journal.visit(|info, event| {
            match event {
                Event::Write { branch, changes }
                | Event::Publish {
                    branch, changes, ..
                }
                | Event::ImportRow {
                    branch, changes, ..
                } => {
                    oracle.apply(branch, info.revision, changes)?;
                }
                _ => (),
            }
            Ok(())
        })?;
        let mut audit = Audit {
            wal,
            tables,
            layers: Vec::new(),
            mismatches: 0,
            examples: Vec::new(),
        };
        for layer in view.layers() {
            let expected = oracle
                .layers
                .remove(&layer.branch)
                .ok_or_else(|| Error::corrupt("audit lost a captured layer"))?;
            audit.compare(*layer, &state.history, range, expected.rows);
        }
        Ok(audit)
    }
}

struct LayerHistory {
    horizon: Revision,
    rows: BTreeMap<Vec<u8>, Row>,
}

struct Oracle<'a> {
    layers: BTreeMap<BranchId, LayerHistory>,
    keys: usize,
    bytes: usize,
    range: &'a Range,
}

impl<'a> Oracle<'a> {
    fn new(view: &View, range: &'a Range) -> Self {
        let layers = view
            .layers()
            .iter()
            .map(|layer| {
                (
                    layer.branch,
                    LayerHistory {
                        horizon: layer.through,
                        rows: BTreeMap::new(),
                    },
                )
            })
            .collect();
        Self {
            layers,
            keys: 0,
            bytes: 0,
            range,
        }
    }

    fn apply(&mut self, branch: BranchId, revision: Revision, changes: Vec<Change>) -> Result<()> {
        let Some(layer) = self.layers.get_mut(&branch) else {
            return Ok(());
        };
        if revision > layer.horizon {
            return Ok(());
        }
        for change in changes {
            if !within_bounds(self.range, &change.key) {
                continue;
            }
            let bytes = owned_bytes(&change);
            let version = Row {
                stamp: Stamp { branch, revision },
                change,
            };
            match layer.rows.insert(version.change.key.clone(), version) {
                Some(previous) => self.bytes -= owned_bytes(&previous.change),
                None => self.keys += 1,
            }
            self.bytes += bytes;
            if self.keys > MAX_KEYS || self.bytes > MAX_BYTES {
                return Err(Error::limit(
                    "WAL audit exceeds the root budget; narrow the key interval",
                ));
            }
        }
        Ok(())
    }
}

fn owned_bytes(change: &Change) -> usize {
    2 * change.key.len() + change.value.as_ref().map_or(0, Vec::len)
}

fn within_bounds(range: &Range, key: &[u8]) -> bool {
    range.start.as_deref().is_none_or(|start| start <= key)
        && range.end.as_deref().is_none_or(|end| key < end)
        && range.after.as_deref().is_none_or(|after| after < key)
}

impl Audit {
    fn compare(
        &mut self,
        layer: Layer,
        history: &History,
        range: &Range,
        expected: BTreeMap<Vec<u8>, Row>,
    ) {
        use std::cmp::Ordering;

        let mut stat = LayerAudit {
            layer,
            expected_rows: expected.len(),
            actual_rows: 0,
            mismatches: 0,
        };
        let mut expected = expected.iter().peekable();
        let mut actual = history.audit_layer(layer, range).peekable();
        loop {
            let order = match (expected.peek(), actual.peek()) {
                (Some((key, _)), Some((other, _))) => key.as_slice().cmp(other),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => break,
            };
            let difference = match order {
                Ordering::Less => expected
                    .next()
                    .map(|(key, expected)| (key.as_slice(), Some(expected.stamp), None)),
                Ordering::Greater => {
                    stat.actual_rows += 1;
                    actual
                        .next()
                        .map(|(key, actual)| (key, None, Some(actual.stamp)))
                }
                Ordering::Equal => {
                    stat.actual_rows += 1;
                    expected
                        .next()
                        .zip(actual.next())
                        .and_then(|((key, expected), (_, actual))| {
                            (expected != actual).then_some((
                                key.as_slice(),
                                Some(expected.stamp),
                                Some(actual.stamp),
                            ))
                        })
                }
            };
            if let Some((key, expected, actual)) = difference {
                stat.mismatches += 1;
                if self.examples.len() < MAX_DIFFERENCES {
                    self.examples.push(Mismatch {
                        layer,
                        key: key.to_vec(),
                        expected,
                        actual,
                    });
                }
            }
        }
        self.mismatches += stat.mismatches;
        self.layers.push(stat);
    }
}
