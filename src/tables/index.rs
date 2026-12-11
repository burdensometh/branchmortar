use std::collections::{btree_map, BTreeMap, BTreeSet};
use std::iter::Peekable;
use std::ops::Bound::{Excluded, Included, Unbounded};

use crate::disk::{Error, Result};
use crate::graph::{BranchId, Layer, Revision, View};

use super::{check_key, Cell, Change, Row, Stamp};

type Versions = BTreeMap<Revision, Row>;
type Keys = BTreeMap<Vec<u8>, Versions>;
type KeyIter<'a> = Peekable<btree_map::Range<'a, Vec<u8>, Versions>>;

const MAX_PAGE: usize = 1024;

#[derive(Debug)]
pub struct Visible {
    pub key: Vec<u8>,
    pub cell: Cell,
}

#[derive(Debug)]
pub struct Page {
    pub rows: Vec<Visible>,
    pub next_after: Option<Vec<u8>>,
}

#[derive(Debug)]
pub struct Delta {
    pub key: Vec<u8>,
    pub left: Cell,
    pub right: Cell,
}

#[derive(Debug)]
pub struct DeltaPage {
    pub rows: Vec<Delta>,
    pub next_after: Option<Vec<u8>>,
}

#[derive(Clone, Debug)]
pub struct Range {
    pub start: Option<Vec<u8>>,
    pub end: Option<Vec<u8>>,
    pub after: Option<Vec<u8>>,
    pub limit: usize,
    pub include_deleted: bool,
}

impl Range {
    pub fn validate(&self) -> Result<()> {
        for bound in [&self.start, &self.end, &self.after].into_iter().flatten() {
            check_key(bound)?;
        }
        if self.limit == 0 || self.limit > MAX_PAGE {
            return Err(Error::invalid(format!(
                "page limit must be 1 to {MAX_PAGE}"
            )));
        }
        if let (Some(start), Some(end)) = (&self.start, &self.end) {
            if start >= end {
                return Err(Error::invalid("range start must precede end"));
            }
        }
        Ok(())
    }
}

#[derive(Default)]
pub struct History {
    branches: BTreeMap<BranchId, Keys>,
    pending: Vec<Row>,
    row_count: usize,
}

