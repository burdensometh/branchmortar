use crate::disk::{label, Decoder, Encoder, Error, Result};
use crate::graph::{BranchId, Revision};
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
    Revert {
        request: String,
        branch: BranchId,
        merge: Revision,
        changes: Vec<Change>,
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
            Self::Revert { .. } => "revert",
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
            Self::Revert {
                request,
                branch,
                merge,
                changes,
            } => {
                encoder.u8(10);
                encoder.string(request)?;
                encoder.u64(*branch);
                encoder.u64(*merge);
                encode_changes(encoder, changes)?;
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
            10 => Ok(Self::Revert {
                request: decode_label(decoder)?,
                branch: decoder.u64()?,
                merge: decoder.u64()?,
                changes: decode_changes(decoder, MAX_PLAN_KEYS, true)?,
            }),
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
