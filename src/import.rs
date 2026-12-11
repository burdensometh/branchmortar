use std::collections::BTreeMap;

use crate::archive::ArchiveSummary;
use crate::disk::{label, Decoder, Encoder, Error, Result};
use crate::graph::{BranchId, Layer, Revision, View, MAX_DEPTH};

/// Identity of an archive inside the journal. Two imports carrying the same
/// source name and content digest are the same archive, which makes a retried
/// import idempotent even if the first run crashed after its seal frame became
/// durable but before the client saw the reply.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct ImportKey {
    pub source_name: String,
    pub digest: u32,
}

impl ImportKey {
    pub fn new(source_name: &str, digest: u32) -> Result<Self> {
        label(source_name)?;
        Ok(Self {
            source_name: source_name.to_owned(),
            digest,
        })
    }

    pub fn encode(&self, encoder: &mut Encoder) -> Result<()> {
        encoder.string(&self.source_name)?;
        encoder.u32(self.digest);
        Ok(())
    }

    pub fn decode(decoder: &mut Decoder<'_>) -> Result<Self> {
        let source_name = decoder.string(64)?;
        label(&source_name).map_err(|err| Error::corrupt(err.to_string()))?;
        Ok(Self {
            source_name,
            digest: decoder.u32()?,
        })
    }
}

/// How one layer of the foreign view maps onto a fresh local branch identity.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LayerOrigin {
    pub local: BranchId,
    pub source: BranchId,
    pub source_through: Revision,
}

/// The durable description of an imported snapshot. `layers` runs from the
/// imported head towards the source root, mirroring `view.layers()`.
#[derive(Clone, Debug)]
pub struct ImportRecord {
    pub name: String,
    pub key: ImportKey,
    pub made_at: Revision,
    pub source_view: View,
    pub view: View,
    pub summary: ArchiveSummary,
    pub layers: Vec<LayerOrigin>,
    /// Local `(branch, revision)` to the source revision whose visible rows were
    /// written there. Several local revisions can share one source revision when
    /// a source batch wrote many keys at once.
    pub revisions: BTreeMap<(BranchId, Revision), Revision>,
}

impl ImportRecord {
    pub fn head(&self) -> Layer {
        self.view.head()
    }

    pub fn origin(&self, branch: BranchId) -> Option<&LayerOrigin> {
        self.layers.iter().find(|layer| layer.local == branch)
    }
}

/// Result of a successful import, returned to the client.
#[derive(Clone, Debug)]
pub struct ImportSummary {
    pub name: String,
    pub source_name: String,
    pub made_at: Revision,
    pub head: Layer,
    pub rows: u64,
    pub deleted: u64,
    pub payload: u64,
    pub digest: u32,
}

impl ImportSummary {
    pub fn from_record(record: &ImportRecord) -> Self {
        Self {
            name: record.name.clone(),
            source_name: record.key.source_name.clone(),
            made_at: record.made_at,
            head: record.head(),
            rows: record.summary.rows,
            deleted: record.summary.deleted,
            payload: record.summary.payload,
            digest: record.summary.digest,
        }
    }
}

/// Builds the local view for an imported archive. `order` lists the imported
/// layers from the source root towards the head, each as `(local branch,
/// highest local revision written into it)`. The view is self-contained: it
/// roots in an empty layer of the local main branch, so no local main rows ever
/// leak into the imported snapshot.
pub fn assemble_view(order: &[(BranchId, Revision)]) -> Result<View> {
    if order.is_empty() {
        return Err(Error::corrupt("import has no source layers"));
    }
    if order.len() + 1 > MAX_DEPTH {
        return Err(Error::limit("imported view exceeds the maximum depth"));
    }
    let mut layers = Vec::with_capacity(order.len() + 1);
    for (local, through) in order.iter().rev() {
        layers.push(Layer {
            branch: *local,
            through: *through,
        });
    }
    layers.push(Layer {
        branch: 0,
        through: 0,
    });
    View::from_layers(layers)
}

/// Local identities used while importing, in root-to-head order. Each entry is
/// the ImportOpen revision and the highest row revision written into that layer.
struct PendingLayer {
    source: BranchId,
    source_through: Revision,
    through: Revision,
    revisions: BTreeMap<Revision, Revision>,
}

struct PendingBatch {
    key: ImportKey,
    name: String,
    source_view: View,
    summary: ArchiveSummary,
    layers: BTreeMap<BranchId, PendingLayer>,
}

/// Import frames that have been journaled but not yet sealed. Nothing here is
/// reachable through a snapshot name, so an interrupted import never exposes a
/// partial snapshot after reopen.
#[derive(Default)]
pub struct PendingImports {
    batches: BTreeMap<Revision, PendingBatch>,
}

