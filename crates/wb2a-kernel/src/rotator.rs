//! Multi-account rotation, per-(uid, model) monotonic cooldowns,
//! 11140 realm-bucketed restriction hold state machine, half-open probing,
//! and request-level override headers (`X-WorkBuddy-Account`, `X-WorkBuddy-Strategy`).

mod cooldown;
mod failover;
mod restriction;
mod selector;
#[cfg(test)]
mod tests;

pub use self::cooldown::*;
pub use self::restriction::*;
pub use self::selector::*;
