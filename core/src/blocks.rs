//! Pure-data block interpreter — the no-JIT fast path for uncovered guest code.
//!
//! This mirrors the design shared by Twoyi's `blocks` engine and Andarium's
//! Gadget interpreter: decode guest AArch64 into *basic blocks of pre-decoded
//! instructions*, cache them, and execute whole blocks without touching any
//! executable memory. Everything here is plain data (`Vec<Insn>`), so it is
//! valid under iOS W^X / AMFI and needs no debugger JIT entitlement.
//!
//! Why blocks beat single-stepping: `Vm::step` re-fetches and re-decodes every
//! 4 bytes. A block decode pays that cost once, then reuses the decoded form
//! across every loop iteration. A small L1 cache (Twoyi uses 256 slots per
//! thread) keeps hot loops out of the decoder entirely.
//!
//! ```
//! use graft_core::blocks::BlockEngine;
//! // MOVZ w0,#7; MOVZ w1,#3; ADD w0,w0,w1; MOVZ x8,#93; SVC #0 (exit).
//! let code = [0x528000e0u32, 0x52800061, 0x0b010000, 0xd2800ba8, 0xd4000001];
//! let mut e = BlockEngine::new();
//! let stats = e.run_raw(&code, 0x400000, 100).unwrap();
//! assert!(stats.block_misses >= 1); // decoded once, then executed
//! assert_eq!(e.vm().cpu.x[0], 10);
//! ```

use crate::interp::{decode, Insn, InterpError, Vm};
use crate::mem::{align_up, Prot, GUEST_PAGE};

/// A decoded basic block: a run of non-control-flow instructions ending at a
/// terminator (branch / ret / svc). Pure data, never executable.
#[derive(Debug, Clone)]
pub struct DecodedBlock {
    pub start: u64,
    pub insns: Vec<Insn>,
    /// The guest PC where execution continues if the block falls through.
    pub fallthrough: u64,
    /// True if the block ends in svc (syscall boundary) rather than a branch.
    pub syscall_boundary: bool,
}

/// L1 decoded-block cache. Fixed-slot, FIFO eviction — deterministic and
/// cheap, matching the "bounded cache" discipline of production engines.
#[derive(Debug)]
pub struct BlockCache {
    slots: Vec<Option<DecodedBlock>>,
    /// Next slot to evict (round-robin).
    cursor: usize,
}

impl BlockCache {
    pub fn new(l1_slots: usize) -> Self {
        Self { slots: vec![None; l1_slots.max(1)], cursor: 0 }
    }

    pub fn get(&self, pc: u64) -> Option<&DecodedBlock> {
        self.slots.iter().flatten().find(|b| b.start == pc)
    }

    pub fn insert(&mut self, block: DecodedBlock) {
        self.slots[self.cursor] = Some(block);
        self.cursor = (self.cursor + 1) % self.slots.len();
    }

    pub fn len(&self) -> usize {
        self.slots.iter().filter(|s| s.is_some()).count()
    }

    pub fn clear(&mut self) {
        for s in &mut self.slots {
            *s = None;
        }
        self.cursor = 0;
    }
}

/// Execution counters, useful for verifying the cache actually engages.
#[derive(Debug, Default, Clone, Copy)]
pub struct BlockStats {
    pub blocks_executed: u64,
    pub block_hits: u64,
    pub block_misses: u64,
    pub instructions: u64,
    pub chained: u64,
}

/// A block-granularity executor over a `Vm`. It owns no memory of its own:
/// guest memory/CPU live in the `Vm`, so the same block engine can be pointed
/// at different guest processes.
#[derive(Debug)]
pub struct BlockEngine {
    vm: Vm,
    cache: BlockCache,
    stats: BlockStats,
    max_block: usize,
    /// Mimics Twoyi `block_links`: chain a block directly to its fallthrough
    /// without returning to the dispatch loop when safe.
    chaining: bool,
}

