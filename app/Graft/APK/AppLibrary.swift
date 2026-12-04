import Foundation
import Combine

/// A package staged into the guest's `/data/app`.
struct InstalledApp: Identifiable, Codable, Equatable {
    let fileName: String
    let package: String
    let versionName: String
    let sizeBytes: Int64
    let dexCount: Int
    let arm64Libs: [String]
    let installedAt: Date

    var id: String { fileName }
    var displayName: String { package.isEmpty ? fileName : package }
    var sizeDescription: String {
        ByteCountFormatter.string(fromByteCount: sizeBytes, countStyle: .file)
    }
}

/// An imported file waiting for the user's confirmation.
struct PendingAPK: Identifiable {
    let url: URL
    let fileName: String
    let sizeBytes: Int64
    let report: GraftFFI.APKReport

    var id: String { url.path }

    var sizeDescription: String {
        ByteCountFormatter.string(fromByteCount: sizeBytes, countStyle: .file)
    }

    /// Why this file cannot be staged, if it cannot.
    var rejectionReason: String? {
        if let error = report.error { return error }
        if !report.hasManifest { return "缺少 AndroidManifest.xml" }
        return nil
    }

    var canInstall: Bool { rejectionReason == nil }
}

/// The guest's app list: inspect imported packages with the Rust core, stage
/// them into `/data/app`, and remember what was installed.
final class AppLibrary: ObservableObject {

    @Published private(set) var apps: [InstalledApp] = []

    private var storeURL: URL {
        APKInstaller.stagingDirectory().appendingPathComponent("library.json")
    }

    func load() {
        guard let data = try? Data(contentsOf: storeURL),
              let decoded = try? JSONDecoder().decode([InstalledApp].self, from: data) else {
            apps = []
            return
        }
        apps = decoded
    }

    /// Read an imported package without installing it.
    func inspect(url: URL) -> PendingAPK? {
        let scoped = url.startAccessingSecurityScopedResource()
        defer { if scoped { url.stopAccessingSecurityScopedResource() } }
        guard let report = GraftFFI.inspectAPK(at: url.path) else { return nil }
        return PendingAPK(url: url,
                          fileName: url.lastPathComponent,
                          sizeBytes: APKInstaller.size(of: url),
                          report: report)
    }

    /// Stage a confirmed package into the guest overlay.
    func install(_ pending: PendingAPK) throws {
        guard pending.canInstall else {
            throw APKInstallError.notAPK(pending.fileName)
        }
        let scoped = pending.url.startAccessingSecurityScopedResource()
        defer { if scoped { pending.url.stopAccessingSecurityScopedResource() } }
        _ = try APKInstaller.stage(url: pending.url)

        let app = InstalledApp(fileName: pending.fileName,
                               package: pending.report.package,
                               versionName: pending.report.versionName,
                               sizeBytes: pending.sizeBytes,
                               dexCount: pending.report.dexCount,
                               arm64Libs: pending.report.arm64Libs,
                               installedAt: Date())
        apps.removeAll { $0.fileName == app.fileName }
        apps.insert(app, at: 0)
        persist()
    }

    func remove(_ app: InstalledApp) {
        APKInstaller.remove(fileName: app.fileName)
        apps.removeAll { $0.fileName == app.fileName }
        persist()
    }

    private func persist() {
        let directory = APKInstaller.stagingDirectory()
        try? FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        guard let data = try? JSONEncoder().encode(apps) else { return }
        try? data.write(to: storeURL, options: .atomic)
    }
}
