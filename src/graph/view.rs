use std::collections::BTreeSet;

use crate::disk::{Decoder, Encoder, Error, Result};

pub type BranchId = u64;
pub type Revision = u64;
pub const MAX_DEPTH: usize = 32;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Layer {
    pub branch: BranchId,
    pub through: Revision,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct View {
    layers: Vec<Layer>,
}

impl View {
    pub fn main(through: Revision) -> Self {
        Self {
            layers: vec![Layer { branch: 0, through }],
        }
    }

    pub fn fork(&self, id: BranchId) -> Result<Self> {
        if self.layers.len() == MAX_DEPTH {
            return Err(Error::limit(
                "branch would exceed the maximum ancestor depth",
            ));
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
        Ok(Self { layers })
    }

    pub fn advance(&self, through: Revision) -> Result<Self> {
        if through <= self.head().through {
            return Err(Error::corrupt("branch revision did not advance"));
        }
        let mut layers = self.layers.clone();
        layers[0].through = through;
        Ok(Self { layers })
    }

    pub fn head(&self) -> Layer {
        self.layers[0]
    }

    pub fn base(&self) -> Option<Self> {
        if self.layers.len() == 1 {
            return None;
        }
        Some(Self {
            layers: self.layers[1..].to_vec(),
        })
    }

    pub fn layers(&self) -> &[Layer] {
        &self.layers
    }

    pub fn encode(&self, encoder: &mut Encoder) -> Result<()> {
        encoder.count(self.layers.len())?;
        for layer in &self.layers {
            encoder.u64(layer.branch);
            encoder.u64(layer.through);
        }
        Ok(())
    }

    /// Builds a view from already decoded layers, applying the same structural
    /// rules used when a view is read back from disk. Forking an imported or
    /// replayed snapshot relies on this to reject malformed ancestry before it
    /// reaches the catalog.
    pub fn from_layers(layers: Vec<Layer>) -> Result<Self> {
        if layers.is_empty() {
            return Err(Error::corrupt("view has no layers"));
        }
        if layers.len() > MAX_DEPTH {
            return Err(Error::limit("view exceeds the maximum ancestor depth"));
        }
        let mut seen = BTreeSet::new();
        for (position, layer) in layers.iter().enumerate() {
            if layer.branch > layer.through || !seen.insert(layer.branch) {
                return Err(Error::corrupt(
                    "view has an invalid layer identity or horizon",
                ));
            }
            if let Some(previous) = position.checked_sub(1).map(|index| &layers[index]) {
                if previous.branch <= layer.branch || previous.through <= layer.through {
                    return Err(Error::corrupt(
                        "view ancestry does not descend in revision order",
                    ));
                }
            }
        }
        if layers.last().map(|layer| layer.branch) != Some(0) {
            return Err(Error::corrupt("view does not terminate in main"));
        }
        Ok(Self { layers })
    }

    pub fn decode(decoder: &mut Decoder<'_>) -> Result<Self> {
        let count = decoder.count(MAX_DEPTH)?;
        let mut layers: Vec<Layer> = Vec::with_capacity(count);
        for _ in 0..count {
            layers.push(Layer {
                branch: decoder.u64()?,
                through: decoder.u64()?,
            });
        }
        Self::from_layers(layers)
    }
}