impl Default for BlockEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl BlockEngine {
    pub fn new() -> Self {
        Self {
            vm: Vm::new(),
            cache: BlockCache::new(256), // Twoyi `l1_slots: 256`
            stats: BlockStats::default(),
            max_block: 16, // Twoyi `block_maximum: 16`
            chaining: true,
        }
    }

    /// Wrap an already-loaded `Vm` (e.g. from the ELF loader) so the block
    /// engine executes the same guest state the single-step interpreter would.
    pub fn from_vm(vm: Vm) -> Self {
        Self {
            vm,
            cache: BlockCache::new(256),
            stats: BlockStats::default(),
            max_block: 16,
            chaining: true,
        }
    }

    /// Consume the engine and return the underlying `Vm`.
    pub fn into_vm(self) -> Vm {
        self.vm
    }

    pub fn vm(&self) -> &Vm {
        &self.vm
    }

    pub fn vm_mut(&mut self) -> &mut Vm {
        &mut self.vm
    }

    pub fn stats(&self) -> BlockStats {
        self.stats
    }

    pub fn set_chaining(&mut self, on: bool) {
        self.chaining = on;
    }

    /// Decode a basic block starting at `pc`. Stops at the first control-flow
    /// instruction (branch/ret/svc) or after `max_block` instructions.
    pub fn decode_block(&self, pc: u64) -> Result<DecodedBlock, InterpError> {
        let mut insns = Vec::with_capacity(self.max_block);
        let mut cur = pc;
        let mut syscall_boundary = false;
        for _ in 0..self.max_block {
            let word = self.vm.mem.fetch_u32(cur)?;
            let decoded = decode(word)?;
            let stops = matches!(
                decoded,
                Insn::Svc(_) | Insn::Ret(_) | Insn::Branch { .. }
                    | Insn::BranchCond { .. } | Insn::Cb { .. } | Insn::BranchReg { .. }
            );
            if matches!(decoded, Insn::Svc(_)) {
                syscall_boundary = true;
            }
            insns.push(decoded);
            cur += 4;
            if stops {
                break;
            }
        }
        Ok(DecodedBlock { start: pc, insns, fallthrough: cur, syscall_boundary })
    }

    /// Run guest code loaded at `base` from a raw instruction stream, until
    /// exit or `max_steps`. Convenience entry for tests/fixtures.
    pub fn run_raw(
        &mut self,
        words: &[u32],
        base: u64,
        max_steps: u64,
    ) -> Result<BlockStats, InterpError> {
        let mut bytes = Vec::with_capacity(words.len() * 4);
        for w in words {
            bytes.extend_from_slice(&w.to_le_bytes());
        }
        let code_end = base
            .checked_add(bytes.len() as u64)
            .ok_or(InterpError::Unsupported("raw block overflow"))?;
        let stack_base = align_up(code_end, GUEST_PAGE);
        self.vm.mem.map(base, bytes)?;
        // Give the raw fixture a real RW stack page. Otherwise a block that
        // touches SP fails because the address was never mapped, which is a
        // different bug from the one the test is meant to catch.
        self.vm
            .mem
            .map_zeroed(stack_base, GUEST_PAGE, Prot::RW)?;
        self.vm.cpu.pc = base;
        self.vm.cpu.sp = stack_base + GUEST_PAGE;
        self.run(max_steps)
    }

