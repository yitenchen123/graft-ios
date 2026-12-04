//! C FFI surface consumed by the Swift app.
//!
//! Every function is `unsafe extern "C"` and returns either a primitive or a
//! heap-allocated `*mut c_char` that Swift frees with `graft_string_free`.
//! No Rust types cross the boundary.

use crate::{aot::{Engine, Unit}, blocks::BlockEngine, loader, ExecutionMode, VERSION};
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

/// Execute an ELF with the block interpreter (pure-data, no JIT). Identical
/// contract to `graft_run_elf`, plus `block_stats` optionally receives a
/// JSON-ish packed value: `(hits << 32) | misses` for verifying cache use.
#[no_mangle]
pub unsafe extern "C" fn graft_run_elf_block(
    elf_bytes: *const u8,
    len: usize,
    max_steps: u64,
    exit_code: *mut c_int,
    err_code: *mut c_int,
    block_stats: *mut u64,
) -> *mut c_char {
    let result = (|| -> Result<(crate::interp::Vm, u64), c_int> {
        if elf_bytes.is_null() {
            return Err(-1);
        }
        let bytes = std::slice::from_raw_parts(elf_bytes, len);
        let vm = loader::load(bytes).map_err(|_| -2)?;
        let mut engine = BlockEngine::from_vm(vm);
        let stats = engine.run(max_steps).map_err(|_| -3)?;
        let packed = ((stats.block_hits & 0xffff_ffff) << 32) | (stats.block_misses & 0xffff_ffff);
        Ok((engine.into_vm(), packed))
    })();

    match result {
        Ok((vm, packed)) => {
            if !exit_code.is_null() {
                *exit_code = vm.exited.unwrap_or(0);
            }
            if !err_code.is_null() {
                *err_code = 0;
            }
            if !block_stats.is_null() {
                *block_stats = packed;
            }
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
            if !block_stats.is_null() {
                *block_stats = 0;
            }
            CString::new("").unwrap().into_raw()
        }
    }
}

/// Validate an Android guest EROFS image. `image` points to the whole image
/// (or at least its first 1152 bytes); `len` is the number of readable bytes
/// and `size` is the full file size. Returns 1 if valid, 0 if bad, -1 on null.
#[no_mangle]
pub unsafe extern "C" fn graft_validate_image(image: *const u8, len: usize, size: u64) -> c_int {
    if image.is_null() {
        return -1;
    }
    let bytes = std::slice::from_raw_parts(image, len);
    let start = crate::image::EROFS_SUPER_OFFSET;
    let end = start + crate::image::EROFS_SUPER_SIZE;
    if bytes.len() < end {
        return 0;
    }
    match crate::image::validate(&bytes[start..end], size) {
        Ok(_) => 1,
        Err(_) => 0,
    }
}

/// Capability bits for the negotiated runtime, consumed by the guest boot flow.
/// bit0 = AOT available, bit1 = JIT available, bit2 = interpreter fallback.
#[no_mangle]
pub unsafe extern "C" fn graft_capabilities(handle: EngineHandle) -> c_int {
    use crate::ExecutionMode;
    let engine = handle.as_ref().expect("null engine handle");
    let mut bits = 0;
    if engine.aot_blocks() > 0 {
        bits |= 1; // AOT
    }
    match engine.mode() {
        ExecutionMode::AotPlusJit => bits |= 2, // JIT
        ExecutionMode::Interpreter => bits |= 4, // interpreter fallback
        ExecutionMode::AotOnly => {}
    }
    bits
}

/// Validate an EROFS image file at `path`. Returns 1 valid, 0 invalid, -1
/// unreadable. Caller does not free anything.
#[no_mangle]
pub unsafe extern "C" fn graft_validate_image_file(path: *const c_char) -> c_int {
    use std::ffi::CStr;
    if path.is_null() {
        return -1;
    }
    let Ok(p) = CStr::from_ptr(path).to_str() else { return -1 };
    let Ok(bytes) = std::fs::read(p) else { return -1 };
    let start = crate::image::EROFS_SUPER_OFFSET;
    let end = start + crate::image::EROFS_SUPER_SIZE;
    if bytes.len() < end {
        return 0;
    }
    match crate::image::validate(&bytes[start..end], bytes.len() as u64) {
        Ok(_) => 1,
        Err(_) => 0,
    }
}

