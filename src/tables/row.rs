use crate::disk::{Decoder, Encoder, Error, Result};
use crate::graph::{BranchId, Revision};

pub const MAX_KEY: usize = 256;
pub const MAX_VALUE: usize = 16384;
pub const MAX_BATCH: usize = 256;

pub fn check_key(key: &[u8]) -> Result<()> {
    if key.is_empty() || key.len() > MAX_KEY {
        return Err(Error::invalid("keys must contain 1 to 256 bytes"));
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Change {
    pub key: Vec<u8>,
    pub value: Option<Vec<u8>>,
}

impl Change {
    pub fn put(key: impl Into<Vec<u8>>, value: impl Into<Vec<u8>>) -> Self {
        Self {
            key: key.into(),
            value: Some(value.into()),
        }
    }

    pub fn delete(key: impl Into<Vec<u8>>) -> Self {
        Self {
            key: key.into(),
            value: None,
        }
    }

    pub fn check(&self) -> Result<()> {
        check_key(&self.key)?;
        if self
            .value
            .as_ref()
            .is_some_and(|bytes| bytes.len() > MAX_VALUE)
        {
            return Err(Error::limit("value exceeds 16384 bytes"));
        }
        Ok(())
    }

    pub fn encode(&self, encoder: &mut Encoder) -> Result<()> {
        encoder.bytes(&self.key)?;
        encode_value(&self.value, encoder)
    }

    pub fn decode(decoder: &mut Decoder<'_>) -> Result<Self> {
        let key = decoder.bytes(MAX_KEY)?.to_vec();
        if key.is_empty() {
            return Err(Error::corrupt("empty encoded key"));
        }
        Ok(Self {
            key,
            value: decode_value(decoder)?,
        })
    }
}

pub fn check_batch(changes: &[Change], limit: usize) -> Result<()> {
    if changes.is_empty() {
        return Err(Error::invalid("empty batch"));
    }
    if changes.len() > limit {
        return Err(Error::limit(format!("batch exceeds {limit} keys")));
    }
    let mut previous: Option<&[u8]> = None;
    for change in changes {
        change.check()?;
        if previous.is_some_and(|key| key >= change.key.as_slice()) {
            return Err(Error::invalid(
                "batch keys must be distinct and in ascending order",
            ));
        }
        previous = Some(&change.key);
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Stamp {
    pub branch: BranchId,
    pub revision: Revision,
}

impl Stamp {
    pub fn encode(self, encoder: &mut Encoder) {
        encoder.u64(self.branch);
        encoder.u64(self.revision);
    }

    pub fn decode(decoder: &mut Decoder<'_>) -> Result<Self> {
        let stamp = Self {
            branch: decoder.u64()?,
            revision: decoder.u64()?,
        };
        if stamp.revision == 0 || stamp.branch >= stamp.revision {
            return Err(Error::corrupt("invalid key version identity"));
        }
        Ok(stamp)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Cell {
    Missing,
    Deleted { stamp: Stamp },
    Value { stamp: Stamp, bytes: Vec<u8> },
}

impl Cell {
    pub fn stamp(&self) -> Option<Stamp> {
        match self {
            Self::Missing => None,
            Self::Deleted { stamp } | Self::Value { stamp, .. } => Some(*stamp),
        }
    }

    pub fn is_value(&self) -> bool {
        matches!(self, Self::Value { .. })
    }

    pub fn same_content(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Missing, Self::Missing) => true,
            (Self::Deleted { .. }, Self::Deleted { .. }) => true,
            (Self::Value { bytes: left, .. }, Self::Value { bytes: right, .. }) => left == right,
            _ => false,
        }
    }

    pub fn as_change(&self, key: &[u8]) -> Option<Change> {
        match self {
            Self::Missing => None,
            Self::Deleted { .. } => Some(Change::delete(key)),
            Self::Value { bytes, .. } => Some(Change::put(key, bytes.as_slice())),
        }
    }

    pub fn encode(&self, encoder: &mut Encoder) -> Result<()> {
        match self {
            Self::Missing => encoder.u8(0),
            Self::Deleted { stamp } => {
                encoder.u8(1);
                stamp.encode(encoder);
            }
            Self::Value { stamp, bytes } => {
                encoder.u8(2);
                stamp.encode(encoder);
                encoder.bytes(bytes)?;
            }
        }
        Ok(())
    }

    pub fn decode(decoder: &mut Decoder<'_>) -> Result<Self> {
        match decoder.u8()? {
            0 => Ok(Self::Missing),
            1 => Ok(Self::Deleted {
                stamp: Stamp::decode(decoder)?,
            }),
            2 => Ok(Self::Value {
                stamp: Stamp::decode(decoder)?,
                bytes: decoder.bytes(MAX_VALUE)?.to_vec(),
            }),
            tag => Err(Error::corrupt(format!("unknown cell classification {tag}"))),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Row {
    pub stamp: Stamp,
    pub change: Change,
}

impl Row {
    pub fn order(&self) -> (BranchId, &[u8], Revision) {
        (self.stamp.branch, &self.change.key, self.stamp.revision)
    }

    pub fn cell(&self) -> Cell {
        match &self.change.value {
            Some(value) => Cell::Value {
                stamp: self.stamp,
                bytes: value.clone(),
            },
            None => Cell::Deleted { stamp: self.stamp },
        }
    }

    pub fn encode(&self, encoder: &mut Encoder) -> Result<()> {
        self.stamp.encode(encoder);
        self.change.encode(encoder)
    }

    pub fn decode(decoder: &mut Decoder<'_>) -> Result<Self> {
        Ok(Self {
            stamp: Stamp::decode(decoder)?,
            change: Change::decode(decoder)?,
        })
    }
}

fn encode_value(value: &Option<Vec<u8>>, encoder: &mut Encoder) -> Result<()> {
    match value {
        None => encoder.u8(0),
        Some(value) => {
            encoder.u8(1);
            encoder.bytes(value)?;
        }
    }
    Ok(())
}

fn decode_value(decoder: &mut Decoder<'_>) -> Result<Option<Vec<u8>>> {
    match decoder.u8()? {
        0 => Ok(None),
        1 => Ok(Some(decoder.bytes(MAX_VALUE)?.to_vec())),
        tag => Err(Error::corrupt(format!("unknown value tag {tag}"))),
    }
}
