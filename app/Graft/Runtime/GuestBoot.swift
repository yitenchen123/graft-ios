import Foundation

/// Boots the Android guest userland.
///
/// Boot sequence:
///   1. Locate `system.erofs` in the app Documents directory.
///   2. Validate its EROFS superblock through the Rust core FFI.
///   3. Report the negotiated AOT/JIT capability bits.
///   4. Plan the read-only system + writable overlay mount.
///
/// A skeleton build ships without the ~1 GB AOSP rootfs; those builds still
/// expose the native runtime (interpreter/AOT/JIT) but skip Android init.
enum GuestBoot {

    enum BootError: LocalizedError {
        case invalidImage(String)

        var errorDescription: String? {
            switch self {
            case .invalidImage(let path): return "Android 客体镜像无效或无法读取：\(path)"
            }
        }
    }

    struct BootReport {
        let imagePath: String
        let capabilityBits: Int32
        let mountPlan: String
        let summary: String

        var hasAOT: Bool { capabilityBits & 0b001 != 0 }
        var hasJIT: Bool { capabilityBits & 0b010 != 0 }
        var hasInterpreter: Bool { capabilityBits & 0b100 != 0 }
    }

    /// - Parameters:
    ///   - capabilities: bitmask from `GraftFFI.capabilities(engine)`.
    ///   - documentsURL: app Documents directory (injectable for tests).
    static func boot(
        capabilities: Int32 = 0,
        documentsURL: URL? = nil
    ) -> Result<BootReport, Error> {
        let fm = FileManager.default
        let docs = documentsURL ?? fm.urls(for: .documentDirectory, in: .userDomainMask).first
        let rootfs = docs?.appendingPathComponent("system.erofs")

        guard let rootfs, fm.fileExists(atPath: rootfs.path) else {
            // No rootfs shipped: the native runtime is ready but Android init
            // cannot start. This is the expected skeleton behavior.
            let report = BootReport(
                imagePath: "(none)",
                capabilityBits: capabilities,
                mountPlan: "客体运行时就绪（未检测到 system.erofs，跳过 Android init）",
                summary: "原生运行时就绪 · AOT=\(capabilities & 1 != 0) JIT=\(capabilities & 2 != 0) 解释器=\(capabilities & 4 != 0)"
            )
            return .success(report)
        }

        let valid = GraftFFI.validateImage(at: rootfs.path)
        guard valid == 1 else {
            return .failure(BootError.invalidImage(rootfs.path))
        }

        let plan = "system.erofs(ro) + overlay(/data) -> /system;/vendor;/apex"
        let report = BootReport(
            imagePath: rootfs.path,
            capabilityBits: capabilities,
            mountPlan: plan,
            summary: "Android 客体镜像已校验 · AOT=\(capabilities & 1 != 0) JIT=\(capabilities & 2 != 0) 解释器=\(capabilities & 4 != 0)"
        )
        return .success(report)
    }

    /// Async bridge kept for the existing call site in RuntimeEngine.
    static func boot(
        capabilities: Int32 = 0,
        completion: @escaping (Result<String, Error>) -> Void
    ) {
        switch boot(capabilities: capabilities) {
        case .success(let report): completion(.success(report.summary))
        case .failure(let error): completion(.failure(error))
        }
    }
}