impl PendingImports {
    /// Opens the first (root) layer of a new import. The opening frame's WAL
    /// revision becomes the batch identity and the first local layer identity.
    #[allow(clippy::too_many_arguments)]
    pub fn open(
        &mut self,
        batch: Revision,
        key: ImportKey,
        name: String,
        source_view: View,
        summary: ArchiveSummary,
        source: BranchId,
        source_through: Revision,
    ) -> Result<()> {
        if self.batches.contains_key(&batch) {
            return Err(Error::corrupt("import batch was begun twice"));
        }
        if source_view.layers().last().map(|layer| layer.branch) != Some(0) {
            return Err(Error::corrupt("import source view does not root in main"));
        }
        if source_view.layers().len() + 1 > MAX_DEPTH {
            return Err(Error::limit(
                "imported view would exceed the maximum ancestor depth",
            ));
        }
        if source_through < source {
            return Err(Error::corrupt(
                "import source layer horizon precedes its branch identity",
            ));
        }
        // A crashed attempt can leave an unfinished batch for the same archive.
        // The retry starts fresh under a new batch identity; the abandoned rows
        // are never referenced by a snapshot.
        self.batches.retain(|_, pending| pending.key != key);
        let mut layers = BTreeMap::new();
        layers.insert(
            batch,
            PendingLayer {
                source,
                source_through,
                through: batch,
                revisions: BTreeMap::new(),
            },
        );
        self.batches.insert(
            batch,
            PendingBatch {
                key,
                name,
                source_view,
                summary,
                layers,
            },
        );
        Ok(())
    }

    pub fn layer(
        &mut self,
        batch: Revision,
        local: BranchId,
        source: BranchId,
        source_through: Revision,
    ) -> Result<()> {
        let pending = self
            .batches
            .get_mut(&batch)
            .ok_or_else(|| Error::corrupt("import layer precedes its batch"))?;
        if pending.layers.contains_key(&local) {
            return Err(Error::corrupt("import reuses a local branch identity"));
        }
        if local == 0 {
            return Err(Error::corrupt("import cannot reuse the main branch identity"));
        }
        if source_through < source {
            return Err(Error::corrupt(
                "import source layer horizon precedes its branch identity",
            ));
        }
        pending.layers.insert(
            local,
            PendingLayer {
                source,
                source_through,
                through: local,
                revisions: BTreeMap::new(),
            },
        );
        Ok(())
    }

    pub fn row(
        &mut self,
        batch: Revision,
        local: BranchId,
        revision: Revision,
        source_revision: Revision,
    ) -> Result<()> {
        let pending = self
            .batches
            .get_mut(&batch)
            .ok_or_else(|| Error::corrupt("import row precedes its batch"))?;
        let layer = pending
            .layers
            .get_mut(&local)
            .ok_or_else(|| Error::corrupt("import row precedes its branch allocation"))?;
        if revision <= local {
            return Err(Error::corrupt(
                "import row revision does not follow its branch",
            ));
        }
        if source_revision > layer.source_through || source_revision < layer.source {
            return Err(Error::corrupt(
                "import row source revision lies outside its layer",
            ));
        }
        layer.through = layer.through.max(revision);
        if layer.revisions.insert(revision, source_revision).is_some() {
            return Err(Error::corrupt("import row revision was written twice"));
        }
        Ok(())
    }

    /// Reconstructs the local view and layer origins for a sealed batch. The
    /// supplied `slots` come from the durable batch record: they list the local
    /// layer identities and highest revision written to each, root-to-head.
    pub fn seal(
        &mut self,
        batch: Revision,
        view: &View,
        slots: &[(BranchId, Revision)],
    ) -> Result<ImportRecord> {
        let pending = self
            .batches
            .remove(&batch)
            .ok_or_else(|| Error::corrupt("import seal has no matching batch"))?;
        let source_layers = pending.source_view.layers();
        if pending.layers.len() != source_layers.len() {
            return Err(Error::corrupt(
                "import wrote a different number of layers than the source view",
            ));
        }
        let derived = assemble_view(slots)?;
        if derived != *view {
            return Err(Error::corrupt(
                "import seal view differs from the recorded layers",
            ));
        }
        let mut origins = Vec::with_capacity(source_layers.len());
        let mut revisions = BTreeMap::new();
        let mut seen = std::collections::BTreeSet::new();
        for ((local, through), source) in slots.iter().zip(source_layers.iter().rev()) {
            let state = pending
                .layers
                .get(local)
                .ok_or_else(|| Error::corrupt("import seal references an unopened layer"))?;
            if state.source != source.branch || state.source_through != source.through {
                return Err(Error::corrupt(
                    "import layer does not match the source view",
                ));
            }
            if state.through != *through {
                return Err(Error::corrupt(
                    "import layer horizon differs from the sealed record",
                ));
            }
            if !seen.insert(*local) {
                return Err(Error::corrupt("import layer appears twice in the seal"));
            }
            origins.push(LayerOrigin {
                local: *local,
                source: state.source,
                source_through: state.source_through,
            });
            for (local_revision, source_revision) in &state.revisions {
                revisions.insert((*local, *local_revision), *source_revision);
            }
        }
        Ok(ImportRecord {
            name: pending.name,
            key: pending.key,
            made_at: batch,
            source_view: pending.source_view,
            view: derived,
            summary: pending.summary,
            layers: origins,
            revisions,
        })
    }

