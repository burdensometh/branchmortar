use crate::disk::{label, Decoder, Encoder, Error, Result};
use crate::graph::{BranchId, Revision, View};
use crate::import::ImportKey;
use crate::merge::{Plan, MAX_PLAN_KEYS};
use crate::tables::{check_batch, Change, MAX_BATCH};

#[derive(Debug)]
pub enum Event {
    Write {
        branch: BranchId,
        changes: Vec<Change>,
    },
    Seal {
        branch: BranchId,
        name: String,
    },
    Fork {
        name: String,
        snapshot: String,
    },
    Freeze {
        branch: BranchId,
    },
    DropSnapshot {
        name: String,
    },
    DropBranch {
        branch: BranchId,
    },
    Prepare {
        request: String,
        plan: Plan,
    },
    Publish {
        request: String,
        branch: BranchId,
        changes: Vec<Change>,
    },
    Abort {
        request: String,
    },
    ImportOpen {
        key: ImportKey,
        name: String,
        source_name: String,
        source_view: View,
        rows: u64,
        deleted: u64,
        payload: u64,
        digest: u32,
        source_branch: BranchId,
        source_through: Revision,
    },
    ImportLayer {
        batch: Revision,
        source_branch: BranchId,
        source_through: Revision,
    },
    ImportRow {
        batch: Revision,
        branch: BranchId,
        source_revision: Revision,
        changes: Vec<Change>,
    },
    ImportSeal {
        batch: Revision,
        view: View,
        /// Root-to-head local layers, each with the highest revision written.
        slots: Vec<(BranchId, Revision)>,
    },
}

