use std::collections::BTreeSet;

use crate::disk::{Decoder, Encoder, Error, Result};

pub type BranchId = u64;
pub type Revision = u64;
/// Maximum logical ancestry depth; one flattened ancestor segment counts once.
pub const MAX_DEPTH: usize = 32;
/// Maximum number of physical layers a view may carry. Flattening keeps every
/// original layer so that reads, audits and archives keep their provenance, so
/// a long-lived chain may exceed `MAX_DEPTH` here even though its logical depth
/// stays bounded.
pub const MAX_LAYERS: usize = 4096;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Layer {
    pub branch: BranchId,
    pub through: Revision,
}

/// A view is an ordered chain of physical layers, head first, terminating in
/// main. `starts` partitions that chain into contiguous logical segments: the
/// first segment is always the view's own head layer and each further segment
/// is one ancestor generation. `fork` bounds `starts.len()`, so flattening an
/// ancestor chain works by fusing several physical layers into one segment
/// without moving or rewriting any key version.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct View {
    layers: Vec<Layer>,
    starts: Vec<usize>,
}

impl View {
    pub fn main(through: Revision) -> Self {
        Self {
            layers: vec![Layer { branch: 0, through }],
            starts: vec![0],
        }
    }

    pub fn fork(&self, id: BranchId) -> Result<Self> {
        if self.depth() == MAX_DEPTH {
            return Err(Error::limit(
                "branch would exceed the maximum ancestor depth",
            ));
        }
        if self.layers.len() == MAX_LAYERS {
            return Err(Error::limit("ancestor chain reached its layer limit"));
        }
        if id <= self.head().through {
            return Err(Error::corrupt("fork ID does not follow its parent view"));
        }
        let mut layers = Vec::with_capacity(self.layers.len() + 1);
        layers.push(Layer {
            branch: id,
            through: id,
        });
        layers.extend_from_slice(&self.layers);
        let mut starts = Vec::with_capacity(self.starts.len() + 1);
        starts.push(0);
        starts.extend(self.starts.iter().map(|start| start + 1));
        Ok(Self { layers, starts })
    }

    pub fn advance(&self, through: Revision) -> Result<Self> {
        if through <= self.head().through {
            return Err(Error::corrupt("branch revision did not advance"));
        }
        let mut layers = self.layers.clone();
        layers[0].through = through;
        Ok(Self {
            layers,
            starts: self.starts.clone(),
        })
    }

    /// Collapse every ancestor generation into a single logical segment while
    /// keeping the direct parent as that segment's head. The head layer stays
    /// its own segment, so a flattened non-main view has depth two, retains all
    /// physical layers (and therefore all key provenance) and still merges
    /// into its direct parent identity.
    pub fn flatten_ancestors(&self) -> Self {
        if self.layers.len() <= 1 {
            return self.clone();
        }
        Self {
            layers: self.layers.clone(),
            starts: vec![0, 1],
        }
    }

    pub fn head(&self) -> Layer {
        self.layers[0]
    }

    pub fn base(&self) -> Option<Self> {
        if self.layers.len() == 1 {
            return None;
        }
        let mut starts: Vec<usize> = self
            .starts
            .iter()
            .filter(|start| **start != 0)
            .map(|start| start - 1)
            .collect();
        if starts.first() != Some(&0) {
            starts.insert(0, 0);
        }
        Some(Self {
            layers: self.layers[1..].to_vec(),
            starts,
        })
    }

    pub fn layers(&self) -> &[Layer] {
        &self.layers
    }

    /// Number of logical ancestor segments, bounded by `MAX_DEPTH` at fork.
    pub fn depth(&self) -> usize {
        self.starts.len()
    }

    /// Physical layer offsets where a new logical segment begins.
    pub fn starts(&self) -> &[usize] {
        &self.starts
    }

    /// True when the ancestor chain has already been flattened to one segment.
    pub fn flattened(&self) -> bool {
        self.layers.len() <= 1 || self.starts.len() == 2
    }

    /// Whether the view carries a base whose ancestors are split across more
    /// than one logical generation, i.e. it still has depth to reclaim.
    pub fn has_segmented_ancestors(&self) -> bool {
        self.layers.len() > 1 && self.starts.len() > 2
    }

    /// Compare the physical layer identity of two views, ignoring how their
    /// ancestors are grouped. Merge identity is about captured revisions, not
    /// about whether an operator has since flattened a chain.
    pub fn same_layers(&self, other: &Self) -> bool {
        self.layers == other.layers
    }

    pub fn encode(&self, encoder: &mut Encoder) -> Result<()> {
        encoder.count(self.layers.len())?;
        for layer in &self.layers {
            encoder.u64(layer.branch);
            encoder.u64(layer.through);
        }
        encoder.count(self.starts.len())?;
        for start in &self.starts {
            encoder.count(*start)?;
        }
        Ok(())
    }

    pub fn decode(decoder: &mut Decoder<'_>) -> Result<Self> {
        let count = decoder.count(MAX_LAYERS)?;
        if count == 0 {
            return Err(Error::corrupt("view has no layers"));
        }
        let mut layers: Vec<Layer> = Vec::with_capacity(count);
        let mut seen = BTreeSet::new();
        for _ in 0..count {
            let layer = Layer {
                branch: decoder.u64()?,
                through: decoder.u64()?,
            };
            if layer.branch > layer.through || !seen.insert(layer.branch) {
                return Err(Error::corrupt(
                    "view has an invalid layer identity or horizon",
                ));
            }
            if let Some(previous) = layers.last() {
                if previous.branch <= layer.branch || previous.through <= layer.through {
                    return Err(Error::corrupt(
                        "view ancestry does not descend in revision order",
                    ));
                }
            }
            layers.push(layer);
        }
        if layers.last().map(|layer| layer.branch) != Some(0) {
            return Err(Error::corrupt("view does not terminate in main"));
        }
        let segments = decoder.count(MAX_DEPTH)?;
        if segments == 0 || segments > count {
            return Err(Error::corrupt("view has an invalid ancestor segment count"));
        }
        let mut starts = Vec::with_capacity(segments);
        for position in 0..segments {
            let start = decoder.count(count - 1)?;
            if position == 0 {
                if start != 0 {
                    return Err(Error::corrupt("view segments do not begin at its head"));
                }
            } else if start <= starts[position - 1] {
                return Err(Error::corrupt(
                    "view ancestor segments are not strictly ascending",
                ));
            } else if position == 1 && start != 1 {
                return Err(Error::corrupt("view head is not a single layer"));
            }
            starts.push(start);
        }
        Ok(Self { layers, starts })
    }
}
