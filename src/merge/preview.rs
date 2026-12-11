use crate::disk::{label, Decoder, Encoder, Error, Result};
use crate::graph::{BranchId, Revision, View};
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

/// Which baseline a prepared merge compares against.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PlanKind {
    /// The first merge for a source/target pair: the captured direct-parent
    /// fork base is the three-way baseline.
    #[default]
    Full,
    /// A later installment: only source revisions after the last successful
    /// merge are compared, anchored at the source view that merge delivered.
    Incremental,
}

impl PlanKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Incremental => "incremental",
        }
    }

    fn tag(self) -> u8 {
        match self {
            Self::Full => 0,
            Self::Incremental => 1,
        }
    }

    fn decode(decoder: &mut Decoder<'_>) -> Result<Self> {
        match decoder.u8()? {
            0 => Ok(Self::Full),
            1 => Ok(Self::Incremental),
            tag => Err(Error::corrupt(format!("unknown merge plan kind {tag}"))),
        }
    }
}

/// Operator choice for how `Database::prepare` picks its baseline.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PrepareMode {
    /// Use the persisted last-successful cursor when one exists, otherwise the
    /// direct-parent fork base.
    #[default]
    Auto,
    /// Always compare against the original fork base.
    Full,
    /// Always compute an incremental installment from the last successful merge.
    Incremental,
}

