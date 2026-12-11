mod plans;
mod preview;

pub use plans::{Book, Decision, MergeCursor, PlanRecord, Receipt, Status};
pub use preview::{
    Disposition, Entry, Plan, PlanKind, Policy, PrepareMode, MAX_PLAN_KEYS,
};

/// Vocabulary alias for the persisted per-pair merge checkpoint.
pub type MergeProgress = MergeCursor;
