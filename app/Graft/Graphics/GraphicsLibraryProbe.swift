import Foundation
import Combine
import Darwin

/// Real, on-device verification that the graphics libraries are physically
/// present in the app bundle and loadable.
///
/// Graft's rule is "no decision-only shells": the UI must never claim Mesa or
/// MoltenVK is active unless the Mach-O image actually loaded. This type
/// dlopen()s each shipped library from the bundle and reports what happened.
final class GraphicsLibraryProbe: ObservableObject {

    struct Entry: Identifiable {
        let id = UUID()
        let name: String
        /// Bundle-relative path we expect the file at.
        let expectedPath: String
        /// Resolved absolute path, nil when the file is absent.
        let resolvedPath: String?
        let fileSize: Int64
        /// Result of `dlopen`.
        let loadState: LoadState
        /// Minimum iOS version recorded in the Mach-O, when readable.
        let minIOS: String?
        let detail: String

        enum LoadState: String {
            case loaded = "已加载"
            case missing = "缺失"
            case failed = "加载失败"
        }

        var isOK: Bool { loadState == .loaded }
    }

    @Published private(set) var entries: [Entry] = []
    @Published private(set) var probed = false

    /// Libraries Graft ships, in load order (MoltenVK first: MesaGallium links it).
    private static let manifest: [(name: String, path: String)] = [
        ("libMoltenVK.dylib", "Frameworks/libMoltenVK.dylib"),
        ("MoltenVK.framework", "Frameworks/MoltenVK.framework/MoltenVK"),
        ("MesaEGL.framework", "Frameworks/MesaEGL.framework/MesaEGL"),
        ("MesaGallium.framework", "Frameworks/MesaGallium.framework/MesaGallium"),
    ]

    /// Probe every shipped library. Safe to call repeatedly — each call
    /// re-runs dlopen so a library that failed once can be retried.
    func probe() {
        let bundlePath = Bundle.main.bundlePath
        var result: [Entry] = []

        for item in Self.manifest {
            let full = (bundlePath as NSString).appendingPathComponent(item.path)
            let exists = FileManager.default.fileExists(atPath: full)
            let size = exists
                ? (try? FileManager.default.attributesOfItem(atPath: full)[.size] as? Int64) ?? 0
                : 0

            var state: Entry.LoadState = .missing
            var detail = exists ? "" : "bundle 中不存在该文件"
            if exists {
                if let handle = dlopen(full, RTLD_LAZY | RTLD_LOCAL) {
                    state = .loaded
                    detail = "dlopen 成功"
                    dlclose(handle)
                } else {
                    state = .failed
                    let err = dlerror().map { String(cString: $0) } ?? "未知错误"
                    detail = err
                }
            }

            result.append(Entry(
                name: item.name,
                expectedPath: item.path,
                resolvedPath: exists ? full : nil,
                fileSize: size,
                loadState: state,
                minIOS: exists ? Self.readMinIOS(path: full) : nil,
                detail: detail
            ))
        }

        DispatchQueue.main.async {
            self.entries = result
            self.probed = true
        }
    }

    var allLoaded: Bool {
        probed && !entries.isEmpty && entries.allSatisfy(\.isOK)
    }

    var loadedCount: Int { entries.filter(\.isOK).count }

    /// Read `LC_BUILD_VERSION`'s `minos` from a Mach-O arm64 image.
    /// Returns e.g. "16.0" or nil when the load command is absent/unreadable.
    static func readMinIOS(path: String) -> String? {
        guard let handle = FileHandle(forReadingAtPath: path) else { return nil }
        defer { try? handle.close() }
        guard let header = try? handle.read(upToCount: 32), header.count == 32 else { return nil }

        let magic = header.withUnsafeBytes { $0.load(as: UInt32.self).littleEndian }
        // MH_MAGIC_64 (0xfeedfacf) only; fat binaries are not shipped here.
        guard magic == 0xfeedfacf else { return nil }
        let ncmds = header.withUnsafeBytes { $0.load(fromByteOffset: 16, as: UInt32.self).littleEndian }
        let headerSize = 32

        guard let commands = try? handle.read(upToCount: Int(ncmds) * 8 + 4096) else { return nil }
        var offset = 0
        // Walk load commands looking for LC_BUILD_VERSION (0x32).
        for _ in 0..<Int(ncmds) {
            guard offset + 8 <= commands.count else { break }
            let cmd = commands.withUnsafeBytes {
                $0.load(fromByteOffset: offset, as: UInt32.self).littleEndian
            }
            let cmdsize = commands.withUnsafeBytes {
                $0.load(fromByteOffset: offset + 4, as: UInt32.self).littleEndian
            }
            guard cmdsize >= 8, offset + Int(cmdsize) <= commands.count else { break }
            if cmd == 0x32, Int(cmdsize) >= 24 {
                let minos = commands.withUnsafeBytes {
                    $0.load(fromByteOffset: offset + 12, as: UInt32.self).littleEndian
                }
                let major = (minos >> 16) & 0xffff
                let minor = (minos >> 8) & 0xff
                let patch = minos & 0xff
                return patch == 0 ? "\(major).\(minor)" : "\(major).\(minor).\(patch)"
            }
            offset += Int(cmdsize)
        }
        _ = headerSize
        return nil
    }
}