    /// Root-to-head layer slots recorded for a batch, used to rebuild its view.
    pub fn order(&self, batch: Revision) -> Option<Vec<(BranchId, Revision)>> {
        let pending = self.batches.get(&batch)?;
        Some(
            pending
                .layers
                .iter()
                .map(|(local, layer)| (*local, layer.through))
                .collect(),
        )
    }
}

/// Every published import plus the flat lookup tables used to translate a
/// physical `(branch, revision)` back to the archive it came from.
#[derive(Default)]
pub struct Imports {
    records: BTreeMap<String, ImportRecord>,
    origin: BTreeMap<BranchId, LayerOrigin>,
    revisions: BTreeMap<(BranchId, Revision), Revision>,
    pub pending: PendingImports,
}

impl Imports {
    pub fn by_key(&self, key: &ImportKey) -> Option<&ImportRecord> {
        self.records.values().find(|record| &record.key == key)
    }

    pub fn by_name(&self, name: &str) -> Option<&ImportRecord> {
        self.records.get(name)
    }

    pub fn records(&self) -> impl Iterator<Item = &ImportRecord> {
        self.records.values()
    }

    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn insert(&mut self, record: ImportRecord) -> Result<()> {
        if self.records.contains_key(&record.name) {
            return Err(Error::corrupt("import snapshot name was already published"));
        }
        for layer in &record.layers {
            if self.origin.insert(layer.local, *layer).is_some() {
                return Err(Error::corrupt(
                    "import reused a local branch identity from another archive",
                ));
            }
        }
        for ((branch, revision), source_revision) in &record.revisions {
            self.revisions
                .insert((*branch, *revision), *source_revision);
        }
        self.records.insert(record.name.clone(), record);
        Ok(())
    }

    pub fn record_for_view(&self, view: &View) -> Option<&ImportRecord> {
        self.records.values().find(|record| record.view == *view)
    }

    pub fn remove_name(&mut self, name: &str) -> Option<ImportRecord> {
        let record = self.records.remove(name)?;
        for layer in &record.layers {
            self.origin.remove(&layer.local);
        }
        for (branch, revision) in record.revisions.keys() {
            self.revisions.remove(&(*branch, *revision));
        }
        Some(record)
    }

    /// Translates a physical cell stamp back to the branch and revision the
    /// cell originally came from, but only while reading the exact imported
    /// snapshot. A branch derived from the snapshot reports its own local
    /// identities, which keeps its view, scanned rows and export archive
    /// mutually consistent.
    pub fn translate_cell(
        &self,
        view: &View,
        cell: &crate::tables::Cell,
    ) -> crate::tables::Cell {
        use crate::tables::Cell;
        if self.record_for_view(view).is_none() {
            return cell.clone();
        }
        match cell {
            Cell::Missing => Cell::Missing,
            Cell::Deleted { stamp } => match self.source_stamp(stamp) {
                Some(source) => Cell::Deleted { stamp: source },
                None => cell.clone(),
            },
            Cell::Value { stamp, bytes } => match self.source_stamp(stamp) {
                Some(source) => Cell::Value {
                    stamp: source,
                    bytes: bytes.clone(),
                },
                None => cell.clone(),
            },
        }
    }

    pub fn source_stamp(&self, stamp: &crate::tables::Stamp) -> Option<crate::tables::Stamp> {
        let layer = self.origin.get(&stamp.branch)?;
        let source = self
            .revisions
            .get(&(stamp.branch, stamp.revision))
            .copied()?;
        Some(crate::tables::Stamp {
            branch: layer.source,
            revision: source,
        })
    }

    /// Translates a single physical layer to the source identity it came from,
    /// for a trace performed against the exact imported snapshot.
    pub fn translate_layer(&self, view: &View, layer: Layer) -> Layer {
        if self.record_for_view(view).is_none() {
            return layer;
        }
        match self.origin.get(&layer.branch) {
            Some(origin) => Layer {
                branch: origin.source,
                through: origin.source_through,
            },
            None => layer,
        }
    }

    /// Reports an imported snapshot's view in the source archive's identities.
    /// A branch derived from the snapshot keeps its local identities, because
    /// its head is a local object and mixing foreign and local identities in one
    /// chain would misrepresent where it came from. Cells and trace layers are
    /// still translated per physical stamp, so inherited rows always report the
    /// original branch and revision.
    pub fn translate_view(&self, view: &View) -> View {
        if self.record_for_view(view).is_none() {
            return view.clone();
        }
        let mut layers = Vec::with_capacity(view.layers().len());
        for layer in view.layers() {
            if let Some(origin) = self.origin.get(&layer.branch) {
                layers.push(Layer {
                    branch: origin.source,
                    through: origin.source_through,
                });
            } else if layer.branch != 0 {
                layers.push(*layer);
            }
            // The synthetic empty main root has no counterpart in the source
            // archive and is dropped once the foreign chain is translated.
        }
        View::from_layers(layers).unwrap_or_else(|_| view.clone())
    }
}
