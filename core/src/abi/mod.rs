//! Linux ABI reconstruction subsystems (Binder, properties, futex).
//!
//! These are the glue that twoyi implements in its closed-source `neo`
//! runtime. Graft reimplements them openly, starting with the data structures
//! and dispatch surfaces; the concrete syscall bodies grow in later rounds.

pub mod binder;
pub mod futex;
pub mod parcel;
pub mod stubs;
pub mod syscalls;

pub use crate::guest::PropertyArea;
