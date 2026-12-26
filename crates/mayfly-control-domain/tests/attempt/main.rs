//! The `Attempt` aggregate through its public API: the State × Stimulus matrix and the
//! lifecycle rules of plan §6 that `formal/lifecycle.qnt` states as invariants.

mod failures;
mod giving_up;
mod lifecycle;
mod matrix;
mod not_begun;
mod properties;
mod saga;
mod support;
mod unknown;