impl Event {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Write { .. } => "write",
            Self::Seal { .. } => "seal",
            Self::Fork { .. } => "fork",
            Self::Freeze { .. } => "freeze",
            Self::DropSnapshot { .. } => "drop-snapshot",
            Self::DropBranch { .. } => "drop-branch",
            Self::Prepare { .. } => "prepare",
            Self::Publish { .. } => "publish",
            Self::Abort { .. } => "abort",
            Self::ImportOpen { .. } => "import-open",
            Self::ImportLayer { .. } => "import-layer",
            Self::ImportRow { .. } => "import-row",
            Self::ImportSeal { .. } => "import-seal",
        }
    }

    pub fn encode(&self, encoder: &mut Encoder) -> Result<()> {
        match self {
            Self::Write { branch, changes } => {
                encoder.u8(1);
                encoder.u64(*branch);
                encode_changes(encoder, changes)?;
            }
            Self::Seal { branch, name } => {
                encoder.u8(2);
                encoder.u64(*branch);
                encoder.string(name)?;
            }
            Self::Fork { name, snapshot } => {
                encoder.u8(3);
                encoder.string(name)?;
                encoder.string(snapshot)?;
            }
            Self::Freeze { branch } => {
                encoder.u8(4);
                encoder.u64(*branch);
            }
            Self::DropSnapshot { name } => {
                encoder.u8(5);
                encoder.string(name)?;
            }
            Self::DropBranch { branch } => {
                encoder.u8(6);
                encoder.u64(*branch);
            }
            Self::Prepare { request, plan } => {
                encoder.u8(7);
                encoder.string(request)?;
                plan.encode(encoder)?;
            }
            Self::Publish {
                request,
                branch,
                changes,
            } => {
                encoder.u8(8);
                encoder.string(request)?;
                encoder.u64(*branch);
                encode_changes(encoder, changes)?;
            }
            Self::Abort { request } => {
                encoder.u8(9);
                encoder.string(request)?;
            }
            Self::ImportOpen {
                key,
                name,
                source_name,
                source_view,
                rows,
                deleted,
                payload,
                digest,
                source_branch,
                source_through,
            } => {
                encoder.u8(10);
                key.encode(encoder)?;
                encoder.string(name)?;
                encoder.string(source_name)?;
                source_view.encode(encoder)?;
                encoder.u64(*rows);
                encoder.u64(*deleted);
                encoder.u64(*payload);
                encoder.u32(*digest);
                encoder.u64(*source_branch);
                encoder.u64(*source_through);
            }
            Self::ImportLayer {
                batch,
                source_branch,
                source_through,
            } => {
                encoder.u8(11);
                encoder.u64(*batch);
                encoder.u64(*source_branch);
                encoder.u64(*source_through);
            }
            Self::ImportRow {
                batch,
                branch,
                source_revision,
                changes,
            } => {
                encoder.u8(12);
                encoder.u64(*batch);
                encoder.u64(*branch);
                encoder.u64(*source_revision);
                encode_changes(encoder, changes)?;
            }
            Self::ImportSeal {
                batch,
                view,
                slots,
            } => {
                encoder.u8(13);
                encoder.u64(*batch);
                view.encode(encoder)?;
                encoder.count(slots.len())?;
                for (branch, revision) in slots {
                    encoder.u64(*branch);
                    encoder.u64(*revision);
                }
            }
        }
        Ok(())
    }

    pub fn decode(decoder: &mut Decoder<'_>) -> Result<Self> {
        match decoder.u8()? {
            1 => Ok(Self::Write {
                branch: decoder.u64()?,
                changes: decode_changes(decoder, MAX_BATCH, false)?,
            }),
            2 => Ok(Self::Seal {
                branch: decoder.u64()?,
                name: decode_label(decoder)?,
            }),
            3 => Ok(Self::Fork {
                name: decode_label(decoder)?,
                snapshot: decode_label(decoder)?,
            }),
            4 => Ok(Self::Freeze {
                branch: decoder.u64()?,
            }),
            5 => Ok(Self::DropSnapshot {
                name: decode_label(decoder)?,
            }),
            6 => Ok(Self::DropBranch {
                branch: decoder.u64()?,
            }),
            7 => Ok(Self::Prepare {
                request: decode_label(decoder)?,
                plan: Plan::decode(decoder)?,
            }),
            8 => Ok(Self::Publish {
                request: decode_label(decoder)?,
                branch: decoder.u64()?,
                changes: decode_changes(decoder, MAX_PLAN_KEYS, true)?,
            }),
            9 => Ok(Self::Abort {
                request: decode_label(decoder)?,
            }),
            10 => Ok(Self::ImportOpen {
                key: ImportKey::decode(decoder)?,
                name: decode_label(decoder)?,
                source_name: decode_label(decoder)?,
                source_view: View::decode(decoder)?,
                rows: decoder.u64()?,
                deleted: decoder.u64()?,
                payload: decoder.u64()?,
                digest: decoder.u32()?,
                source_branch: decoder.u64()?,
                source_through: decoder.u64()?,
            }),
            11 => Ok(Self::ImportLayer {
                batch: decoder.u64()?,
                source_branch: decoder.u64()?,
                source_through: decoder.u64()?,
            }),
            12 => Ok(Self::ImportRow {
                batch: decoder.u64()?,
                branch: decoder.u64()?,
                source_revision: decoder.u64()?,
                changes: decode_changes(decoder, MAX_BATCH, false)?,
            }),
            13 => {
                let batch = decoder.u64()?;
                let view = View::decode(decoder)?;
                let count = decoder.count(crate::graph::MAX_DEPTH)?;
                let mut slots = Vec::with_capacity(count);
                for _ in 0..count {
                    slots.push((decoder.u64()?, decoder.u64()?));
                }
                Ok(Self::ImportSeal {
                    batch,
                    view,
                    slots,
                })
            }
            tag => Err(Error::corrupt(format!("unknown WAL event type {tag}"))),
        }
    }
}

fn decode_label(decoder: &mut Decoder<'_>) -> Result<String> {
    let value = decoder.string(64)?;
    label(&value).map_err(|err| Error::corrupt(err.to_string()))?;
    Ok(value)
}

fn encode_changes(encoder: &mut Encoder, changes: &[Change]) -> Result<()> {
    encoder.count(changes.len())?;
    for change in changes {
        change.encode(encoder)?;
    }
    Ok(())
}

fn decode_changes(
    decoder: &mut Decoder<'_>,
    bound: usize,
    allow_empty: bool,
) -> Result<Vec<Change>> {
    let count = decoder.count(bound)?;
    let mut changes = Vec::with_capacity(count);
    for _ in 0..count {
        changes.push(Change::decode(decoder)?);
    }
    if !allow_empty || !changes.is_empty() {
        check_batch(&changes, bound).map_err(|err| Error::corrupt(err.to_string()))?;
    }
    Ok(changes)
}
