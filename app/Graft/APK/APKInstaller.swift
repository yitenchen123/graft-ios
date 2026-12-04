import Foundation

enum APKInstallError: LocalizedError {
    case notAPK(String)
    case stagingFailed(String)

    var errorDescription: String? {
        switch self {
        case .notAPK(let name): return "不是有效的 APK：\(name)"
        case .stagingFailed(let reason): return "写入客体 /data/app 失败：\(reason)"
        }
    }
}

/// Stages APK / XAPK / APKS / APKM files into the guest's writable `/data/app`
/// overlay. Inspection is the Rust core's job (`GraftFFI.inspectAPK`); this
/// only owns the filesystem side.
enum APKInstaller {

    /// `Documents/guest/data/app` — the guest's `/data/app`.
    static func stagingDirectory() -> URL {
        GuestBoot.overlayRoot().appendingPathComponent("data/app", isDirectory: true)
    }

    static func size(of url: URL) -> Int64 {
        (try? FileManager.default.attributesOfItem(atPath: url.path)[.size] as? Int64) ?? 0
    }

    /// Copy an imported package into the overlay and return its staged URL.
    static func stage(url: URL) throws -> URL {
        let fm = FileManager.default
        let directory = stagingDirectory()
        do {
            try fm.createDirectory(at: directory, withIntermediateDirectories: true)
        } catch {
            throw APKInstallError.stagingFailed(error.localizedDescription)
        }
        let destination = directory.appendingPathComponent(url.lastPathComponent)
        if fm.fileExists(atPath: destination.path) {
            try? fm.removeItem(at: destination)
        }
        do {
            try fm.copyItem(at: url, to: destination)
        } catch {
            throw APKInstallError.stagingFailed(error.localizedDescription)
        }
        return destination
    }

    static func remove(fileName: String) {
        let url = stagingDirectory().appendingPathComponent(fileName)
        try? FileManager.default.removeItem(at: url)
    }
}
