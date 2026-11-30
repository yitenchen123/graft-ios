import Foundation

/// APK / XAPK / APKS / APKM installer.
///
/// An APK is a ZIP. This module parses the archive, reads `AndroidManifest.xml`
/// (binary XML) and `classes*.dex`, verifies the arm64-v8a native libraries,
/// and stages them into the guest's `/data/app` overlay. Full binary-XML
/// decoding and DEX verification land in later rounds; the skeleton parses
/// the ZIP structure and reports what it finds.
struct APKInfo {
    let fileName: String
    let size: Int64
    let hasArm64Native: Bool
    let dexCount: Int
    let nativeLibs: [String]
}

enum APKInstallError: LocalizedError {
    case notAPK
    case corrupt

    var errorDescription: String? {
        switch self {
        case .notAPK: return "不是有效的 APK/ZIP 文件"
        case .corrupt: return "APK 结构损坏"
        }
    }
}

final class APKInstaller {

    /// Inspect an APK without installing it.
    static func inspect(url: URL) throws -> APKInfo {
        let size = (try? FileManager.default.attributesOfItem(atPath: url.path)[.size] as? Int64) ?? 0
        guard let archive = try? ZipReader(url: url) else { throw APKInstallError.notAPK }
        let names = archive.names

        let dex = names.filter { $0.hasSuffix(".dex") && $0.contains("classes") }
        let libs = names.filter { $0.hasPrefix("lib/arm64-v8a/") && $0.hasSuffix(".so") }
        guard names.contains("AndroidManifest.xml") else { throw APKInstallError.corrupt }

        return APKInfo(
            fileName: url.lastPathComponent,
            size: size,
            hasArm64Native: !libs.isEmpty,
            dexCount: dex.count,
            nativeLibs: libs.map { URL(fileURLWithPath: $0).lastPathComponent }
        )
    }

    /// Install into the guest overlay (stub: stages the file, FFI in full build).
    static func install(url: URL, info: APKInfo) -> Bool {
        guard info.hasArm64Native else { return false }
        let docs = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask).first!
        let dest = docs.appendingPathComponent("guest/data/app/\(url.lastPathComponent)")
        try? FileManager.default.createDirectory(at: dest.deletingLastPathComponent(),
                                                  withIntermediateDirectories: true)
        try? FileManager.default.copyItem(at: url, to: dest)
        // Full build: graft_apk_install(dest.path) → binder PM.installPackage.
        return FileManager.default.fileExists(atPath: dest.path)
    }
}

/// Minimal local ZIP central-directory reader, enough to list entries.
/// Avoids a third-party dependency so the skeleton stays buildable anywhere.
private struct ZipReader {
    let names: [String]

    init?(url: URL) {
        guard let data = try? Data(contentsOf: url) else { return nil }
        var result: [String] = []
        var i = 0
        let bytes = [UInt8](data)
        // Walk local file headers: signature 0x04034b50, name at offset 26.
        while i + 30 <= bytes.count {
            let sig = UInt32(bytes[i]) | (UInt32(bytes[i + 1]) << 8) |
                      (UInt32(bytes[i + 2]) << 16) | (UInt32(bytes[i + 3]) << 24)
            if sig != 0x04034b50 { break }
            let nameLen = Int(bytes[i + 26]) | (Int(bytes[i + 27]) << 8)
            let extraLen = Int(bytes[i + 28]) | (Int(bytes[i + 29]) << 8)
            let compSize = UInt32(bytes[i + 18]) | (UInt32(bytes[i + 19]) << 8) |
                           (UInt32(bytes[i + 20]) << 16) | (UInt32(bytes[i + 21]) << 24)
            let start = i + 30
            guard start + nameLen <= bytes.count else { break }
            let nameData = Data(bytes[start..<(start + nameLen)])
            if let name = String(data: nameData, encoding: .utf8) { result.append(name) }
            i = start + nameLen + extraLen + Int(compSize)
        }
        names = result
        if result.isEmpty { return nil }
    }
}
