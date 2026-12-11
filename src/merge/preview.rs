use crate::disk::{Decoder, Encoder, Error, Result};
use crate::graph::{BranchId, View};
use crate::tables::{Cell, Change, History, MAX_KEY};

pub const MAX_PLAN_KEYS: usize = 512;
const PLAN_BYTES: usize = 20 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Policy {
    Reject,
    Source,
    Target,
}

impl Policy {
    pub fn parse(name: &str) -> Result<Self> {
        match name {
            "reject" => Ok(Self::Reject),
            "source" => Ok(Self::Source),
            "target" => Ok(Self::Target),
            _ => Err(Error::invalid(
                "merge policy must be reject, source or target",
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reject => "reject",
            Self::Source => "source",
            Self::Target => "target",
        }
    }

    fn tag(self) -> u8 {
        match self {
            Self::Reject => 0,
            Self::Source => 1,
            Self::Target => 2,
        }
    }

    fn decode(decoder: &mut Decoder<'_>) -> Result<Self> {
        match decoder.u8()? {
            0 => Ok(Self::Reject),
            1 => Ok(Self::Source),
            2 => Ok(Self::Target),
            tag => Err(Error::corrupt(format!("unknown merge policy {tag}"))),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Disposition {
    Apply,
    Equivalent,
    Conflict,
}

impl Disposition {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Apply => "apply",
            Self::Equivalent => "equivalent",
            Self::Conflict => "conflict",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Entry {
    pub key: Vec<u8>,
    pub base: Cell,
    pub source: Cell,
    pub target: Cell,
}

impl Entry {
    pub fn disposition(&self) -> Disposition {
        if self.source.same_content(&self.target) {
            Disposition::Equivalent
        } else if self.target.same_content(&self.base) {
            Disposition::Apply
        } else {
            Disposition::Conflict
        }
    }

    fn encode(&self, encoder: &mut Encoder) -> Result<()> {
        encoder.bytes(&self.key)?;
        self.base.encode(encoder)?;
        self.source.encode(encoder)?;
        self.target.encode(encoder)
    }

    fn decode(decoder: &mut Decoder<'_>) -> Result<Self> {
        let key = decoder.bytes(MAX_KEY)?.to_vec();
        if key.is_empty() {
            return Err(Error::corrupt("empty merge key"));
        }
        Ok(Self {
            key,
            base: Cell::decode(decoder)?,
            source: Cell::decode(decoder)?,
            target: Cell::decode(decoder)?,
        })
    }

    fn value_bytes(&self) -> usize {
        let mut bytes = self.key.len();
        for cell in [&self.base, &self.source, &self.target] {
            if let Cell::Value { bytes: value, .. } = cell {
                bytes += value.len();
            }
        }
        bytes
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Plan {
    pub source: View,
    pub target: View,
    pub base: View,
    pub policy: Policy,
    pub entries: Vec<Entry>,
}

impl Plan {
    pub fn prepare(
        history: &History,
        source: View,
        target: View,
        base: View,
        policy: Policy,
    ) -> Result<Self> {
        let source_head = source.head();
        let mut entries = Vec::new();
        let mut bytes = 0;
        for key in
            history.modified_keys(source_head.branch, source_head.branch, source_head.through)
        {
            let old = history.get(&base, key);
            let fork = history.get(&source, key);
            if fork.same_content(&old) {
                continue;
            }
            let entry = Entry {
                key: key.to_vec(),
                base: old,
                source: fork,
                target: history.get(&target, key),
            };
            bytes += entry.value_bytes();
            if entries.len() == MAX_PLAN_KEYS || bytes > PLAN_BYTES {
                return Err(Error::limit(
                    "merge preview exceeds the durable plan budget",
                ));
            }
            entries.push(entry);
        }
        Ok(Self {
            source,
            target,
            base,
            policy,
            entries,
        })
    }

    pub fn source_id(&self) -> BranchId {
        self.source.head().branch
    }

    pub fn target_id(&self) -> BranchId {
        self.target.head().branch
    }

    pub fn conflicts(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.disposition() == Disposition::Conflict)
            .count()
    }

    pub fn applies(&self, entry: &Entry) -> bool {
        match entry.disposition() {
            Disposition::Apply => true,
            Disposition::Conflict => self.policy == Policy::Source,
            Disposition::Equivalent => false,
        }
    }

    pub fn changes(&self) -> Vec<Change> {
        self.entries
            .iter()
            .filter(|entry| self.applies(entry))
            .filter_map(|entry| entry.source.as_change(&entry.key))
            .collect()
    }

    /// Content that returning each published key to its pre-merge state requires.
    ///
    /// Only keys the merge actually wrote appear. A key the merge introduced
    /// returns as a tombstone, since a version store cannot drop an appended row.
    pub fn revert_changes(&self) -> Vec<Change> {
        self.entries
            .iter()
            .filter(|entry| self.applies(entry))
            .map(|entry| match &entry.target {
                Cell::Value { bytes, .. } => Change::put(entry.key.as_slice(), bytes.as_slice()),
                Cell::Deleted { .. } | Cell::Missing => Change::delete(entry.key.as_slice()),
            })
            .collect()
    }

    pub fn encode(&self, encoder: &mut Encoder) -> Result<()> {
        self.source.encode(encoder)?;
        self.target.encode(encoder)?;
        self.base.encode(encoder)?;
        encoder.u8(self.policy.tag());
        encoder.count(self.entries.len())?;
        for entry in &self.entries {
            entry.encode(encoder)?;
        }
        Ok(())
    }

    pub fn decode(decoder: &mut Decoder<'_>) -> Result<Self> {
        let source = View::decode(decoder)?;
        let target = View::decode(decoder)?;
        let base = View::decode(decoder)?;
        let policy = Policy::decode(decoder)?;
        let count = decoder.count(MAX_PLAN_KEYS)?;
        let mut entries: Vec<Entry> = Vec::with_capacity(count);
        let mut bytes = 0;
        for _ in 0..count {
            let entry = Entry::decode(decoder)?;
            if entries.last().is_some_and(|prior| prior.key >= entry.key) {
                return Err(Error::corrupt("merge preview is not strictly sorted"));
            }
            bytes += entry.value_bytes();
            if bytes > PLAN_BYTES {
                return Err(Error::corrupt("merge preview exceeds its byte budget"));
            }
            entries.push(entry);
        }
        let plan = Self {
            source,
            target,
            base,
            policy,
            entries,
        };
        plan.validate()?;
        Ok(plan)
    }

    pub fn validate(&self) -> Result<()> {
        if self.source.base().as_ref() != Some(&self.base)
            || self.base.head().branch != self.target_id()
            || self.base.head().through > self.target.head().through
        {
            return Err(Error::corrupt(
                "plan views do not describe a direct-parent merge",
            ));
        }
        for entry in &self.entries {
            if entry.source.same_content(&entry.base) {
                return Err(Error::corrupt(
                    "plan contains a source key with unchanged content",
                ));
            }
            let Some(source) = entry.source.stamp() else {
                return Err(Error::corrupt(
                    "plan removed presence without a source tombstone",
                ));
            };
            if source.branch != self.source_id() {
                return Err(Error::corrupt(
                    "plan attributes an edit to an inherited layer",
                ));
            }
            for (view, cell) in [
                (&self.source, &entry.source),
                (&self.target, &entry.target),
                (&self.base, &entry.base),
            ] {
                if let Some(stamp) = cell.stamp() {
                    if !view.layers().iter().any(|layer| {
                        layer.branch == stamp.branch && stamp.revision <= layer.through
                    }) {
                        return Err(Error::corrupt(
                            "cell revision lies outside its captured view",
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}
