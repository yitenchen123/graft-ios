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

    /// Libraries Graft ships, in DEPENDENCY order. MesaEGL -> MesaGallium ->
    /// libMoltenVK, so the Vulkan ICD must be loaded first and its handle kept
    /// alive; otherwise dyld cannot resolve `@rpath/libMoltenVK.dylib`.
    /// `candidates` are bundle-relative: XcodeGen's resource copy of a bare
    /// .dylib historically lands at the bundle ROOT while frameworks land in
    /// Frameworks/, so we accept both and prefer the Frameworks/ copy (which
    /// is what @rpath needs for Mesa's own dependency resolution).
    private static let manifest: [(name: String, candidates: [String])] = [
        ("libMoltenVK.dylib", ["Frameworks/libMoltenVK.dylib", "libMoltenVK.dylib"]),
        ("MoltenVK.framework", ["Frameworks/MoltenVK.framework/MoltenVK"]),
        ("MesaGallium.framework", ["Frameworks/MesaGallium.framework/MesaGallium"]),
        ("MesaEGL.framework", ["Frameworks/MesaEGL.framework/MesaEGL"]),
    ]

    /// Handles kept open for the lifetime of the probe. Releasing the Vulkan
    /// ICD before Mesa loads would make `@rpath/libMoltenVK.dylib` unresolvable.
    private var keptHandles: [UnsafeMutableRawPointer] = []

    /// Probe every shipped library in dependency order. Safe to call
    /// repeatedly — each call re-runs dlopen so a library that failed once can
    /// be retried.
    func probe() {
        let bundlePath = Bundle.main.bundlePath
        var result: [Entry] = []
        // Preload the root-level dylib into Frameworks/ at runtime when a
        // stale bundle lacks it there. Best-effort; failures are non-fatal.
        Self.ensureMoltenVKInFrameworks(bundlePath: bundlePath)

        //RTLD_GLOBAL exports MoltenVK's symbols so MesaGallium can bind to it.
        let flags = RTLD_LAZY | RTLD_GLOBAL

        for item in Self.manifest {
            let resolved = item.candidates
                .map { (bundlePath as NSString).appendingPathComponent($0) }
                .first { FileManager.default.fileExists(atPath: $0) }

            guard let full = resolved else {
                result.append(Entry(
                    name: item.name,
                    expectedPath: item.candidates.joined(separator: " | "),
                    resolvedPath: nil,
                    fileSize: 0,
                    loadState: .missing,
                    minIOS: nil,
                    detail: "bundle 中不存在该文件（已找：\(item.candidates.joined(separator: ", "))）"
                ))
                continue
            }

            let size = (try? FileManager.default.attributesOfItem(atPath: full)[.size] as? Int64) ?? 0
            var state: Entry.LoadState = .missing
            var detail = ""
            if let handle = dlopen(full, flags) {
                state = .loaded
                detail = "dlopen 成功"
                // Keep the handle alive so dependent libraries stay resolvable.
                keptHandles.append(handle)
            } else {
                state = .failed
                let err = dlerror().map { String(cString: $0) } ?? "未知错误"
                detail = err
            }

            result.append(Entry(
                name: item.name,
                expectedPath: item.candidates[0],
                resolvedPath: full,
                fileSize: size,
                loadState: state,
                minIOS: Self.readMinIOS(path: full),
                detail: detail
            ))
        }

        DispatchQueue.main.async {
            self.entries = result
            self.probed = true
        }
    }

    /// If the bare .dylib only exists at the bundle root (old XcodeGen copy
    /// behaviour) and Frameworks/ lacks it, copy it there so MesaGallium's
    /// `@rpath/libMoltenVK.dylib` resolves. Writable on jailbroken/TrollStore
    /// installs; on a sandboxed app this is a harmless no-op.
    private static func ensureMoltenVKInFrameworks(bundlePath: String) {
        let fm = FileManager.default
        let root = (bundlePath as NSString).appendingPathComponent("libMoltenVK.dylib")
        let fwDir = (bundlePath as NSString).appendingPathComponent("Frameworks")
        let dest = (fwDir as NSString).appendingPathComponent("libMoltenVK.dylib")
        guard fm.fileExists(atPath: root), !fm.fileExists(atPath: dest) else { return }
        try? fm.createDirectory(atPath: fwDir, withIntermediateDirectories: true)
        try? fm.copyItem(atPath: root, toPath: dest)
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
