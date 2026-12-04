import Foundation

#if canImport(GraftCore)
import GraftCore
#endif

/// Thin Swift wrapper over the C ABI exported by `graft-core`.
/// The `GraftCore` module exposes the plain C functions; this type keeps the
/// unsafe pointer handling in one place and presents a Swift-friendly API.
enum GraftFFI {

    /// Negotiated execution mode, matching `graft_engine_negotiate` return codes.
    enum Mode: Int32 {
        case aotOnly = 0
        case aotPlusJit = 1
        case interpreter = 2

        var label: String {
            switch self {
            case .aotOnly: return "AOT"
            case .aotPlusJit: return "AOT+JIT"
            case .interpreter: return "interpreter"
            }
        }
    }

    static func version() -> String {
        guard let p = graft_version() else { return "unknown" }
        defer { graft_string_free(p) }
        return String(cString: p)
    }

    /// Create an engine with `aotUnits` build-time translated units and a flag
    /// indicating whether runtime codegen (JIT) is available on this host.
    static func makeEngine(aotUnits: Int32, jitAvailable: Bool) -> UnsafeMutableRawPointer {
        graft_engine_new(aotUnits, jitAvailable ? 1 : 0)
    }

    static func negotiate(_ engine: UnsafeMutableRawPointer, jitAvailable: Bool) -> Mode {
        let code = graft_engine_negotiate(engine, jitAvailable ? 1 : 0)
        return Mode(rawValue: code) ?? .interpreter
    }

    static func aotBlocks(_ engine: UnsafeMutableRawPointer) -> UInt64 {
        graft_engine_aot_blocks(engine)
    }

    static func modeLabel(_ engine: UnsafeMutableRawPointer) -> String {
        guard let p = graft_engine_mode_label(engine) else { return "?" }
        defer { graft_string_free(p) }
        return String(cString: p)
    }

    static func freeEngine(_ engine: UnsafeMutableRawPointer) {
        graft_engine_free(engine)
    }

    /// Load and execute a real AArch64 ELF on the interpreter, returning its
    /// captured stdout. This is the M1 execution-chain proof: a static ELF
    /// calling write(1, "hello", n) yields that string back to Swift.
    static func runELF(_ bytes: [UInt8], maxSteps: UInt64 = 1_000_000) -> GuestResult {
        var exitCode: Int32 = -1
        var errCode: Int32 = -1
        let out = bytes.withUnsafeBytes { raw in
            graft_run_elf(
                raw.baseAddress?.assumingMemoryBound(to: UInt8.self),
                bytes.count,
                maxSteps,
                &exitCode,
                &errCode
            )
        }
        defer { graft_string_free(out) }
        let text = out.map { String(cString: $0) } ?? ""
        return GuestResult(output: text, exitCode: exitCode, errorCode: errCode)
    }

    /// Load and execute an ELF with the pure-data block interpreter (no JIT,
    /// always available on stock iOS). `blockHits`/`blockMisses` report L1
    /// decoded-block cache activity so the UI can prove the fast path engages.
    static func runELFBlock(_ bytes: [UInt8], maxSteps: UInt64 = 1_000_000) -> GuestResult {
        var exitCode: Int32 = -1
        var errCode: Int32 = -1
        var stats: UInt64 = 0
        let out = bytes.withUnsafeBytes { raw in
            graft_run_elf_block(
                raw.baseAddress?.assumingMemoryBound(to: UInt8.self),
                bytes.count,
                maxSteps,
                &exitCode,
                &errCode,
                &stats
            )
        }
        defer { graft_string_free(out) }
        let text = out.map { String(cString: $0) } ?? ""
        let hits = UInt32(truncatingIfNeeded: stats >> 32)
        let misses = UInt32(truncatingIfNeeded: stats)
        return GuestResult(output: text, exitCode: exitCode, errorCode: errCode,
                           blockHits: UInt64(hits), blockMisses: UInt64(misses))
    }

    struct GuestResult {
        let output: String
        let exitCode: Int32
        let errorCode: Int32
        var blockHits: UInt64 = 0
        var blockMisses: UInt64 = 0
        var succeeded: Bool { errorCode == 0 }
    }

    /// Runtime capability bitmask: bit0 AOT, bit1 JIT, bit2 interpreter fallback.
    static func capabilities(_ engine: UnsafeMutableRawPointer) -> Int32 {
        graft_capabilities(engine)
    }

    // MARK: - JIT