impl PrepareMode {
    pub fn parse(name: &str) -> Result<Self> {
        match name {
            "auto" => Ok(Self::Auto),
            "full" => Ok(Self::Full),
            "incremental" | "batch" => Ok(Self::Incremental),
            _ => Err(Error::invalid(
                "prepare mode must be auto, full or incremental",
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Full => "full",
            Self::Incremental => "incremental",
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
    /// The three-way baseline view carried by every [`Entry::base`] cell.
    ///
    /// For a [`PlanKind::Full`] plan this is the captured direct-parent fork
    /// base. For an [`PlanKind::Incremental`] plan it is the target view as it
    /// stood immediately after the last successful merge (its publish horizon),
    /// so `Entry::disposition` classifies exactly the edits made on each side
    /// *between* the two successful merges.
    pub base: View,
    pub policy: Policy,
    pub kind: PlanKind,
    /// Request ID of the last successful merge anchoring an incremental plan.
    pub since: Option<String>,
    /// Incremental only: the source view captured by the origin successful
    /// plan. Its head horizon is the delta floor and its cells are the source
    /// states already delivered at the previous installment.
    pub source_anchor: Option<View>,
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
        let delta_floor = source.head().branch;
        Self::collect_full(history, source, target, base, delta_floor, policy)
    }

    /// Build the next installment for a source/target pair.
    ///
    /// `source_anchor` is the source view captured by the last successful
    /// merge; only source key versions written strictly after its head
    /// horizon are candidates, and source rewrites to the same content are
    /// skipped. `target_base` is the target view immediately after that merge
    /// completed; each entry's baseline cell is read from it, which makes the
    /// disposition a precise windowed three-way decision.
    pub fn prepare_incremental(
        history: &History,
        source: View,
        target: View,
        source_anchor: View,
        target_base: View,
        since: String,
        policy: Policy,
    ) -> Result<Self> {
        if source_anchor.head().branch != source.head().branch {
            return Err(Error::corrupt(
                "incremental source anchor belongs to a different source branch",
            ));
        }
        if source_anchor.head().through > source.head().through {
            return Err(Error::corrupt(
                "incremental source anchor outruns the captured source head",
            ));
        }
        if target_base.head().branch != target.head().branch {
            return Err(Error::corrupt(
                "incremental target base belongs to a different target branch",
            ));
        }
        if target_base.head().through > target.head().through {
            return Err(Error::corrupt(
                "incremental target base outruns the captured target head",
            ));
        }
        let anchor_through = source_anchor.head().through;
        let source_head = source.head();
        let mut entries = Vec::new();
        let mut bytes = 0;
        for key in
            history.modified_keys(source_head.branch, anchor_through, source_head.through)
        {
            let source_old = history.get(&source_anchor, key);
            let fork = history.get(&source, key);
            // No effective source content change in this window: the key was
            // already processed by an earlier successful merge.
            if fork.same_content(&source_old) {
                continue;
            }
            let entry = Entry {
                key: key.to_vec(),
                base: history.get(&target_base, key),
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
            base: target_base,
            policy,
            kind: PlanKind::Incremental,
            since: Some(since),
            source_anchor: Some(source_anchor),
            entries,
        })
    }

    fn collect_full(
        history: &History,
        source: View,
        target: View,
        base: View,
        delta_after: Revision,
        policy: Policy,
    ) -> Result<Self> {
        let source_head = source.head();
        let mut entries = Vec::new();
        let mut bytes = 0;
        for key in
            history.modified_keys(source_head.branch, delta_after, source_head.through)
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
            kind: PlanKind::Full,
            since: None,
            source_anchor: None,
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

    pub fn changes(&self) -> Vec<Change> {
        self.entries
            .iter()
            .filter(|entry| {
                let disposition = entry.disposition();
                disposition == Disposition::Apply
                    || (disposition == Disposition::Conflict && self.policy == Policy::Source)
            })
            .filter_map(|entry| entry.source.as_change(&entry.key))
            .collect()
    }

    pub fn encode(&self, encoder: &mut Encoder) -> Result<()> {
        self.source.encode(encoder)?;
        self.target.encode(encoder)?;
        self.base.encode(encoder)?;
        encoder.u8(self.policy.tag());
        encoder.u8(self.kind.tag());
        match &self.since {
            None => encoder.u8(0),
            Some(request) => {
                encoder.u8(1);
                encoder.string(request)?;
            }
        }
        match &self.source_anchor {
            None => encoder.u8(0),
            Some(view) => {
                encoder.u8(1);
                view.encode(encoder)?;
            }
        }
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
        let kind = PlanKind::decode(decoder)?;
        let since = match decoder.u8()? {
            0 => None,
            1 => {
                let request = decoder.string(64)?;
                label(&request).map_err(|err| Error::corrupt(err.to_string()))?;
                Some(request)
            }
            tag => return Err(Error::corrupt(format!("unknown plan origin tag {tag}"))),
        };
        let source_anchor = match decoder.u8()? {
            0 => None,
            1 => Some(View::decode(decoder)?),
            tag => return Err(Error::corrupt(format!("unknown source-anchor tag {tag}"))),
        };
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
            kind,
            since,
            source_anchor,
            entries,
        };
        plan.validate()?;
        Ok(plan)
    }

    pub fn validate(&self) -> Result<()> {
        let parent = self
            .source
            .base()
            .ok_or_else(|| Error::corrupt("source branch has no parent view"))?;
        if parent.head().branch != self.target_id()
            || parent.head().through > self.target.head().through
        {
            return Err(Error::corrupt(
                "plan views do not describe a direct-parent merge",
            ));
        }
        match self.kind {
            PlanKind::Full => {
                if self.source.base().as_ref() != Some(&self.base)
                    || self.base.head().branch != self.target_id()
                    || self.base.head().through > self.target.head().through
                {
                    return Err(Error::corrupt(
                        "full plan base is not the source fork parent",
                    ));
                }
                if self.since.is_some() || self.source_anchor.is_some() {
                    return Err(Error::corrupt(
                        "full plan must not carry an incremental anchor",
                    ));
                }
            }
            PlanKind::Incremental => {
                let anchor = self.source_anchor.as_ref().ok_or_else(|| {
                    Error::corrupt("incremental plan lacks its source anchor")
                })?;
                if anchor.head().branch != self.source_id()
                    || anchor.head().through > self.source.head().through
                    || self.source.layers().len() != anchor.layers().len()
                    || self.source.layers()[1..] != anchor.layers()[1..]
                {
                    return Err(Error::corrupt(
                        "incremental source anchor does not share the source frontier",
                    ));
                }
                if self.base.head().branch != self.target_id()
                    || self.base.head().through > self.target.head().through
                    || self.target.layers().len() != self.base.layers().len()
                    || self.target.layers()[1..] != self.base.layers()[1..]
                {
                    return Err(Error::corrupt(
                        "incremental target base does not share the target frontier",
                    ));
                }
                let Some(since) = &self.since else {
                    return Err(Error::corrupt(
                        "incremental plan must name its origin request",
                    ));
                };
                label(since).map_err(|err| Error::corrupt(err.to_string()))?;
            }
        }
        for entry in &self.entries {
            // For full plans the collector guarantees the source differs from
            // the fork base. For incremental plans the baseline is the target
            // boundary state, which may converge with the new source value.
            if self.kind == PlanKind::Full && entry.source.same_content(&entry.base) {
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
