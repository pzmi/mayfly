//! The launcher contract (ADR 0082 decision 4, ADR 0097) over the real binary, run by its path in a
//! temporary guest tree ([`support::World`]) with a shell script for the runner.

mod install;
mod launch;
mod questions;
mod rules;
mod support;