/// Probe a guest image and report what the boot path would find in it, as one
/// JSON object the caller frees with `graft_string_free`.
///
/// Reports the superblock facts, the root directory entries, whether
/// `/system/bin/init` and `/system/lib64/libc.so` exist, and the data layout
/// of `init` — a real LineageOS image stores it `COMPRESSED`, which the reader
/// does not decode yet. On failure the object carries `{"error":"..."}`.
#[no_mangle]
pub unsafe extern "C" fn graft_image_probe_file(path: *const c_char) -> *mut c_char {
    use std::ffi::CStr;
    let json = if path.is_null() {
        "{\"error\":\"null path\"}".to_string()
    } else {
        match CStr::from_ptr(path).to_str() {
            Ok(p) => match std::fs::read(p) {
                Ok(bytes) => image_probe_json(&bytes),
                Err(e) => format!("{{\"error\":\"{}\"}}", json_escape(&e.to_string())),
            },
            Err(_) => "{\"error\":\"bad path\"}".to_string(),
        }
    };
    CString::new(json).unwrap_or_else(|_| CString::new("{\"error\":\"encode\"}").unwrap()).into_raw()
}

fn image_probe_json(bytes: &[u8]) -> String {
    use crate::image::{Erofs, ImageError};
    let fs = match Erofs::open(bytes) {
        Ok(fs) => fs,
        Err(ImageError::BadMagic) => return "{\"error\":\"not an EROFS image\"}".to_string(),
        Err(e) => return format!("{{\"error\":\"{}\"}}", json_escape(&format!("{e:?}"))),
    };
    let info = fs.info();
    let names = match fs.list("/") {
        Ok(n) => n,
        Err(e) => return format!("{{\"error\":\"{}\"}}", json_escape(&format!("{e:?}"))),
    };
    let init = fs.lookup("/system/bin/init").ok();
    let libc = fs.lookup("/system/lib64/libc.so").ok();
    let layout = |layout: u16| match layout {
        0 => "flat-plain",
        1 => "compressed",
        2 => "flat-inline",
        4 => "chunk-based",
        _ => "unknown",
    };
    let list = |items: &[String]| {
        let body: Vec<String> = items
            .iter()
            .take(64)
            .map(|s| format!("\"{}\"", json_escape(s)))
            .collect();
        format!("[{}]", body.join(","))
    };
    format!(
        "{{\"block_size\":{},\"inodes\":{},\"root_entries\":{},\"names\":{},\
         \"has_init\":{},\"init_layout\":\"{}\",\"init_size\":{},\
         \"has_libc\":{},\"libc_size\":{},\"libc_layout\":\"{}\"}}",
        info.block_size,
        info.inodes,
        names.len(),
        list(&names),
        init.is_some(),
        init.map(|i| layout(i.datalayout)).unwrap_or("missing"),
        init.map(|i| i.size).unwrap_or(0),
        libc.is_some(),
        libc.map(|i| i.size).unwrap_or(0),
        libc.map(|i| layout(i.datalayout)).unwrap_or("missing"),
    )
}

/// Inspect an APK file and return one JSON object as a C string the caller
/// frees with `graft_string_free`.
///
/// The structural inventory (manifest presence, DEX count, native libraries)
/// always comes from the ZIP central directory, so a real APK whose manifest is
/// DEFLATE-compressed still reports it; `package` / `version_*` / `min_sdk`
/// are filled in only when the manifest body is stored. On failure the object
/// carries `{"error":"..."}`.
#[no_mangle]
pub unsafe extern "C" fn graft_apk_inspect_file(path: *const c_char) -> *mut c_char {
    use std::ffi::CStr;
    let json = if path.is_null() {
        "{\"error\":\"null path\"}".to_string()
    } else {
        match CStr::from_ptr(path).to_str() {
            Ok(p) => match std::fs::read(p) {
                Ok(bytes) => apk_summary_json(&bytes),
                Err(e) => format!("{{\"error\":\"{}\"}}", json_escape(&e.to_string())),
            },
            Err(_) => "{\"error\":\"bad path\"}".to_string(),
        }
    };
    CString::new(json).unwrap_or_else(|_| CString::new("{\"error\":\"encode\"}").unwrap()).into_raw()
}