impl History {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, row: Row, pending: bool) -> Result<()> {
        let versions = self
            .branches
            .entry(row.stamp.branch)
            .or_default()
            .entry(row.change.key.clone())
            .or_default();
        match versions.entry(row.stamp.revision) {
            btree_map::Entry::Occupied(entry) if entry.get() == &row => {
                if pending {
                    return Err(Error::corrupt("new append repeats a physical key revision"));
                }
            }
            btree_map::Entry::Occupied(_) => {
                return Err(Error::corrupt(
                    "two different rows have the same key revision",
                ));
            }
            btree_map::Entry::Vacant(entry) => {
                if pending {
                    self.pending.push(row.clone());
                }
                entry.insert(row);
                self.row_count += 1;
            }
        }
        Ok(())
    }

    pub fn append(&mut self, stamp: Stamp, changes: &[Change]) -> Result<()> {
        for change in changes {
            self.insert(
                Row {
                    stamp,
                    change: change.clone(),
                },
                true,
            )?;
        }
        Ok(())
    }

    fn at_layer(&self, layer: Layer, key: &[u8]) -> Option<&Row> {
        self.branches
            .get(&layer.branch)?
            .get(key)?
            .range(..=layer.through)
            .next_back()
            .map(|(_, row)| row)
    }

    pub fn local_cell(&self, layer: Layer, key: &[u8]) -> Cell {
        self.at_layer(layer, key).map_or(Cell::Missing, Row::cell)
    }

    /// Whether the branch holds a stored version of `key` past `revision`.
    pub fn has_version_after(&self, branch: BranchId, key: &[u8], revision: Revision) -> bool {
        self.branches
            .get(&branch)
            .and_then(|keys| keys.get(key))
            .is_some_and(|versions| versions.keys().next_back().is_some_and(|last| *last > revision))
    }

    pub fn get(&self, view: &View, key: &[u8]) -> Cell {
        view.layers()
            .iter()
            .find_map(|layer| self.at_layer(*layer, key))
            .map_or(Cell::Missing, Row::cell)
    }

    pub fn modified_keys(
        &self,
        branch: BranchId,
        after: Revision,
        through: Revision,
    ) -> impl Iterator<Item = &[u8]> {
        self.branches
            .get(&branch)
            .into_iter()
            .flatten()
            .filter(move |(_, versions)| {
                versions
                    .range((Excluded(after), Included(through)))
                    .next()
                    .is_some()
            })
            .map(|(key, _)| key.as_slice())
    }

    pub fn scan(&self, view: &View, range: &Range) -> Result<Page> {
        range.validate()?;
        let mut layers = self.candidates(view.layers().iter().copied(), range);
        let mut rows: Vec<Visible> = Vec::with_capacity(range.limit);
        let mut next_after = None;
        while let Some(key) = next_key(&mut layers) {
            let mut found = None;
            for (through, candidates) in &mut layers {
                if candidates
                    .peek()
                    .is_some_and(|(candidate, _)| candidate.as_slice() == key.as_slice())
                {
                    if let Some((_, versions)) = candidates.next() {
                        if found.is_none() {
                            found = versions.range(..=*through).next_back().map(|(_, row)| row);
                        }
                    }
                }
            }
            let Some(row) = found else {
                continue;
            };
            if !range.include_deleted && row.change.value.is_none() {
                continue;
            }
            if rows.len() == range.limit {
                next_after = rows.last().map(|entry| entry.key.clone());
                break;
            }
            rows.push(Visible {
                key,
                cell: row.cell(),
            });
        }
        Ok(Page { rows, next_after })
    }

    pub fn diff(
        &self,
        left: &View,
        right: &View,
        range: &Range,
        compare_stamp: bool,
    ) -> Result<DeltaPage> {
        range.validate()?;
        if left == right {
            return Ok(DeltaPage {
                rows: Vec::new(),
                next_after: None,
            });
        }
        let combined: BTreeSet<_> = left
            .layers()
            .iter()
            .chain(right.layers())
            .copied()
            .collect();
        let mut candidates = self.candidates(combined, range);
        let mut rows: Vec<Delta> = Vec::with_capacity(range.limit);
        let mut next_after = None;
        while let Some(key) = next_key(&mut candidates) {
            for (_, layer) in &mut candidates {
                if layer
                    .peek()
                    .is_some_and(|(entry, _)| entry.as_slice() == key.as_slice())
                {
                    layer.next();
                }
            }
            let left = self.get(left, &key);
            let right = self.get(right, &key);
            let identical = if compare_stamp {
                left == right
            } else {
                left.same_content(&right)
            };
            if identical {
                continue;
            }
            if rows.len() == range.limit {
                next_after = rows.last().map(|delta| delta.key.clone());
                break;
            }
            rows.push(Delta { key, left, right });
        }
        Ok(DeltaPage { rows, next_after })
    }

    pub fn audit_layer<'a>(
        &'a self,
        layer: Layer,
        range: &'a Range,
    ) -> impl Iterator<Item = (&'a [u8], &'a Row)> + 'a {
        self.candidates(std::iter::once(layer), range)
            .into_iter()
            .flat_map(move |(_, keys)| {
                keys.filter_map(move |(key, versions)| {
                    let row = versions.range(..=layer.through).next_back()?.1;
                    Some((key.as_slice(), row))
                })
            })
    }

    fn candidates<'a>(
        &'a self,
        layers: impl IntoIterator<Item = Layer>,
        range: &'a Range,
    ) -> Vec<(Revision, KeyIter<'a>)> {
        let lower = match (&range.start, &range.after) {
            (Some(start), Some(after)) if start > after => Included(start),
            (_, Some(after)) => Excluded(after),
            (Some(start), None) => Included(start),
            (None, None) => Unbounded,
        };
        let upper = range.end.as_ref().map_or(Unbounded, Excluded);
        if let (Some(after), Some(end)) = (&range.after, &range.end) {
            if after >= end {
                return Vec::new();
            }
        }
        layers
            .into_iter()
            .filter_map(|layer| {
                let keys = self.branches.get(&layer.branch)?;
                let range = keys.range::<Vec<u8>, _>((lower, upper)).peekable();
                Some((layer.through, range))
            })
            .collect()
    }

    pub fn rows_for_roots(&self, roots: &BTreeSet<View>) -> Vec<Row> {
        let mut cutoffs = BTreeMap::<BranchId, BTreeSet<Revision>>::new();
        for root in roots {
            for layer in root.layers() {
                cutoffs
                    .entry(layer.branch)
                    .or_default()
                    .insert(layer.through);
            }
        }
        let mut retained = Vec::new();
        for (branch, bounds) in cutoffs {
            let Some(keys) = self.branches.get(&branch) else {
                continue;
            };
            for versions in keys.values() {
                let mut last = None;
                for through in &bounds {
                    if let Some((revision, row)) = versions.range(..=*through).next_back() {
                        if last != Some(*revision) {
                            retained.push(row.clone());
                            last = Some(*revision);
                        }
                    }
                }
            }
        }
        retained
    }

    pub fn match_wal(&self, stamp: Stamp, changes: &[Change]) -> Result<usize> {
        let Some(keys) = self.branches.get(&stamp.branch) else {
            return Ok(0);
        };
        let mut matched = 0;
        for change in changes {
            if let Some(row) = keys
                .get(&change.key)
                .and_then(|rows| rows.get(&stamp.revision))
            {
                if row.change != *change {
                    return Err(Error::corrupt("sorted key value differs from the WAL"));
                }
                matched += 1;
            }
        }
        Ok(matched)
    }

    pub fn row_count(&self) -> usize {
        self.row_count
    }

    pub fn pending(&self) -> &[Row] {
        &self.pending
    }

    pub fn clear_pending(&mut self) {
        self.pending.clear();
    }
}

fn next_key(layers: &mut [(Revision, KeyIter<'_>)]) -> Option<Vec<u8>> {
    layers
        .iter_mut()
        .filter_map(|(_, layer)| layer.peek().map(|(key, _)| key.as_slice()))
        .min()
        .map(<[u8]>::to_vec)
}