    /// Main dispatch loop: fetch/decoded-block cache → execute block → repeat.
    pub fn run(&mut self, max_steps: u64) -> Result<BlockStats, InterpError> {
        let mut steps = 0u64;
        while self.vm.exited.is_none() {
            let pc = self.vm.cpu.pc;
            let (block, hit) = match self.cache.get(pc).cloned() {
                Some(b) => (b, true),
                None => {
                    let b = self.decode_block(pc)?;
                    self.cache.insert(b.clone());
                    (b, false)
                }
            };
            if hit {
                self.stats.block_hits += 1;
            } else {
                self.stats.block_misses += 1;
            }
            self.stats.blocks_executed += 1;

            for insn in &block.insns {
                if steps >= max_steps {
                    return Err(InterpError::StepLimit);
                }
                steps += 1;
                self.stats.instructions += 1;
                let at = self.vm.cpu.pc;
                self.vm.exec_one(*insn, at)?;
                if self.vm.exited.is_some() {
                    break;
                }
                // A taken branch/ret moved PC outside this block — stop and
                // re-dispatch from the new PC.
                if self.vm.cpu.pc != at + 4 {
                    break;
                }
            }

            // Block links: if we fell through to the cached next block and
            // chaining is on, count it (the next loop iteration reuses cache).
            if self.chaining && self.vm.exited.is_none() {
                if self.cache.get(self.vm.cpu.pc).is_some() {
                    self.stats.chained += 1;
                }
            }
        }
        Ok(self.stats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_and_runs_a_basic_block() {
        // MOVZ w0,#7 ; MOVZ w1,#3 ; ADD w0,w0,w1 ; MOVZ x8,#93 ; SVC #0
        let code = [0x528000e0u32, 0x52800061, 0x0b010000, 0xd2800ba8, 0xd4000001];
        let mut e = BlockEngine::new();
        let stats = e.run_raw(&code, 0x400000, 100).unwrap();
        assert_eq!(e.vm().cpu.x[0], 10);
        assert_eq!(e.vm().exited, Some(10)); // exit(x0)
        assert!(stats.block_misses >= 1);
        assert!(stats.instructions >= 5);
    }

    #[test]
    fn block_stops_at_syscall_boundary() {
        // MOVZ w0,#1 ; SVC #0 ; RET
        let code = [0x52800020u32, 0xd4000001, 0xd65f03c0];
        let mut e = BlockEngine::new();
        let mut v = Vec::new();
        for w in code { v.extend_from_slice(&w.to_le_bytes()); }
        e.vm_mut().mem.map(0x400000, v).unwrap();
        let block = e.decode_block(0x400000).unwrap();
        assert_eq!(block.insns.len(), 2, "block ends at svc, before ret");
        assert!(block.syscall_boundary);
    }

    #[test]
    fn loops_reuse_cached_blocks() {
        // A hot loop: SUB x0,x0,#1 ; CBNZ x0, -8 ; then exit.
        // 0x400000: SUB  x0, x0, #1   -> 0xd1000400
        // 0x400004: CBNZ x0, 0x400000 -> 0xb5ffffe0 (imm = -2 * 4)
        // 0x400008: MOVZ x8, #93       -> 0xd2800ba8
        // 0x40000c: SVC  #0            -> 0xd4000001
        let code = [0xd1000400u32, 0xb5ffffe0, 0xd2800ba8, 0xd4000001];
        let mut e = BlockEngine::new();
        {
            let vm = e.vm_mut();
            let mut v = Vec::new();
            for w in code { v.extend_from_slice(&w.to_le_bytes()); }
            vm.mem.map(0x400000, v).unwrap();
            vm.cpu.pc = 0x400000;
            vm.cpu.x[0] = 8; // 8 iterations
        }
        let stats = e.run(1000).unwrap();
        assert_eq!(e.vm().cpu.x[0], 0);
        assert_eq!(e.vm().exited, Some(0));
        assert!(stats.block_hits >= 7, "loop body should hit cache repeatedly, got {:?}", stats);
    }

    #[test]
    fn cache_evicts_with_bounded_slots() {
        let mut c = BlockCache::new(2);
        c.insert(DecodedBlock { start: 1, insns: vec![], fallthrough: 0, syscall_boundary: false });
        c.insert(DecodedBlock { start: 2, insns: vec![], fallthrough: 0, syscall_boundary: false });
        c.insert(DecodedBlock { start: 3, insns: vec![], fallthrough: 0, syscall_boundary: false });
        assert_eq!(c.len(), 2, "L1 stays bounded");
        assert!(c.get(3).is_some());
    }
}