    /// Authorization paths, matching Rust `JitAuth::code`.
    enum JitAuthCode: Int32 {
        case jailbreak = 0
        case debuggerBless = 1
        case onDevicePairing = 2
        case unavailable = 3
    }

    /// Result of a real JIT self-check (write `movz w0,#42; ret` into RX, call it).
    struct JitSelfCheck {
        let executedNatively: Bool
        let value: Int32
        var works: Bool { executedNatively && value == 42 }
    }

    /// Run the Henge-style JIT self-check through the Rust core. A `works == true`
    /// proves runtime code generation is genuinely available, not just assumed.
    static func jitSelfCheck() -> JitSelfCheck {
        var result: Int32 = -1
        let backend = graft_jit_selfcheck(&result)
        return JitSelfCheck(executedNatively: backend == 0, value: result)
    }

    static func jitAuthLabel(_ code: JitAuthCode) -> String {
        guard let p = graft_jit_auth_label(code.rawValue) else { return "?" }
        defer { graft_string_free(p) }
        return String(cString: p)
    }

    static func jitAuthGrants(_ code: JitAuthCode) -> Bool {
        graft_jit_auth_grants(code.rawValue) != 0
    }

    /// Measured native-passthrough coverage of an ELF's entry code.
    /// `ratioPerMille` is 0..1000 (1000 = every instruction runs natively).
    /// The six counters are [total, verbatim, relocated, internalBranch,
    /// returns, boundary]. This is the real "how much runs natively" number.
    struct JitCoverage {
        let ratioPerMille: Int32
        let total: UInt32
        let verbatim: UInt32
        let relocated: UInt32
        let internalBranch: UInt32
        let returns: UInt32
        let boundary: UInt32
        var percent: Double { Double(ratioPerMille) / 10.0 }
    }

    static func jitCoverage(_ bytes: [UInt8], maxWords: Int = 32) -> JitCoverage? {
        var counters = [UInt32](repeating: 0, count: 6)
        let ratio: Int32 = bytes.withUnsafeBytes { raw in
            graft_jit_coverage(
                raw.baseAddress?.assumingMemoryBound(to: UInt8.self),
                bytes.count,
                maxWords,
                &counters
            )
        }
        guard ratio >= 0 else { return nil }
        return JitCoverage(
            ratioPerMille: ratio,
            total: counters[0], verbatim: counters[1], relocated: counters[2],
            internalBranch: counters[3], returns: counters[4], boundary: counters[5]
        )
    }

    /// Validate an EROFS guest image at a filesystem path.
    /// 1 = valid, 0 = invalid image, -1 = unreadable.
    static func validateImage(at path: String) -> Int32 {
        path.withCString { graft_validate_image_file($0) }
    }

    // MARK: - Guest image probe

    /// What the core's EROFS reader found in an image: superblock facts, the
    /// root directory, and whether the files the boot path needs are there.
    struct ImageProbe: Decodable {
        let blockSize: Int
        let inodes: Int
        let rootEntries: Int
        let names: [String]
        let hasInit: Bool
        let initLayout: String
        let initSize: Int
        let hasLibc: Bool
        let libcSize: Int
        let libcLayout: String
        let error: String?

        enum CodingKeys: String, CodingKey {
            case blockSize = "block_size"
            case inodes
            case rootEntries = "root_entries"
            case names
            case hasInit = "has_init"
            case initLayout = "init_layout"
            case initSize = "init_size"
            case hasLibc = "has_libc"
            case libcSize = "libc_size"
            case libcLayout = "libc_layout"
            case error
        }

        static func failed(_ message: String) -> ImageProbe {
            ImageProbe(blockSize: 0, inodes: 0, rootEntries: 0, names: [],
                       hasInit: false, initLayout: "missing", initSize: 0,
                       hasLibc: false, libcSize: 0, libcLayout: "missing",
                       error: message)
        }
    }

    private struct ProbeError: Decodable {
        let error: String
    }

    static func probeImage(at path: String) -> ImageProbe? {
        guard let p = graft_image_probe_file(path) else { return nil }
        defer { graft_string_free(p) }
        let data = Data(String(cString: p).utf8)
        if let probe = try? JSONDecoder().decode(ImageProbe.self, from: data) { return probe }
        if let failure = try? JSONDecoder().decode(ProbeError.self, from: data) {
            return ImageProbe.failed(failure.error)
        }
        return nil
    }

    // MARK: - APK

