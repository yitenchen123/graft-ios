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
