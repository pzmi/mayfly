//! The adapter's processes (plan §8.2, D12): the module the architecture checker lets own
//! children (`SPAWN_MODULES`).
//!
//! - [`runner`]: one bounded `tart` call.
//! - [`blocking`]: file hashing on Tokio's blocking pool.
//! - `gate`: the bounded check of a `TART_HOME` that may hang, a task that outlives its caller.
//! - [`launch`]: starting a VM's shim, the one child the adapter does not wait for.
//! - [`vm_shim`]: the shim itself, the body of `mayfly vm-shim`.

pub mod blocking;
pub(crate) mod gate;
pub mod launch;
pub mod runner;
pub mod vm_shim;
