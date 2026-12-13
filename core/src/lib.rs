//! Graft runtime core.
//!
//! Graft runs a full Android userland on iOS by rebuilding the Linux ABI on
//! top of Darwin/XNU and executing guest code through a hybrid engine:
//!
//! - **AOT (Ahead-of-Time)**: selected system libraries are translated to
//!   ARM64 machine code at *build time* and linked into the signed `__TEXT`
//!   segment. This needs no JIT entitlement and is the only path on stock iOS.
//! - **JIT (Just-in-Time)**: when the host grants `get-task-allow` (debug
//!   server / StikDebug) or the device is jailbroken, hot guest blocks are
//!   compiled at runtime for extra speed on top of the AOT baseline.
//! - **Interpreter fallback**: anything not covered by AOT/JIT runs in a
//!   threaded-code interpreter, so correctness never depends on codegen.
//!
//! The crate is `no_std`-friendly in spirit (only `alloc`/`std` core types,
//! no platform crates) so it cross-compiles to `aarch64-apple-ios` cleanly.

pub mod abi;
pub mod aot;
pub mod blocks;
pub mod codegen;
pub mod dex;
pub mod elf;
pub mod ffi;
pub mod graphics;
pub mod guest;
pub mod image;
pub mod interp;
pub mod jit;
pub mod kernel;
pub mod link;
pub mod loader;
pub mod lz4;
pub mod mem;
pub mod native;
pub mod native_boot;
pub mod package;
pub mod symbols;
pub mod vfs;
pub mod xmem;

/// Semantic version of the runtime core, surfaced to Swift via FFI.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// How guest code is being executed on this host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionMode {
    /// Build-time translated code only; no runtime codegen (stock iOS).
    AotOnly,
    /// AOT baseline plus runtime compilation of hot blocks (JIT granted).
    AotPlusJit,
    /// Threaded-code interpreter only, used when codegen is unavailable.
    Interpreter,
}

impl ExecutionMode {
    /// Pick the best mode given what the host allows.
    pub fn negotiate(jit_available: bool, aot_units: usize) -> Self {
        if aot_units == 0 {
            return ExecutionMode::Interpreter;
        }
        if jit_available {
            ExecutionMode::AotPlusJit
        } else {
            ExecutionMode::AotOnly
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ExecutionMode::AotOnly => "AOT",
            ExecutionMode::AotPlusJit => "AOT+JIT",
            ExecutionMode::Interpreter => "interpreter",
        }
    }
}
