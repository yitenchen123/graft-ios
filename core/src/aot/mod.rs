//! Hybrid AOT + JIT execution engine.
//!
//! Mirrors the twoyi `runtime-build.json` strategy: a set of pre-translated
//! units compiled into the signed image at build time, a block interpreter
//! for uncovered code, and optional runtime JIT when the host allows it.
//!
//! ```
//! use graft_core::aot::{Engine, Unit};
//! use graft_core::ExecutionMode;
//!
//! let units = vec![Unit { name: "libc.so".into(), blocks: 128, translated: true }];
//! let mut engine = Engine::new(units);
//! engine.negotiate(false); // stock iPhone: AOT only
//! assert_eq!(engine.mode(), ExecutionMode::AotOnly);
//! assert_eq!(engine.hot_blocks(), 0);
//! ```

use crate::ExecutionMode;

/// A build-time translated unit (one guest library or boot-image slice).
#[derive(Debug, Clone)]
pub struct Unit {
    pub name: String,
    /// How many basic blocks this unit contains.
    pub blocks: usize,
    /// Whether build-time translation succeeded.
    pub translated: bool,
}

/// A runtime-compiled hot block (only exists in JIT mode).
#[derive(Debug, Clone, Copy)]
pub struct HotBlock {
    pub guest_pc: u64,
    pub host_addr: u64,
    pub executions: u64,
}

/// The guest code execution engine.
#[derive(Debug)]
pub struct Engine {
    units: Vec<Unit>,
    mode: ExecutionMode,
    hot: Vec<HotBlock>,
    /// JIT compilation threshold: after this many executions a block is compiled.
    pub jit_threshold: u64,
}

impl Engine {
    pub fn new(units: Vec<Unit>) -> Self {
        Self { units, mode: ExecutionMode::Interpreter, hot: Vec::new(), jit_threshold: 64 }
    }

    /// Select execution mode from host capabilities.
    pub fn negotiate(&mut self, jit_available: bool) {
        let translated_units = self.units.iter().filter(|u| u.translated).count();
        self.mode = ExecutionMode::negotiate(jit_available, translated_units);
    }

    pub fn mode(&self) -> ExecutionMode {
        self.mode
    }

    /// Total pre-translated basic blocks in the signed image.
    pub fn aot_blocks(&self) -> usize {
        self.units.iter().filter(|u| u.translated).map(|u| u.blocks).sum()
    }

    pub fn hot_blocks(&self) -> usize {
        self.hot.len()
    }

    /// Record an execution of a guest PC; compile it if it crosses the JIT
    /// threshold and JIT is available. Returns the translated host address if
    /// a codegen path exists, otherwise `None` (caller uses the interpreter).
    pub fn observe(&mut self, guest_pc: u64, current_host: u64) -> Option<u64> {
        if self.mode != ExecutionMode::AotPlusJit {
            return None;
        }
        if let Some(h) = self.hot.iter_mut().find(|h| h.guest_pc == guest_pc) {
            h.executions += 1;
            if h.executions == self.jit_threshold {
                return Some(h.host_addr);
            }
            return None;
        }
        self.hot.push(HotBlock {
            guest_pc,
            host_addr: current_host,
            executions: 1,
        });
        None
    }

    /// Dispatch a guest PC to the best available execution path.
    pub fn dispatch(&self, guest_pc: u64) -> Dispatch {
        if let Some(h) = self.hot.iter().find(|h| h.guest_pc == guest_pc) {
            if h.executions >= self.jit_threshold {
                return Dispatch::Jit(h.host_addr);
            }
        }
        match self.mode {
            ExecutionMode::AotPlusJit | ExecutionMode::AotOnly => Dispatch::Aot,
            ExecutionMode::Interpreter => Dispatch::Interpreter,
        }
    }
}

/// Which execution path a guest PC resolves to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dispatch {
    Aot,
    Jit(u64),
    Interpreter,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negotiates_modes() {
        let units = vec![Unit { name: "libc".into(), blocks: 10, translated: true }];
        let mut e = Engine::new(units);
        e.negotiate(false);
        assert_eq!(e.mode(), ExecutionMode::AotOnly);
        e.negotiate(true);
        assert_eq!(e.mode(), ExecutionMode::AotPlusJit);
        assert_eq!(e.aot_blocks(), 10);
    }

    #[test]
    fn jit_heats_up() {
        let units = vec![Unit { name: "libc".into(), blocks: 10, translated: true }];
        let mut e = Engine::new(units);
        e.jit_threshold = 2;
        e.negotiate(true);
        assert_eq!(e.observe(0x1000, 0x9000), None);
        assert_eq!(e.observe(0x1000, 0x9000), Some(0x9000));
        assert_eq!(e.dispatch(0x1000), Dispatch::Jit(0x9000));
    }
}