fn apk_summary_json(bytes: &[u8]) -> String {
    let entries = match crate::package::central_directory(bytes) {
        Ok(e) => e,
        Err(_) => return "{\"error\":\"not a zip archive\"}".to_string(),
    };
    let info = match crate::package::summary(bytes) {
        Ok(i) => i,
        Err(crate::package::ApkError::NoManifest) => {
            return "{\"error\":\"no AndroidManifest.xml\"}".to_string()
        }
        Err(_) => return "{\"error\":\"unreadable archive\"}".to_string(),
    };
    let arm64: Vec<&String> = info
        .native_libs
        .iter()
        .filter(|n| n.starts_with("lib/arm64-v8a/"))
        .collect();
    let list = |items: &[&String]| {
        let body: Vec<String> = items
            .iter()
            .map(|s| format!("\"{}\"", json_escape(s)))
            .collect();
        format!("[{}]", body.join(","))
    };
    format!(
        "{{\"package\":\"{}\",\"version_name\":\"{}\",\"version_code\":{},\"min_sdk\":{},\
         \"has_manifest\":{},\"dex_count\":{},\"entry_count\":{},\"arm64_libs\":{},\"native_libs\":{}}}",
        json_escape(&info.package),
        json_escape(&info.version_name),
        info.version_code,
        info.min_sdk,
        info.has_manifest,
        info.dex_count,
        entries.len(),
        list(&arm64),
        list(&info.native_libs.iter().collect::<Vec<_>>()),
    )
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Real JIT self-check (Henge/Husk style): write `movz w0,#42; ret` into a
/// freshly allocated RX page and actually call it.
///
/// Returns the backend code: 0 = executed natively (self-check ran, `result`
/// receives 42), 1 = no executable-memory path in this build. `result` is set
/// to -1 on a null pointer. A value of 42 proves runtime codegen works.
#[no_mangle]
pub unsafe extern "C" fn graft_jit_selfcheck(result: *mut c_int) -> c_int {
    let (backend, value) = crate::jit::selfcheck();
    if !result.is_null() {
        *result = value.unwrap_or(-1);
    }
    match backend {
        crate::jit::JitBackend::Native => 0,
        crate::jit::JitBackend::Unavailable => 1,
    }
}

/// Analyze native passthrough coverage of the first `max` guest words at the
/// ELF entry point, compiled as if running in a fixed address window. Fills
/// `coverage[0..6]` with `[total, verbatim, relocated, internal_branch,
/// returns, boundary]`. Returns the passthrough ratio * 1000 (0..1000), or -1
/// on bad arguments. This lets the App show a real, measured "how much runs
/// natively" number instead of an assumed one — the metric that distinguishes
/// Graft's AOT/JIT path from an interpreter.
#[no_mangle]
pub unsafe extern "C" fn graft_jit_coverage(
    elf_bytes: *const u8,
    len: usize,
    max: usize,
    coverage: *mut u32,
) -> c_int {
    if elf_bytes.is_null() || coverage.is_null() {
        return -1;
    }
    let bytes = std::slice::from_raw_parts(elf_bytes, len);
    let vm = match loader::load(bytes) {
        Ok(vm) => vm,
        Err(_) => return -1,
    };
    let entry = vm.cpu.pc;
    let mut words = Vec::with_capacity(max.min(4096));
    for i in 0..max.min(4096) {
        let addr = entry.wrapping_add(4 * i as u64);
        match vm.mem.read_u32(addr) {
            Ok(w) => words.push(w),
            Err(_) => break,
        }
    }
    // M2.8: measure the AOT fixed-window reality (guest VA == host VA), where
    // loads/stores and ADR/ADRP are byte-identical and run natively. This is
    // the number that reflects "how fast Android libraries really run"; the
    // conservative Relocated mode remains available via compile_block().
    let block = crate::codegen::compile_block_in(
        &words,
        entry,
        entry,
        max,
        crate::codegen::AddressMode::FixedWindow,
    );
    let mut buf = [0u32; 6];
    if !crate::codegen::coverage_into(&block, &mut buf) {
        return -1;
    }
    std::ptr::copy_nonoverlapping(buf.as_ptr(), coverage, 6);
    (block.coverage.passthrough_ratio() * 1000.0) as c_int
}

/// Human-readable label for a JIT authorization path code. Caller frees via
/// `graft_string_free`. Codes: 0 jailbreak, 1 debugger bless, 2 iOS 27 pairing,
/// 3 unavailable.
#[no_mangle]
pub unsafe extern "C" fn graft_jit_auth_label(code: c_int) -> *mut c_char {
    let auth = crate::jit::JitAuth::from_code(code);
    CString::new(auth.label()).unwrap().into_raw()
}

/// Whether a JIT authorization path grants runtime codegen. 1 yes, 0 no.
#[no_mangle]
pub unsafe extern "C" fn graft_jit_auth_grants(code: c_int) -> c_int {
    if crate::jit::JitAuth::from_code(code).grants_codegen() { 1 } else { 0 }
}

// --- M4 graphics negotiation FFI -------------------------------------------
//
// Stable integer codes so no Rust type crosses the boundary:
//   device class : 0 = Unknown, 1 = Legacy, 2 = Metal4
//   backend      : 0 = MoltenVK, 1 = KosmicKrisp
// Swift mirrors these in `GraphicsResolver` / `VulkanBackend.code`.

use crate::graphics::{self, DeviceGPUClass, VulkanBackend};

fn device_from_code(code: c_int) -> DeviceGPUClass {
    match code {
        2 => DeviceGPUClass::Metal4,
        1 => DeviceGPUClass::Legacy,
        _ => DeviceGPUClass::Unknown,
    }
}

fn device_to_code(d: DeviceGPUClass) -> c_int {
    match d {
        DeviceGPUClass::Metal4 => 2,
        DeviceGPUClass::Legacy => 1,
        DeviceGPUClass::Unknown => 0,
    }
}

fn backend_from_code(code: c_int) -> VulkanBackend {
    if code == 1 { VulkanBackend::KosmicKrisp } else { VulkanBackend::MoltenVK }
}

fn backend_to_code(b: VulkanBackend) -> c_int {
    match b {
        VulkanBackend::KosmicKrisp => 1,
        VulkanBackend::MoltenVK => 0,
    }
}

/// Classify an `hw.machine` model identifier (NUL-terminated C string) into a
/// device GPU class code (0 Unknown / 1 Legacy / 2 Metal4).
#[no_mangle]
pub unsafe extern "C" fn graft_graphics_classify(model: *const c_char) -> c_int {
    if model.is_null() {
        return 0;
    }
    let model_str = match std::ffi::CStr::from_ptr(model).to_str() {
        Ok(s) => s,
        Err(_) => return 0,
    };
    device_to_code(graphics::classify_device(model_str))
}

/// Negotiate a requested backend code against a device class code, returning
/// the effective backend code (0 MoltenVK / 1 KosmicKrisp).
#[no_mangle]
pub extern "C" fn graft_graphics_resolve(requested: c_int, device: c_int) -> c_int {
    backend_to_code(graphics::resolve(
        backend_from_code(requested),
        device_from_code(device),
    ).effective)
}

/// First-run default backend code for a device class code.
#[no_mangle]
pub extern "C" fn graft_graphics_default_backend(device: c_int) -> c_int {
    backend_to_code(graphics::default_backend(device_from_code(device)))
}

/// Negotiate with the OS major version taken into account. Metal 4 needs both
/// an A14+ GPU and iOS 26+; an A14 device on iOS 16-25 must fall back to
/// MoltenVK. Returns effective backend code (0 MoltenVK / 1 KosmicKrisp).
#[no_mangle]
pub extern "C" fn graft_graphics_resolve_with_os(
    requested: c_int,
    device: c_int,
    ios_major: c_int,
) -> c_int {
    let major = if ios_major < 0 { 0 } else { ios_major as u32 };
    backend_to_code(graphics::resolve_with_os(
        backend_from_code(requested),
        device_from_code(device),
        major,
    ).effective)
}

/// Whether Metal 4 (and hence KosmicKrisp) is available for this device/OS.
/// 1 yes, 0 no.
#[no_mangle]
pub extern "C" fn graft_graphics_metal4_available(device: c_int, ios_major: c_int) -> c_int {
    let major = if ios_major < 0 { 0 } else { ios_major as u32 };
    if graphics::metal4_available(device_from_code(device), major) { 1 } else { 0 }
}

/// First-run default backend with OS version considered.
#[no_mangle]
pub extern "C" fn graft_graphics_default_backend_with_os(device: c_int, ios_major: c_int) -> c_int {
    let major = if ios_major < 0 { 0 } else { ios_major as u32 };
    backend_to_code(graphics::default_backend_with_os(device_from_code(device), major))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CStr;

    #[test]
    fn graphics_ffi_is_moltenvk_only() {
        // codes: device 2 = Metal4, 1 = Legacy; backend 0 = MoltenVK, 1 = KosmicKrisp
        // Metal 4 capability is still reported factually...
        assert_eq!(graft_graphics_metal4_available(2, 26), 1);
        assert_eq!(graft_graphics_metal4_available(2, 25), 0);
        assert_eq!(graft_graphics_metal4_available(1, 26), 0); // A11 never
        // ...but the effective driver is ALWAYS MoltenVK (0) on every device/OS.
        for dev in [0, 1, 2] {
            for req in [0, 1] {
                assert_eq!(graft_graphics_resolve_with_os(req, dev, 16), 0);
                assert_eq!(graft_graphics_resolve_with_os(req, dev, 26), 0);
            }
            assert_eq!(graft_graphics_default_backend_with_os(dev, 16), 0);
            assert_eq!(graft_graphics_default_backend_with_os(dev, 26), 0);
        }
    }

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

    #[test]
    fn runs_hello_elf_through_block_interpreter() {
        let elf = include_bytes!("../tests/fixtures/hello.elf");
        let mut exit_code: c_int = -99;
        let mut err_code: c_int = -99;
        let mut stats: u64 = 0;
        let out = unsafe {
            graft_run_elf_block(elf.as_ptr(), elf.len(), 100, &mut exit_code, &mut err_code, &mut stats)
        };
        assert_eq!(err_code, 0, "block engine should execute the ELF");
        assert_eq!(exit_code, 0);
        let text = unsafe { CStr::from_ptr(out).to_str().unwrap().to_string() };
        assert_eq!(text, "hello\n");
        let misses = stats & 0xffff_ffff;
        assert!(misses >= 1, "at least one block must be decoded");
        unsafe { graft_string_free(out) };
    }

    #[test]
    fn validates_image_through_ffi() {
        // Whole-image buffer with a real superblock at offset 1024.
        let mut buf = vec![0u8; 1024 + crate::image::EROFS_SUPER_SIZE];
        buf[1024..1028].copy_from_slice(&crate::image::EROFS_MAGIC.to_le_bytes());
        buf[1024 + 12] = 12; // blkszbits -> 4096
        assert_eq!(unsafe { graft_validate_image(buf.as_ptr(), buf.len(), 8 * 1024 * 1024) }, 1);
        let short = [0u8; 4];
        assert_eq!(unsafe { graft_validate_image(short.as_ptr(), 4, 8 * 1024 * 1024) }, 0);
    }

    #[test]
    fn probes_a_real_image_through_ffi() {
        let take = |p: *mut c_char| {
            let s = unsafe { CStr::from_ptr(p).to_str().unwrap().to_string() };
            unsafe { graft_string_free(p) };
            s
        };
        let c = std::ffi::CString::new("tests/fixtures/system-test.erofs").unwrap();
        let json = take(unsafe { graft_image_probe_file(c.as_ptr()) });
        assert!(json.contains("\"root_entries\""), "got {json}");
        assert!(json.contains("\"block_size\":4096"), "got {json}");
        assert!(!json.contains("\"error\""), "got {json}");

        let missing = std::ffi::CString::new("tests/fixtures/not-here.erofs").unwrap();
        assert!(take(unsafe { graft_image_probe_file(missing.as_ptr()) }).contains("error"));
    }

    #[test]
    fn jit_selfcheck_through_ffi() {
        let mut result: c_int = -99;
        let backend = unsafe { graft_jit_selfcheck(&mut result) };
        assert!(backend == 0 || backend == 1);
        if backend == 0 {
            assert_eq!(result, 42, "native self-check must return 42");
        } else {
            assert_eq!(result, -1);
        }
    }

    #[test]
    fn jit_coverage_through_ffi() {
        let elf = include_bytes!("../tests/fixtures/hello.elf");
        let mut cov = [0u32; 6];
        let ratio = unsafe { graft_jit_coverage(elf.as_ptr(), elf.len(), 32, cov.as_mut_ptr()) };
        assert!((0..=1000).contains(&ratio), "ratio per mille must be in 0..1000");
        assert!(cov[0] > 0, "must have inspected at least one guest word");
        assert_eq!(cov[0], cov[1] + cov[2] + cov[3] + cov[4] + cov[5]);
        // Null pointer is rejected.
        assert_eq!(unsafe { graft_jit_coverage(elf.as_ptr(), elf.len(), 32, std::ptr::null_mut()) }, -1);
    }

    #[test]
    fn jit_auth_labels_through_ffi() {
        for code in 0..=3 {
            let p = unsafe { graft_jit_auth_label(code) };
            assert!(!p.is_null());
            let s = unsafe { CStr::from_ptr(p).to_str().unwrap().to_string() };
            assert!(!s.is_empty());
            unsafe { graft_string_free(p) };
        }
        assert_eq!(unsafe { graft_jit_auth_grants(0) }, 1); // jailbreak
        assert_eq!(unsafe { graft_jit_auth_grants(2) }, 1); // iOS 27 pairing
        assert_eq!(unsafe { graft_jit_auth_grants(3) }, 0); // unavailable
    }

    #[test]
    fn reports_capabilities() {
        let handle = graft_engine_new(2, 1); // AOT + JIT
        assert_eq!(unsafe { graft_capabilities(handle) }, 0b011);
        unsafe { graft_engine_free(handle) };
        let handle = graft_engine_new(0, 0); // interpreter fallback
        assert_eq!(unsafe { graft_capabilities(handle) }, 0b100);
        unsafe { graft_engine_free(handle) };
    }

    #[test]
    fn graphics_ffi_negotiates_backends() {
        // Device classification through the C boundary.
        let iphone_x = std::ffi::CString::new("iPhone10,3").unwrap();
        let iphone17 = std::ffi::CString::new("iPhone18,1").unwrap();
        assert_eq!(unsafe { graft_graphics_classify(iphone_x.as_ptr()) }, 1); // Legacy
        assert_eq!(unsafe { graft_graphics_classify(iphone17.as_ptr()) }, 2); // Metal4

        // MoltenVK-only: effective driver is always MoltenVK (0), both devices.
        assert_eq!(graft_graphics_resolve(1, 1), 0); // requested KosmicKrisp -> normalised
        assert_eq!(graft_graphics_resolve(1, 2), 0); // even on Metal4 -> MoltenVK
        assert_eq!(graft_graphics_resolve(0, 2), 0);
        // Defaults.
        assert_eq!(graft_graphics_default_backend(1), 0);
        assert_eq!(graft_graphics_default_backend(2), 0);
    }

    #[test]
    fn apk_inspect_reports_failures_as_json() {
        let take = |p: *mut c_char| {
            let s = unsafe { CStr::from_ptr(p).to_str().unwrap().to_string() };
            unsafe { graft_string_free(p) };
            s
        };
        assert!(take(unsafe { graft_apk_inspect_file(std::ptr::null()) }).contains("error"));

        let path = std::env::temp_dir().join("graft-not-an-apk.bin");
        std::fs::write(&path, b"definitely not a zip archive").unwrap();
        let c = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        let json = take(unsafe { graft_apk_inspect_file(c.as_ptr()) });
        assert!(json.contains("not a zip archive"), "got {json}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn json_escape_keeps_the_payload_valid() {
        assert_eq!(json_escape("a\"b\\c\nd"), "a\\\"b\\\\c\\nd");
        assert_eq!(json_escape("tab\there"), "tab\\there");
    }
}
