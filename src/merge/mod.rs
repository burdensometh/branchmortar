mod plans;
mod preview;

pub use plans::{Book, Decision, PlanRecord, Receipt, Status};
pub use preview::{Disposition, Entry, Plan, Policy, Verdict, MAX_PLAN_KEYS};

/// Alias for [`Verdict`], using the "resolution" vocabulary.
pub type Resolution = Verdict;
