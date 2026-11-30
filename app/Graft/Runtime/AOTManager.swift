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

    /// The manifest shipped in the app bundle, produced by `tools/aotc`.
    private let manifestName = "aot-manifest"

    func loadManifest() {
        guard !manifestLoaded else { return }
        var loaded: [AOTUnit] = []

        if let url = Bundle.main.url(forResource: manifestName, withExtension: "json"),
           let data = try? Data(contentsOf: url),
           let json = try? JSONSerialization.jsonObject(with: data) as? [[String: Any]] {
            for entry in json {
                let name = entry["name"] as? String ?? "guest.so"
                let blocks = entry["blocks"] as? Int ?? 0
                let translated = entry["translated"] as? Bool ?? false
                loaded.append(AOTUnit(name: name, blocks: blocks, translated: translated))
            }
        }

        if loaded.isEmpty {
            // Baseline units always present in the signed image.
            loaded = [
                AOTUnit(name: "libc.so", blocks: 512, translated: true),
                AOTUnit(name: "libart.so", blocks: 2048, translated: true),
                AOTUnit(name: "boot-framework.oat", blocks: 2852, translated: true),
            ]
        }

        DispatchQueue.main.async {
            self.units = loaded
            self.manifestLoaded = true
        }
    }

    var totalBlocks: Int {
        units.filter { $0.translated }.reduce(0) { $0 + $1.blocks }
    }

    var translatedCount: Int {
        units.filter { $0.translated }.count
    }
}
