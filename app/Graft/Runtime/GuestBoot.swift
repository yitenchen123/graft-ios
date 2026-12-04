import Foundation

/// Boots the Android guest userland from the LineageOS 24 (Android 17) image.
///
/// The boot sequence is a chain of verifiable stages; each one reports its own
/// state so the console can show exactly where a run stopped:
///
///   1. `locate`    — find `system.erofs` (bundled in the IPA, else Documents)
///   2. `validate`  — parse the EROFS superblock and walk the image
///   3. `mount`     — plan read-only `/system` + the writable overlay
///   4. `guestInit` — read `/system/bin/init` and start the guest's init / zygote
///   5. `desktop`   — the guest compositor is up
///
/// Stages 1–3 are real, and stage 4 reads the image for `init` and `libc.so`
/// through the core's EROFS reader. Starting the guest userland is where the
/// boot stops: the core has the ELF loader, the interpreter and the Linux ABI
/// plumbing, but no init/zygote orchestration yet, and a shipped Android image
/// stores its files compressed (LZ4), which the reader does not decode yet.
enum GuestBoot {

    enum Stage: String, CaseIterable {
        case locate, validate, mount, guestInit, desktop

        var title: String {
            switch self {
            case .locate:    return "定位系统镜像"
            case .validate:  return "校验并读取 EROFS"
            case .mount:     return "挂载 /system 与 overlay"
            case .guestInit: return "启动 init / zygote"
            case .desktop:   return "进入桌面"
            }
        }
    }

    struct Step: Identifiable {
        enum State { case pending, active, done, failed }

        let stage: Stage
        var detail: String
        var state: State

        var id: String { stage.rawValue }
        var title: String { stage.title }
    }

    enum BootError: LocalizedError {
        case imageMissing
        case invalidImage(String)
        case overlayFailed(String)
        case initMissing
        case initCompressed(String)
        case guestInitUnavailable(String)

        var errorDescription: String? {
            switch self {
            case .imageMissing:
                return "未找到 system.erofs：IPA 未内置镜像，Documents 里也没有替换镜像"
            case .invalidImage(let path):
                return "Android 客体镜像无效或无法读取：\(path)"
            case .overlayFailed(let reason):
                return "无法准备可写 overlay：\(reason)"
            case .initMissing:
                return "镜像里没有 /system/bin/init：这是占位镜像，导入真实 LineageOS 24 镜像才能启动"
            case .initCompressed(let layout):
                return "init 是压缩布局（\(layout)）：读取器尚未支持 EROFS 压缩布局，无法取出客体文件"
            case .guestInitUnavailable(let reason):
                return "客体 init 尚未实现：\(reason)"
            }
        }
    }

    /// Where the guest image came from.
    enum ImageSource: String {
        case bundled = "IPA 内置"
        case documents = "Documents 替换"
    }

    struct ImageInfo {
        let url: URL
        let source: ImageSource
        let sizeBytes: Int64
        let isValid: Bool
        let probe: GraftFFI.ImageProbe?

        var sizeDescription: String {
            ByteCountFormatter.string(fromByteCount: sizeBytes, countStyle: .file)
        }
    }

    static func documentsDirectory() -> URL {
        FileManager.default.urls(for: .documentDirectory, in: .userDomainMask).first
            ?? URL(fileURLWithPath: NSTemporaryDirectory())
    }

    /// Root of the writable guest overlay (`/data` and the mount points).
    static func overlayRoot(documentsURL: URL? = nil) -> URL {
        (documentsURL ?? documentsDirectory()).appendingPathComponent("guest", isDirectory: true)
    }

    // MARK: - Image

    /// Image lookup order: the copy shipped inside the IPA first (install ==
    /// ready, no download), then a user-supplied replacement in Documents.
    static func locateImage(documentsURL: URL? = nil) -> (url: URL, source: ImageSource)? {
        let fm = FileManager.default
        if let bundled = Bundle.main.url(forResource: "system", withExtension: "erofs"),
           fm.fileExists(atPath: bundled.path) {
            return (bundled, .bundled)
        }
        let docs = documentsURL ?? documentsDirectory()
        let override = docs.appendingPathComponent("system.erofs")
        if fm.fileExists(atPath: override.path) { return (override, .documents) }
        return nil
    }

    /// Locate the image, validate its superblock and probe what is inside.
    static func currentImage(documentsURL: URL? = nil) -> ImageInfo? {
        guard let found = locateImage(documentsURL: documentsURL) else { return nil }
        let size = (try? FileManager.default.attributesOfItem(atPath: found.url.path)[.size] as? Int64) ?? 0
        return ImageInfo(url: found.url,
                         source: found.source,
                         sizeBytes: size,
                         isValid: GraftFFI.validateImage(at: found.url.path) == 1,
                         probe: GraftFFI.probeImage(at: found.url.path))
    }

