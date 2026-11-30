//! C FFI surface consumed by the Swift app.
//!
//! Every function is `unsafe extern "C"` and returns either a primitive or a
//! heap-allocated `*mut c_char` that Swift frees with `graft_string_free`.
//! No Rust types cross the boundary.

use crate::{aot::{Engine, Unit}, loader, ExecutionMode, VERSION};
use std::ffi::{c_char, c_int, CString};

/// Opaque handle returned to Swift for the engine instance.
pub type EngineHandle = *mut Engine;

/// Version string. Caller frees with `graft_string_free`.
#[no_mangle]
pub extern "C" fn graft_version() -> *mut c_char {
    CString::new(VERSION).unwrap().into_raw()
}

/// Free a string previously returned by this library.
///
/// # Safety
/// `p` must be null or a pointer returned by this library.
#[no_mangle]
pub unsafe extern "C" fn graft_string_free(p: *mut c_char) {
    if !p.is_null() {
        drop(CString::from_raw(p));
    }
}

/// Create an execution engine. `aot_units` = number of pre-translated units,
/// `jit_available` = 1 if the host granted runtime codegen. Returns an opaque
/// handle (never null).
#[no_mangle]
pub extern "C" fn graft_engine_new(aot_units: c_int, jit_available: c_int) -> EngineHandle {
    let names = ["libc.so", "libart.so", "boot-framework.oat", "libGLESv2_angle.so"];
    let units: Vec<Unit> = (0..aot_units.max(0) as usize)
        .map(|i| Unit {
            name: names.get(i).copied().unwrap_or("guest.so").to_string(),
            blocks: 256 * (i + 1),
            translated: true,
        })
        .collect();
    let mut engine = Engine::new(units);
    engine.negotiate(jit_available != 0);
    Box::into_raw(Box::new(engine))
}

/// Negotiate execution mode given JIT availability (0/1).
#[no_mangle]
pub unsafe extern "C" fn graft_engine_negotiate(handle: EngineHandle, jit: c_int) -> c_int {
    let engine = handle.as_mut().expect("null engine handle");
    engine.negotiate(jit != 0);
    match engine.mode() {
        ExecutionMode::AotOnly => 0,
        ExecutionMode::AotPlusJit => 1,
        ExecutionMode::Interpreter => 2,
    }
}

/// Total pre-translated AOT blocks.
#[no_mangle]
pub unsafe extern "C" fn graft_engine_aot_blocks(handle: EngineHandle) -> u64 {
    handle.as_ref().expect("null engine handle").aot_blocks() as u64
}

/// Destroy an engine handle.
#[no_mangle]
pub unsafe extern "C" fn graft_engine_free(handle: EngineHandle) {
    if !handle.is_null() {
        drop(Box::from_raw(handle));
    }
}

/// Return a human-readable label for the negotiated mode; caller frees it.
#[no_mangle]
pub unsafe extern "C" fn graft_engine_mode_label(handle: EngineHandle) -> *mut c_char {
    let label = handle.as_ref().expect("null engine handle").mode().label();
    CString::new(label).unwrap().into_raw()
}

/// Load and execute an AArch64 ELF to completion on the interpreter.
/// Returns the guest's captured stdout as a string that the caller frees with
/// `graft_string_free`. `exit_code` receives the guest exit status (or -1 on
/// error). `err_code` receives 0 on success or a negative code on failure.
///
/// # Safety
/// `elf_bytes` must point to `len` readable bytes; `exit_code`/`err_code` must
/// be valid writable pointers or null.
#[no_mangle]
pub unsafe extern "C" fn graft_run_elf(
    elf_bytes: *const u8,
    len: usize,
    max_steps: u64,
    exit_code: *mut c_int,
    err_code: *mut c_int,
) -> *mut c_char {
    let result = (|| -> Result<crate::interp::Vm, c_int> {
        if elf_bytes.is_null() {
            return Err(-1);
        }
        let bytes = std::slice::from_raw_parts(elf_bytes, len);
        let mut vm = loader::load(bytes).map_err(|_| -2)?;
        vm.run(max_steps).map_err(|_| -3)?;
        Ok(vm)
    })();

    match result {
        Ok(vm) => {
            if !exit_code.is_null() {
                *exit_code = vm.exited.unwrap_or(0);
            }
            if !err_code.is_null() {
                *err_code = 0;
            }
            // Guest output is raw bytes; drop interior NULs so it stays a
            // valid C string for the Swift bridge.
            let mut safe: Vec<u8> = vm.output.clone();
            safe.retain(|&b| b != 0);
            CString::new(safe).unwrap_or_else(|_| CString::new("").unwrap()).into_raw()
        }
        Err(code) => {
            if !exit_code.is_null() {
                *exit_code = -1;
            }
            if !err_code.is_null() {
                *err_code = code;
            }
            CString::new("").unwrap().into_raw()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CStr;

    #[test]
    fn runs_hello_elf_through_ffi() {
        let elf = include_bytes!("../tests/fixtures/hello.elf");
        let mut exit_code: c_int = -99;
        let mut err_code: c_int = -99;
        let out = unsafe {
            graft_run_elf(elf.as_ptr(), elf.len(), 100, &mut exit_code, &mut err_code)
        };
        assert_eq!(err_code, 0);
        assert_eq!(exit_code, 0);
        let text = unsafe { CStr::from_ptr(out).to_str().unwrap().to_string() };
        assert_eq!(text, "hello\n");
        unsafe { graft_string_free(out) };
    }
}
