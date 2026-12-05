import Foundation
import Combine

/// Manages the build-time translated (AOT) unit manifest.
///
/// AOT units are ELF/OAT slices translated to ARM64 at build time and linked
/// into the signed `__TEXT` segment, exactly like twoyi's 2852-unit strategy.
/// They are what lets Graft run on stock iOS with no JIT entitlement.
struct AOTUnit: Identifiable {
    let id = UUID()
    let name: String
    let blocks: Int
    let translated: Bool
}

final class AOTManager: ObservableObject {
    @Published private(set) var units: [AOTUnit] = []
    @Published private(set) var manifestLoaded = false
    /// True only when a real `aot-manifest.json` was found in the bundle.
    @Published private(set) var manifestPresent = false

    /// The manifest shipped in the app bundle, produced by `tools/aotc`.
    private let manifestName = "aot-manifest"

    @discardableResult
    func loadManifest() -> (present: Bool, translated: Int, blocks: Int) {
        guard !manifestLoaded else {
            return (manifestPresent, translatedCount, totalBlocks)
        }
        var loaded: [AOTUnit] = []
        var present = false

        if let url = Bundle.main.url(forResource: manifestName, withExtension: "json"),
           let data = try? Data(contentsOf: url),
           let json = try? JSONSerialization.jsonObject(with: data) as? [[String: Any]] {
            present = true
            for entry in json {
                let name = entry["name"] as? String ?? "guest.so"
                let blocks = entry["blocks"] as? Int ?? 0
                let translated = entry["translated"] as? Bool ?? false
                loaded.append(AOTUnit(name: name, blocks: blocks, translated: translated))
            }
        }

        // No manifest means no translated units. Do not fabricate a baseline:
        // the boot UI must reflect that this build is running the interpreter
        // or block engine, not a signed AOT image.
        let apply = {
            self.units = loaded
            self.manifestPresent = present
            self.manifestLoaded = true
        }
        if Thread.isMainThread {
            apply()
        } else {
            DispatchQueue.main.async(execute: apply)
        }
        let translated = loaded.filter(\.translated).count
        let blocks = loaded.filter(\.translated).reduce(0) { $0 + $1.blocks }
        return (present, translated, blocks)
    }

    var totalBlocks: Int {
        units.filter { $0.translated }.reduce(0) { $0 + $1.blocks }
    }

    var translatedCount: Int {
        units.filter { $0.translated }.count
    }
}