    /// Replace the guest image with a user-supplied LineageOS 24 `system.erofs`.
    static func installImage(from source: URL, documentsURL: URL? = nil) throws {
        let fm = FileManager.default
        let docs = documentsURL ?? documentsDirectory()
        try fm.createDirectory(at: docs, withIntermediateDirectories: true)
        let destination = docs.appendingPathComponent("system.erofs")
        if fm.fileExists(atPath: destination.path) { try fm.removeItem(at: destination) }
        try fm.copyItem(at: source, to: destination)
    }

    /// Drop the Documents override so the bundled image is used again.
    static func removeImageOverride(documentsURL: URL? = nil) throws {
        let docs = documentsURL ?? documentsDirectory()
        let destination = docs.appendingPathComponent("system.erofs")
        if FileManager.default.fileExists(atPath: destination.path) {
            try FileManager.default.removeItem(at: destination)
        }
    }

    // MARK: - Boot

    /// Run the boot sequence, reporting each stage as it moves.
    ///
    /// Returns `nil` once the guest desktop is up; otherwise the stage that
    /// stopped the boot, with the step list already carrying its detail.
    static func boot(capabilities: Int32 = 0,
                     documentsURL: URL? = nil,
                     onStep: @escaping (Step) -> Void) -> Error? {
        let fm = FileManager.default
        let docs = documentsURL ?? documentsDirectory()

        func report(_ stage: Stage, _ detail: String, _ state: Step.State) {
            onStep(Step(stage: stage, detail: detail, state: state))
        }

        // 1. locate
        report(.locate, "查找 system.erofs", .active)
        guard let found = locateImage(documentsURL: docs) else {
            report(.locate, "未找到 system.erofs", .failed)
            return BootError.imageMissing
        }
        let size = (try? fm.attributesOfItem(atPath: found.url.path)[.size] as? Int64) ?? 0
        let sizeText = ByteCountFormatter.string(fromByteCount: size, countStyle: .file)
        report(.locate, "\(found.source.rawValue) · \(sizeText)", .done)

        // 2. validate + probe
        report(.validate, "读取 EROFS 超级块", .active)
        guard GraftFFI.validateImage(at: found.url.path) == 1 else {
            report(.validate, "超级块校验失败", .failed)
            return BootError.invalidImage(found.url.path)
        }
        let probe = GraftFFI.probeImage(at: found.url.path)
        guard let probe, probe.error == nil else {
            report(.validate, probe?.error ?? "无法读取镜像内容", .failed)
            return BootError.invalidImage(found.url.path)
        }
        report(.validate, "有效 · 根目录 \(probe.rootEntries) 项 · init \(probe.hasInit ? "已找到" : "缺失")", .done)

        // 3. mount plan + writable overlay
        report(.mount, "准备 overlay 目录", .active)
        let overlay = overlayRoot(documentsURL: docs)
        do {
            try prepareOverlay(at: overlay)
        } catch {
            report(.mount, error.localizedDescription, .failed)
            return BootError.overlayFailed(error.localizedDescription)
        }
        report(.mount, "只读 /system + 可写 overlay（guest/）", .done)

        // 4. guest init — the stage the core does not implement yet.
        let mode = capabilities & 0b010 != 0 ? "AOT+JIT" : (capabilities & 0b001 != 0 ? "AOT" : "解释器")
        report(.guestInit, "执行模式 \(mode)", .active)
        guard probe.hasInit else {
            report(.guestInit, "镜像里没有 /system/bin/init", .failed)
            return BootError.initMissing
        }
        guard probe.initLayout != "compressed" else {
            report(.guestInit, "init 为压缩布局（\(probe.initLayout)），读取器不支持", .failed)
            return BootError.initCompressed(probe.initLayout)
        }
        let reason = "core 已有 ELF 加载、解释器与 Linux ABI 分派，但还没有 init/zygote 编排；"
            + "客体用户态起不来，桌面无法进入"
        report(.guestInit, "未实现", .failed)
        return BootError.guestInitUnavailable(reason)
    }

    /// Create the writable overlay skeleton the guest mounts over the image.
    private static func prepareOverlay(at root: URL) throws {
        let fm = FileManager.default
        for path in ["data", "data/app", "data/local/tmp", "system", "vendor", "apex"] {
            try fm.createDirectory(at: root.appendingPathComponent(path, isDirectory: true),
                                   withIntermediateDirectories: true)
        }
    }
}
