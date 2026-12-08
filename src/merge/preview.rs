use std::collections::BTreeMap;

use crate::disk::{Decoder, Encoder, Error, Result};
use crate::graph::{BranchId, View};
use crate::tables::{Cell, Change, History, MAX_KEY, MAX_VALUE};

pub const MAX_PLAN_KEYS: usize = 512;
const PLAN_BYTES: usize = 20 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Policy {
    Reject,
    Source,
    Target,
    /// Every conflicting key must receive an explicit per-key verdict
    /// before the plan can be published.
    Review,
}

impl Policy {
    pub fn parse(name: &str) -> Result<Self> {
        match name.to_ascii_lowercase().as_str() {
            "reject" => Ok(Self::Reject),
            "source" => Ok(Self::Source),
            "target" => Ok(Self::Target),
            "review" | "manual" | "adjudicate" | "per-key" | "perkey" | "decide" => {
                Ok(Self::Review)
            }
            _ => Err(Error::invalid(
                "merge policy must be reject, source, target or review",
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reject => "reject",
            Self::Source => "source",
            Self::Target => "target",
            Self::Review => "review",
        }
    }

    fn tag(self) -> u8 {
        match self {
            Self::Reject => 0,
            Self::Source => 1,
            Self::Target => 2,
            Self::Review => 3,
        }
    }

    fn decode(decoder: &mut Decoder<'_>) -> Result<Self> {
        match decoder.u8()? {
            0 => Ok(Self::Reject),
            1 => Ok(Self::Source),
            2 => Ok(Self::Target),
            3 => Ok(Self::Review),
            tag => Err(Error::corrupt(format!("unknown merge policy {tag}"))),
        }
    }
}

/// The reviewer's verdict for one conflicting plan key.
///
/// `Target` keeps the captured mainline cell (the key is left untouched by
/// the publish batch); `Source` adopts the captured branch cell; `Custom`
/// writes an explicit new value (an empty vector is a live empty value).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Verdict {
    Target,
    Source,
    Custom(Vec<u8>),
}

impl Verdict {
    /// Canonical protocol token shown in `PLAN` rows and `DECIDE` replies.
    pub fn choice_str(&self) -> &'static str {
        match self {
            Self::Target => "target",
            Self::Source => "source",
            Self::Custom(_) => "custom",
        }
    }

    /// Validate the payload bounds for a programmatically supplied verdict.
    pub fn check(&self) -> Result<()> {
        if let Self::Custom(bytes) = self {
            if bytes.len() > MAX_VALUE {
                return Err(Error::limit("custom merge value exceeds 16384 bytes"));
            }
        }
        Ok(())
    }

    pub fn encode(&self, encoder: &mut Encoder) -> Result<()> {
        match self {
            Self::Target => encoder.u8(0),
            Self::Source => encoder.u8(1),
            Self::Custom(bytes) => {
                encoder.u8(2);
                encoder.bytes(bytes)?;
            }
        }
        Ok(())
    }

    pub fn decode(decoder: &mut Decoder<'_>) -> Result<Self> {
        match decoder.u8()? {
            0 => Ok(Self::Target),
            1 => Ok(Self::Source),
            2 => Ok(Self::Custom(decoder.bytes(MAX_VALUE)?.to_vec())),
            tag => Err(Error::corrupt(format!("unknown verdict tag {tag}"))),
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

    /// Number of conflict keys that already carry an explicit verdict.
    pub fn decided_conflicts(&self, decisions: &BTreeMap<Vec<u8>, Verdict>) -> usize {
        self.entries
            .iter()
            .filter(|entry| {
                entry.disposition() == Disposition::Conflict
                    && decisions.contains_key(&entry.key)
            })
            .count()
    }

    /// Conflict keys still waiting for a verdict under a gate that requires
    /// explicit adjudication (the `review` and legacy `reject` policies).
    pub fn pending_conflicts<'a>(
        &'a self,
        decisions: &'a BTreeMap<Vec<u8>, Verdict>,
    ) -> Vec<&'a Entry> {
        self.entries
            .iter()
            .filter(|entry| {
                entry.disposition() == Disposition::Conflict
                    && !decisions.contains_key(&entry.key)
                    && matches!(self.policy, Policy::Review | Policy::Reject)
            })
            .collect()
    }

    /// The single write that makes the target branch match the adjudicated
    /// result for one entry. `None` means the target already holds the result
    /// (equivalent keys, target-side verdicts, or the target global policy).
    pub fn resolved_change(
        &self,
        entry: &Entry,
        verdict: Option<&Verdict>,
    ) -> Option<Change> {
        match entry.disposition() {
            Disposition::Equivalent => None,
            Disposition::Apply => entry.source.as_change(&entry.key),
            Disposition::Conflict => match verdict {
                Some(Verdict::Source) => entry.source.as_change(&entry.key),
                Some(Verdict::Target) => None,
                Some(Verdict::Custom(bytes)) => {
                    Some(Change::put(entry.key.clone(), bytes.clone()))
                }
                None => match self.policy {
                    Policy::Source => entry.source.as_change(&entry.key),
                    Policy::Target | Policy::Reject | Policy::Review => None,
                },
            },
        }
    }

    /// All writes the publish batch must carry for the recorded verdicts.
    pub fn publish_changes(
        &self,
        decisions: &BTreeMap<Vec<u8>, Verdict>,
    ) -> Vec<Change> {
        self.entries
            .iter()
            .filter_map(|entry| self.resolved_change(entry, decisions.get(&entry.key)))
            .collect()
    }

    /// Global-policy-only change set, preserved for the legacy flow.
    pub fn changes(&self) -> Vec<Change> {
        self.publish_changes(&BTreeMap::new())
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
