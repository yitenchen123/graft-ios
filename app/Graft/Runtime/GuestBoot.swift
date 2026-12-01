import Foundation

/// Boots the Android guest userland.
///
/// Boot sequence:
///   1. Locate `system.erofs` **bundled inside the IPA** (Bundle.main) — no
///      extra download, no separate image fetch. Documents may optionally
///      hold a replacement image, but is never required.
///   2. Validate its EROFS superblock through the Rust core FFI.
///   3. Report the negotiated AOT/JIT capability bits.
///   4. Plan the read-only system + writable overlay mount.
///
/// The Android 17 rootfs is packaged into the app at build time (see
/// `.github/workflows/build.yml`), so a shipped IPA is self-contained: the
/// guest system image is already on the device the moment install finishes.
/// A skeleton build without the image still exposes the native runtime
/// (interpreter/AOT/JIT) but skips Android init.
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

    /// Image lookup order (self-contained IPA first):
    ///   1. `system.erofs` bundled in the app (shipped inside the IPA) —
    ///      always present in a release build, no download needed.
    ///   2. `system.erofs` in Documents (optional user replacement).
    ///
    /// - Parameters:
    ///   - capabilities: bitmask from `GraftFFI.capabilities(engine)`.
    ///   - documentsURL: app Documents directory (injectable for tests).
    static func boot(
        capabilities: Int32 = 0,
        documentsURL: URL? = nil
    ) -> Result<BootReport, Error> {
        let fm = FileManager.default

        // 1. Preferred: image baked into the IPA at build time.
        let bundled = Bundle.main.url(forResource: "system", withExtension: "erofs")
        // 2. Optional: user-supplied replacement in Documents.
        let docs = documentsURL ?? fm.urls(for: .documentDirectory, in: .userDomainMask).first
        let documentImage = docs?.appendingPathComponent("system.erofs")

        let rootfs: URL? = {
            if let bundled, fm.fileExists(atPath: bundled.path) { return bundled }
            if let documentImage, fm.fileExists(atPath: documentImage.path) { return documentImage }
            return nil
        }()

        guard let rootfs else {
            // No image shipped in this build (skeleton): runtime is ready but
            // Android init cannot start. Release builds bundle the image.
            let report = BootReport(
                imagePath: "(none)",
                capabilityBits: capabilities,
                mountPlan: "客体运行时就绪（IPA 未内置 system.erofs，跳过 Android init）",
                summary: "原生运行时就绪 · AOT=\(capabilities & 1 != 0) JIT=\(capabilities & 2 != 0) 解释器=\(capabilities & 4 != 0)"
            )
            return .success(report)
        }

        let valid = GraftFFI.validateImage(at: rootfs.path)
        guard valid == 1 else {
            return .failure(BootError.invalidImage(rootfs.path))
        }

        let source = rootfs == bundled ? "IPA 内置" : "Documents 替换"
        let plan = "system.erofs(ro, \(source)) + overlay(/data) -> /system;/vendor;/apex"
        let report = BootReport(
            imagePath: rootfs.path,
            capabilityBits: capabilities,
            mountPlan: plan,
            summary: "Android 17 镜像已随 IPA 加载并校验 · AOT=\(capabilities & 1 != 0) JIT=\(capabilities & 2 != 0) 解释器=\(capabilities & 4 != 0)"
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