    /// Host-side APK inspection, produced by the Rust core's ZIP central
    /// directory walk. Identity fields are empty for a real APK whose manifest
    /// is DEFLATE-compressed; the inventory (manifest, DEX, arm64 libraries) is
    /// always present. `error` is non-nil when the file is not an APK.
    struct APKReport: Decodable {
        let package: String
        let versionName: String
        let versionCode: Int
        let minSdk: Int
        let hasManifest: Bool
        let dexCount: Int
        let entryCount: Int
        let arm64Libs: [String]
        let nativeLibs: [String]
        let error: String?

        enum CodingKeys: String, CodingKey {
            case package
            case versionName = "version_name"
            case versionCode = "version_code"
            case minSdk = "min_sdk"
            case hasManifest = "has_manifest"
            case dexCount = "dex_count"
            case entryCount = "entry_count"
            case arm64Libs = "arm64_libs"
            case nativeLibs = "native_libs"
            case error
        }

        var hasArm64Native: Bool { !arm64Libs.isEmpty }
    }

    static func inspectAPK(at path: String) -> APKReport? {
        guard let p = graft_apk_inspect_file(path) else { return nil }
        defer { graft_string_free(p) }
        let data = Data(String(cString: p).utf8)
        return try? JSONDecoder().decode(APKReport.self, from: data)
    }
}

// MARK: - C function declarations
// When GraftCore module map is present these come from the module; the
// declarations below are the authoritative signatures used by the bridge.

@_silgen_name("graft_version")
private func graft_version() -> UnsafeMutablePointer<CChar>?

@_silgen_name("graft_string_free")
private func graft_string_free(_ p: UnsafeMutablePointer<CChar>?)

@_silgen_name("graft_engine_new")
private func graft_engine_new(_ aotUnits: Int32, _ jitAvailable: Int32) -> UnsafeMutableRawPointer

@_silgen_name("graft_engine_negotiate")
private func graft_engine_negotiate(_ engine: UnsafeMutableRawPointer, _ jit: Int32) -> Int32

@_silgen_name("graft_engine_aot_blocks")
private func graft_engine_aot_blocks(_ engine: UnsafeMutableRawPointer) -> UInt64

@_silgen_name("graft_engine_mode_label")
private func graft_engine_mode_label(_ engine: UnsafeMutableRawPointer) -> UnsafeMutablePointer<CChar>?

@_silgen_name("graft_engine_free")
private func graft_engine_free(_ engine: UnsafeMutableRawPointer)

@_silgen_name("graft_run_elf")
private func graft_run_elf(
    _ elfBytes: UnsafePointer<UInt8>?,
    _ len: Int,
    _ maxSteps: UInt64,
    _ exitCode: UnsafeMutablePointer<Int32>?,
    _ errCode: UnsafeMutablePointer<Int32>?
) -> UnsafeMutablePointer<CChar>?

@_silgen_name("graft_run_elf_block")
private func graft_run_elf_block(
    _ elfBytes: UnsafePointer<UInt8>?,
    _ len: Int,
    _ maxSteps: UInt64,
    _ exitCode: UnsafeMutablePointer<Int32>?,
    _ errCode: UnsafeMutablePointer<Int32>?,
    _ blockStats: UnsafeMutablePointer<UInt64>?
) -> UnsafeMutablePointer<CChar>?

@_silgen_name("graft_capabilities")
private func graft_capabilities(_ engine: UnsafeMutableRawPointer) -> Int32

@_silgen_name("graft_validate_image_file")
private func graft_validate_image_file(_ path: UnsafePointer<CChar>?) -> Int32

@_silgen_name("graft_jit_selfcheck")
private func graft_jit_selfcheck(_ result: UnsafeMutablePointer<Int32>?) -> Int32

@_silgen_name("graft_jit_auth_label")
private func graft_jit_auth_label(_ code: Int32) -> UnsafeMutablePointer<CChar>?

@_silgen_name("graft_jit_auth_grants")
private func graft_jit_auth_grants(_ code: Int32) -> Int32

@_silgen_name("graft_jit_coverage")
private func graft_jit_coverage(
    _ elfBytes: UnsafePointer<UInt8>?,
    _ len: Int,
    _ maxWords: Int,
    _ coverage: UnsafeMutablePointer<UInt32>?
) -> Int32

@_silgen_name("graft_apk_inspect_file")
private func graft_apk_inspect_file(_ path: UnsafePointer<CChar>?) -> UnsafeMutablePointer<CChar>?

@_silgen_name("graft_image_probe_file")
private func graft_image_probe_file(_ path: UnsafePointer<CChar>?) -> UnsafeMutablePointer<CChar>?
