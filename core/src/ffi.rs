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
/// (or at least its first 1036 bytes); `len` is the number of readable bytes
/// and `size` is the full file size. Returns 1 if valid, 0 if bad, -1 on null.
#[no_mangle]
pub unsafe extern "C" fn graft_validate_image(image: *const u8, len: usize, size: u64) -> c_int {
    if image.is_null() {
        return -1;
    }
    let bytes = std::slice::from_raw_parts(image, len);
    let start = crate::image::EROFS_SUPER_OFFSET;
    if bytes.len() < start + 13 {
        return 0;
    }
    match crate::image::validate(&bytes[start..start + 13], size) {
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
    if bytes.len() < start + 13 {
        return 0;
    }
    match crate::image::validate(&bytes[start..start + 13], bytes.len() as u64) {
        Ok(_) => 1,
        Err(_) => 0,
    }
}

// --- Guest image access FFI ------------------------------------------------

/// Escape a Rust string for embedding in a JSON string literal. Control
/// characters (including NUL) become `\uXXXX` so the result is always a valid
/// C string and valid JSON.
pub(crate) fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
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

pub(crate) fn image_error_label(e: &crate::image::ImageError) -> String {
    use crate::image::ImageError as E;
    match e {
        E::TooShort => "镜像太短".into(),
        E::BadMagic => "EROFS 魔数不符".into(),
        E::BadBlockSize => "块大小非法".into(),
        E::TooSmall(n) => format!("镜像太小 ({n} 字节)"),
        E::OutOfBounds(f) => format!("字段越界: {f}"),
        E::BadInode(n) => format!("坏 inode: {n}"),
        E::NotFound => "路径不存在".into(),
        E::NotDirectory => "不是目录".into(),
        E::UnsupportedLayout(l) => format!("不支持的数据布局 {l}（分块）"),
        E::UnsupportedFeature(f) => format!("不支持的压缩特性: {f}"),
        E::Corrupt(f) => format!("压缩元数据损坏: {f}"),
        E::Decompress(f) => format!("解压失败: {f}"),
    }
}

/// Probe an EROFS image file and report its real contents as JSON.
///
/// Returns `*mut c_char` (caller frees with `graft_string_free`). The JSON is
/// `{ok, size, block_size, root_nid, inodes, entries, has_init, init_size,
/// has_hello, hello_size}` or `{ok:false, error}`.
#[no_mangle]
pub unsafe extern "C" fn graft_image_probe_file(path: *const c_char) -> *mut c_char {
    use std::ffi::CStr;
    let report = (|| -> Result<String, String> {
        if path.is_null() {
            return Err("null path".into());
        }
        let p = CStr::from_ptr(path).to_str().map_err(|_| "路径不是 UTF-8".to_string())?;
        let data = std::fs::read(p).map_err(|e| format!("读取镜像失败: {e}"))?;
        let fs = crate::image::Erofs::open(&data).map_err(|e| image_error_label(&e))?;
        let root = fs.inode(fs.root_nid()).map_err(|e| image_error_label(&e))?;
        let entries = fs.read_dir(&root).map_err(|e| image_error_label(&e))?;
        let list = entries
            .iter()
            .map(|e| {
                format!(
                    "{{\"name\":\"{}\",\"nid\":{},\"type\":{}}}",
                    json_escape(&e.name),
                    e.nid,
                    e.file_type
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        let init = fs.lookup("/system/bin/init").ok();
        let hello = fs.lookup("/system/bin/hello").ok();
        Ok(format!(
            "{{\"ok\":true,\"size\":{},\"block_size\":{},\"root_nid\":{},\"inodes\":{},\"entries\":[{}],\"has_init\":{},\"init_size\":{},\"has_hello\":{},\"hello_size\":{}}}",
            data.len(),
            fs.block_size(),
            fs.root_nid(),
            fs.inode_count(),
            list,
            init.is_some(),
            init.map(|i| i.size).unwrap_or(0),
            hello.is_some(),
            hello.map(|i| i.size).unwrap_or(0),
        ))
    })()
    .unwrap_or_else(|e| format!("{{\"ok\":false,\"error\":\"{}\"}}", json_escape(&e)));
    CString::new(report)
        .unwrap_or_else(|_| CString::new("{\"ok\":false}").unwrap())
        .into_raw()
}

/// Guest programs tried in order when booting from an image. A real Android
/// image starts `init`; the bundled minimal image carries `hello` so the
/// extract → load → execute chain is exercised on device today.
const GUEST_PROGRAMS: [&str; 3] = ["/system/bin/init", "/system/bin/hello", "/system/bin/sh"];

/// Boot the guest userland from an EROFS image: read a program out of the
/// image, load it with the ELF loader and execute it on the interpreter.
///
/// Returns a JSON report `{ok, program, entry, steps, exit, output}` (or
/// `{ok:false, program, error}`). `exit_code`/`err_code` receive the guest exit
/// status and a negative error code (`-1` bad arg, `-2` read, `-3` open,
/// `-4` no program, `-5` ELF load, `-6` run). This is the real "image →
/// userland process" step; Android service orchestration (zygote/ART) is a
/// separate layer on top.
#[no_mangle]
pub unsafe extern "C" fn graft_boot_guest(
    image_path: *const c_char,
    max_steps: u64,
    exit_code: *mut c_int,
    err_code: *mut c_int,
) -> *mut c_char {
    use std::ffi::CStr;
    let mut program = String::new();
    let mut entry = 0u64;
    let result = (|| -> Result<(crate::interp::Vm, Vec<String>), (c_int, String)> {
        if image_path.is_null() {
            return Err((-1, "null path".into()));
        }
        let p = CStr::from_ptr(image_path)
            .to_str()
            .map_err(|_| (-1, "路径不是 UTF-8".to_string()))?;
        let data = std::fs::read(p).map_err(|e| (-2, format!("读取镜像失败: {e}")))?;
        let elf = {
            let fs = crate::image::Erofs::open(&data).map_err(|e| (-3, image_error_label(&e)))?;
            let chosen = GUEST_PROGRAMS
                .iter()
                .find(|path| fs.exists(path))
                .ok_or_else(|| (-4, "镜像内未找到 /system/bin/{init,hello,sh}".to_string()))?;
            program = (*chosen).to_string();
            fs.read_path(chosen)
                .map_err(|e| (-4, image_error_label(&e)))?
        };
        // Link the DT_NEEDED graph against libraries read from the same image,
        // so a real dynamically linked Android init is not rejected as
        // "unresolved symbol".
        let mut linked = {
            let fs = crate::image::Erofs::open(&data).map_err(|e| (-3, image_error_label(&e)))?;
            let provider = crate::link::ErofsProvider(&fs);
            crate::link::link(&elf, &provider)
                .map_err(|e| (-5, format!("链接/装载失败: {e:?}")))?
        };
        // Mount the image as the guest root so openat()/stat()/getdents64() see
        // real Android paths instead of a hard-coded fd table.
        linked
            .vm
            .fs
            .mount("/", std::sync::Arc::new(crate::vfs::ErofsSource::from_vec(data)), true);
        linked.vm.exe_path = program.clone();
        entry = linked.vm.cpu.pc;
        linked
            .vm
            .run(max_steps)
            .map_err(|e| (-6, format!("执行失败: {e:?}")))?;
        let libraries = linked.libraries.iter().map(|l| l.soname.clone()).collect();
        Ok((linked.vm, libraries))
    })();

    let json = match result {
        Ok((vm, libraries)) => {
            if !exit_code.is_null() {
                *exit_code = vm.exited.unwrap_or(0);
            }
            if !err_code.is_null() {
                *err_code = 0;
            }
            let mut out = String::from_utf8_lossy(&vm.output).to_string();
            if out.len() > 4096 {
                out.truncate(4096);
            }
            let libs = libraries
                .iter()
                .map(|n| format!("\"{}\"", json_escape(n)))
                .collect::<Vec<_>>()
                .join(",");
            format!(
                "{{\"ok\":true,\"program\":\"{}\",\"entry\":{},\"steps\":{},\"exit\":{},\"libraries\":[{}],\"output\":\"{}\"}}",
                json_escape(&program),
                entry,
                vm.steps,
                vm.exited.unwrap_or(0),
                libs,
                json_escape(&out)
            )
        }
        Err((code, msg)) => {
            if !exit_code.is_null() {
                *exit_code = -1;
            }
            if !err_code.is_null() {
                *err_code = code;
            }
            format!(
                "{{\"ok\":false,\"program\":\"{}\",\"error\":\"{}\"}}",
                json_escape(&program),
                json_escape(&msg)
            )
        }
    };
    CString::new(json)
        .unwrap_or_else(|_| CString::new("{\"ok\":false}").unwrap())
        .into_raw()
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

/// iDroid-style native boot probe: measures the native-execution foundation
/// (runtime codegen + guest `svc` intercepted in userspace) and loads the real
/// image at a rebased slide, patching every exec-segment `svc`. Returns a JSON
/// report `{ok,backend,selfcheck,program,svc_sites,libraries,guest_retval,
/// dispatch_calls,syscall_seen,reason}` — all values measured, never assumed.
#[no_mangle]
pub unsafe extern "C" fn graft_native_boot(image_path: *const c_char) -> *mut c_char {
    use std::ffi::CStr;
    let json = if image_path.is_null() {
        "{\"ok\":false,\"reason\":\"null image path\"}".to_string()
    } else {
        let p = CStr::from_ptr(image_path)
            .to_str()
            .unwrap_or("")
            .to_string();
        crate::native_boot::native_boot_probe(&p).to_json()
    };
    CString::new(json)
        .unwrap_or_else(|_| CString::new("{\"ok\":false}").unwrap())
        .into_raw()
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
        match vm.mem.fetch_u32(addr) {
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

/// Inspect an APK before install. `data`/`len` point to the raw APK bytes.
///
/// Returns a NUL-terminated JSON object with the identity the guest
/// PackageManager would need (package, version, minSdk, DEX count and native
/// libraries), or `{"error":"..."}` on a malformed archive. The caller frees
/// the result with `graft_string_free`. This is the host-side half of M5:
/// Swift calls it when the user picks an APK so the app can show what is about
/// to be installed before the guest ever boots it.
///
/// # Safety
/// `data` must point to at least `len` readable bytes for the duration of
/// the call.
#[no_mangle]
pub unsafe extern "C" fn graft_apk_inspect(data: *const u8, len: c_int) -> *mut c_char {
    let json = if data.is_null() || len <= 0 {
        "{\"error\":\"empty\"}".to_string()
    } else {
        let bytes = std::slice::from_raw_parts(data, len as usize);
        match crate::package::inspect(bytes) {
            Ok(info) => {
                // Hand-roll JSON: package.rs is dependency-free so the whole
                // core cross-compiles to iOS without pulling in serde.
                let esc = |s: &str| {
                    s.replace('\\', "\\\\").replace('"', "\\\"")
                };
                let libs = info
                    .native_libs
                    .iter()
                    .map(|l| format!("\"{}\"", esc(l)))
                    .collect::<Vec<_>>()
                    .join(",");
                format!(
                    "{{\"package\":\"{}\",\"versionName\":\"{}\",\"versionCode\":{},\
                     \"minSdk\":{},\"hasManifest\":{},\"dexCount\":{},\"nativeLibs\":[{}]}}",
                    esc(&info.package),
                    esc(&info.version_name),
                    info.version_code,
                    info.min_sdk,
                    info.has_manifest,
                    info.dex_count,
                    libs
                )
            }
            Err(e) => format!("{{\"error\":\"{:?}\"}}", e),
        }
    };
    CString::new(json).unwrap_or_else(|_| CString::new("{\"error\":\"nul\"}").unwrap()).into_raw()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CStr;

    #[test]
    fn apk_inspect_ffi_reports_malformed_input() {
        // null / empty input is rejected across the C boundary without panic.
        let p = unsafe { graft_apk_inspect(std::ptr::null(), 0) };
        let s = unsafe { CStr::from_ptr(p).to_str().unwrap() }.to_string();
        assert!(s.contains("error"), "got {s}");
        unsafe { graft_string_free(p) };

        // Non-ZIP bytes produce a structured error JSON, not a crash.
        let junk = b"not an apk";
        let p = unsafe { graft_apk_inspect(junk.as_ptr(), junk.len() as c_int) };
        let s = unsafe { CStr::from_ptr(p).to_str().unwrap() }.to_string();
        assert!(s.starts_with("{\"error\":"), "got {s}");
        unsafe { graft_string_free(p) };
    }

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
        // Whole-image buffer with a superblock at offset 1024: real magic plus
        // a valid 4096-byte block-size field.
        let mut buf = vec![0u8; 1024 + 16];
        buf[1024..1028].copy_from_slice(&crate::image::EROFS_MAGIC.to_le_bytes());
        buf[1024 + 12] = 12; // blkszbits
        assert_eq!(unsafe { graft_validate_image(buf.as_ptr(), buf.len(), 8 * 1024 * 1024) }, 1);
        let short = [0u8; 4];
        assert_eq!(unsafe { graft_validate_image(short.as_ptr(), 4, 8 * 1024 * 1024) }, 0);
        // A wrong magic under the real block-size field is rejected.
        buf[1024..1028].copy_from_slice(&0xE05F_2447u32.to_le_bytes());
        assert_eq!(unsafe { graft_validate_image(buf.as_ptr(), buf.len(), 8 * 1024 * 1024) }, 0);
    }

    #[test]
    fn probes_and_boots_the_real_fixture_image() {
        let path = CString::new("tests/fixtures/system-test.erofs").unwrap();
        let probe = unsafe { graft_image_probe_file(path.as_ptr()) };
        let probe_json = unsafe { CStr::from_ptr(probe).to_str().unwrap().to_string() };
        unsafe { graft_string_free(probe) };
        assert!(probe_json.contains("\"ok\":true"), "{probe_json}");
        assert!(probe_json.contains("\"block_size\":4096"), "{probe_json}");
        assert!(probe_json.contains("\"has_hello\":true"), "{probe_json}");
        assert!(probe_json.contains("\"name\":\"system\""), "{probe_json}");

        let mut exit_code: c_int = -99;
        let mut err_code: c_int = -99;
        let out = unsafe {
            graft_boot_guest(path.as_ptr(), 1000, &mut exit_code, &mut err_code)
        };
        let json = unsafe { CStr::from_ptr(out).to_str().unwrap().to_string() };
        unsafe { graft_string_free(out) };
        assert_eq!(err_code, 0, "{json}");
        assert_eq!(exit_code, 0, "{json}");
        assert!(json.contains("\"ok\":true"), "{json}");
        assert!(json.contains("/system/bin/hello"), "{json}");
        assert!(json.contains("hello\\n"), "guest output missing: {json}");
        assert!(json.contains("\"steps\":"), "{json}");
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
}
