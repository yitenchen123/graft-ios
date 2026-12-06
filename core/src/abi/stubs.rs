//! Host trampolines for symbols that have no guest implementation.
//!
//! A few imports are diagnostic-only: `backtrace()` is called from error
//! paths to collect a stack trace for a crash log. There is no guest stack
//! unwinder here, so every such symbol resolves to one shared trampoline that
//! returns 0 ("zero frames captured"). This is explicit and auditable — the
//! symbol list is closed, and callers get a benign value instead of a
//! silently-zero GOT slot.
//!
//! Nothing in the normal boot path depends on these; they exist so a fatal
//! path can *report* instead of failing to link.

use crate::interp::InterpError;
use crate::mem::Prot;

/// Guest address of the trampoline page (outside every load base and heap).
pub const STUB_BASE: u64 = 0x0F00_0000;

/// Second entry in the same page: the static TLS descriptor resolver.
///
/// `TLSDESC` relocations point a `{resolver, arg}` pair at this code. The
/// AArch64 TLSDESC calling convention passes the descriptor in x0 and expects
/// the *offset* back in x0 -- bionic's `__tlsdesc_static` returns only the
/// addend, and the caller does `mrs tpidr_el0; add`. Returning a fully formed
/// address here makes the caller add TP twice, which is how `__cxa_throw`
/// ended up dereferencing `TP + TP - 0x1e80`.
///
/// ```text
/// ldr x0, [x0, #8]   ; arg = offset relative to TP (negative for lib TLS)
/// ret
/// ```
pub const TLSDESC_RESOLVER: u64 = STUB_BASE + 0x10;

/// `__loader_shared_globals()`: bionic's linker publishes a zero-initialised
/// struct that libc locks while it fills in its own globals. We do not run
/// ld-android.so, so the trampoline returns a real (writable, zeroed) scratch
/// page instead of NULL — `__libc_init_globals` then locks `+0x488` inside it.
pub const LOADER_GLOBALS_STUB: u64 = STUB_BASE + 0x20;

/// Backing storage for the struct above (32 KiB, outside every load base).
pub const LOADER_GLOBALS: u64 = 0x0F20_0000;

/// Import names served by the zero-returning trampoline.
const STUBBED: [&str; 7] = [
    "backtrace",              // C symbol
    "_Z9backtracePPvi",       // backtrace(void**, int), C++ mangled
    "__gcov_dump",            // gcov coverage hooks: weak, absent in release
    "__gcov_flush",
    "__scudo_default_options", // NULL => allocator default options
    "__android_log_print",    // only if a lib logs unconditionally
    "__android_log_write",
];

/// True when `name` is deliberately stubbed.
///
/// `__loader_*` are the bionic linker's private entry points. In a real
/// Android process `ld-android.so` starts as a table of `brk` traps that the
/// dynamic linker patches at startup; this runtime links images itself, so
/// those traps must never be reached. They resolve to the zero trampoline
/// instead, which makes `dlopen`/`dlsym` report failure rather than crash.
pub fn is_stubbed(name: &str) -> bool {
    STUBBED.contains(&name) || name.starts_with("__loader_")
}

/// Address handed to the linker for a stubbed symbol.
pub fn stub_address(name: &str) -> Option<u64> {
    if name == "__loader_shared_globals" {
        return Some(LOADER_GLOBALS_STUB);
    }
    if is_stubbed(name) {
        Some(STUB_BASE)
    } else {
        None
    }
}

/// Map the trampoline page into `mem`.
///
/// The trampoline is `mov w0, #0; ret`: callers see a zero return and stop
/// unwinding. Mapped RW then sealed RX so guest code can execute it but not
/// rewrite it.
pub fn install(vm: &mut crate::interp::Vm) -> Result<(), InterpError> {
    // mov w0, #0  (0x5280_0000) ; ret (0xD65F_03C0)
    // entry 0: mov w0, #0 ; ret
    let code: [u8; 8] = [0x00, 0x00, 0x80, 0x52, 0xc0, 0x03, 0x5f, 0xd6];
    // entry 1 (offset 0x10): TLSDESC resolver, see TLSDESC_RESOLVER.
    let tlsdesc: [u8; 16] = [
        0x00, 0x04, 0x40, 0xf9, // ldr x0, [x0, #8]
        0xc0, 0x03, 0x5f, 0xd6, // ret
        0x1f, 0x20, 0x03, 0xd5, // nop
        0x1f, 0x20, 0x03, 0xd5, // nop
    ];
    // entry 2 (offset 0x20): `__loader_shared_globals` -> LOADER_GLOBALS.
    let mut loader: [u8; 16] = [
        0x40, 0x00, 0x00, 0x58, // ldr x0, #8
        0xc0, 0x03, 0x5f, 0xd6, // ret
        0, 0, 0, 0, 0, 0, 0, 0, // .quad LOADER_GLOBALS
    ];
    loader[8..16].copy_from_slice(&LOADER_GLOBALS.to_le_bytes());
    let mut page = vec![0u8; 4096];
    page[..code.len()].copy_from_slice(&code);
    page[0x10..0x10 + tlsdesc.len()].copy_from_slice(&tlsdesc);
    page[0x20..0x20 + loader.len()].copy_from_slice(&loader);
    vm.mem.map_with_prot(STUB_BASE, page, Prot::RW)?;
    vm.mem.protect(STUB_BASE, 4096, Prot::RX)?;
    vm.mem.map_zeroed(LOADER_GLOBALS, 0x8000, Prot::RW)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interp::Vm;

    #[test]
    fn stubbed_symbols_are_closed_set() {
        assert!(is_stubbed("backtrace"));
        assert!(is_stubbed("_Z9backtracePPvi"));
        assert!(!is_stubbed("memcpy"));
        assert_eq!(stub_address("backtrace"), Some(STUB_BASE));
        assert_eq!(stub_address("memcpy"), None);
    }

    #[test]
    fn trampoline_returns_zero() {
        let mut vm = Vm::new();
        install(&mut vm).unwrap();
        vm.cpu.pc = STUB_BASE;
        vm.step().unwrap(); // mov w0, #0
        vm.step().unwrap(); // ret
        assert_eq!(vm.cpu.x[0], 0);
        assert_eq!(vm.cpu.pc, 0, "ret to lr=0");
    }
}
